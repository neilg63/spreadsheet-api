use std::path::Path as FsPath;

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sqlx::Row;
use tokio::io::AsyncWriteExt;

use super::AppState;
use crate::{
    config::config,
    db::bind_json,
    error::{ApiError, ApiResult},
    auth::{AccountKind, Action, Caller, Constraints, MaybeCaller, authorise},
    importer::{self, ImportRequest},
    query::{self, QueryParams},
    remote,
    sheet::{
        mapping::{MappingDoc, SourceOptions, mapping_error},
        reader::{self, SheetPreview},
        spec::{self, FieldSpec},
        suggest,
    },
    models::{CollectionInfo, DatasetInfo, DatasetStatus, Mapping, Me, SchemaTemplate, VersionStatus, Visibility},
    store,
};

fn a1_letter(mut index: usize) -> String {
    let mut letters = vec![];
    loop {
        letters.push((b'A' + (index % 26) as u8) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    letters.iter().rev().collect()
}

/// One entry per source column, for building column pickers.
fn columns(preview: &SheetPreview) -> Vec<Value> {
    let inferred = spec::infer(&preview.natural_rows, &MappingDoc::default(), None);
    preview
        .natural_keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            let mut samples: Vec<&Value> = vec![];
            for row in &preview.natural_rows {
                match row.get(key) {
                    Some(v) if !v.is_null() && v != "" && !samples.contains(&v) => samples.push(v),
                    _ => {}
                }
                if samples.len() == 3 {
                    break;
                }
            }
            json!({
                "index": i + 1,
                "letter": a1_letter(i),
                "key": key,
                "type": inferred.iter().find(|s| s.path == *key).map(|s| s.field_type.as_str()).unwrap_or("string"),
                "samples": samples,
            })
        })
        .collect()
}

/// The mapping-screen view of one worksheet.
fn sheet_overview(dataset_id: &str, sheet: Option<&str>, sheet_index: u32, preview: &SheetPreview, doc: &MappingDoc, field_spec: &[FieldSpec]) -> Value {
    json!({
        "dataset_id": dataset_id,
        "sheet": sheet,
        "sheet_index": sheet_index,
        "header_row": preview.header_row,
        "data_start": preview.data_start,
        "row_count": preview.row_count,
        "columns": columns(preview),
        "pattern_suggestions": suggest::suggest(&preview.natural_keys),
        "mapping": doc,
        "mapping_errors": preview.errors,
        "field_spec": field_spec,
        "rows": preview.rows,
    })
}

fn preview_spec(preview: &SheetPreview, doc: &MappingDoc) -> (Vec<FieldSpec>, Value) {
    let resolved = doc.resolve(&preview.natural_keys).ok();
    let field_spec = spec::infer(&preview.rows, doc, resolved.as_ref());
    let definition = spec::json_schema(&field_spec, doc, resolved.as_ref());
    (field_spec, definition)
}

/// Preview sizes a client is offered. Any number from the smallest of these up to
/// MAX_PREVIEW_ROWS is accepted; these are the ones worth putting in a menu.
pub const PREVIEW_SIZES: [u32; 7] = [10, 30, 50, 100, 250, 500, 1000];

#[derive(Debug, Default, Deserialize)]
pub struct PreviewParams {
    /// Rows to preview: 10 to MAX_PREVIEW_ROWS. Defaults to PREVIEW_ROWS.
    pub rows: Option<u32>,
}

/// How many rows a preview reads: the number asked for, kept within the allowed range,
/// or the configured default.
pub fn preview_rows(requested: Option<u32>) -> u32 {
    let max = config().max_preview_rows;
    match requested {
        Some(rows) => rows.clamp(PREVIEW_SIZES[0].min(max), max),
        None => config().preview_rows.clamp(1, max),
    }
}

struct SavedFile {
    id: String,
    storage_key: String,
    filename: String,
    content_type: Option<String>,
    size: u64,
    source_kind: &'static str,
}

const UNSUPPORTED: &str = "unsupported file type; use xlsx, xlsm, xls, xlsb, ods, csv, tsv or semicolon-separated values";

/// Streams a source file into UPLOAD_DIR under a generated name, enforcing `max_bytes`.
struct Incoming {
    file: SavedFile,
    path: std::path::PathBuf,
    out: tokio::fs::File,
    max_bytes: usize,
}

impl Incoming {
    async fn create(filename: &str, content_type: Option<String>, source_kind: &'static str, max_bytes: usize) -> ApiResult<Self> {
        let filename = filename.trim().to_string();
        let ext = reader::storage_extension(&filename).ok_or_else(|| ApiError::Unprocessable(UNSUPPORTED.into()))?;
        let id = uuid::Uuid::now_v7().to_string();
        let storage_key = format!("{id}.{ext}");
        tokio::fs::create_dir_all(&config().upload_dir).await?;
        let path = config().upload_dir.join(&storage_key);
        let out = tokio::fs::File::create(&path).await?;
        let file = SavedFile { id, storage_key, filename, content_type, size: 0, source_kind };
        Ok(Incoming { file, path, out, max_bytes })
    }

    fn too_large(&self) -> ApiError {
        ApiError::Unprocessable(format!("the file exceeds the {} byte upload limit", self.max_bytes))
    }

    async fn write(&mut self, chunk: &[u8]) -> ApiResult<()> {
        self.file.size += chunk.len() as u64;
        if self.file.size > self.max_bytes as u64 {
            return Err(self.too_large());
        }
        self.out.write_all(chunk).await?;
        Ok(())
    }

    async fn finish(mut self) -> ApiResult<SavedFile> {
        self.out.flush().await?;
        if self.file.size == 0 {
            let _ = tokio::fs::remove_file(&self.path).await;
            return Err(ApiError::BadRequest("the uploaded file is empty".into()));
        }
        Ok(self.file)
    }

    async fn discard(self) {
        let _ = tokio::fs::remove_file(&self.path).await;
    }
}

async fn save_file_field(mut field: axum::extract::multipart::Field<'_>, max_bytes: usize) -> ApiResult<SavedFile> {
    let filename = field
        .file_name()
        .map(str::to_string)
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("the file field needs a file name".into()))?;
    let mut incoming = Incoming::create(&filename, field.content_type().map(str::to_string), "file", max_bytes).await?;
    let result: ApiResult<()> = async {
        while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::BadRequest(format!("upload interrupted: {e}")))? {
            incoming.write(&chunk).await?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => incoming.finish().await,
        Err(err) => {
            incoming.discard().await;
            Err(err)
        }
    }
}

/// JSON body for service-mode uploads that don't come as multipart.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUpload {
    /// Download from this http(s) URL (hosts limited by URL_UPLOAD_HOSTS when set).
    pub url: Option<String>,
    /// Copy this file from SHARED_UPLOAD_DIR (relative to it, or absolute inside it).
    pub path: Option<String>,
    /// Name to record and to take the format from, when the URL or path doesn't end in one.
    pub filename: Option<String>,
    #[serde(default)]
    pub source: SourceOptions,
}

/// What a link gave back when it is a page to look at, not a file.
const WEB_PAGE: &str = "the link returned a web page, not a spreadsheet. A Google Sheets, Office 365, Nextcloud or Dropbox link has to be shared publicly, so that anyone with the link can view it";

/// Downloads the spreadsheet a link points at. A share link to a web spreadsheet is
/// fetched at the service's download address; the file is named by `filename` if given,
/// else by what the server calls it, else by the address.
async fn fetch_url(state: &AppState, url: &str, filename: Option<&str>, max_bytes: usize) -> ApiResult<SavedFile> {
    let shared = reqwest::Url::parse(url.trim()).map_err(|e| ApiError::BadRequest(format!("invalid url: {e}")))?;
    if !matches!(shared.scheme(), "http" | "https") {
        return Err(ApiError::BadRequest("only http and https URLs can be fetched".into()));
    }
    let hosts = &state.auth.url_hosts;
    if !hosts.is_empty() && !shared.host_str().is_some_and(|h| hosts.iter().any(|a| a.eq_ignore_ascii_case(h))) {
        return Err(ApiError::Forbidden("that host is not in URL_UPLOAD_HOSTS".into()));
    }
    if !state.auth.url_private && !remote::host_is_public(&shared) {
        return Err(ApiError::Forbidden("only addresses on the public internet can be fetched".into()));
    }
    let address = remote::download_address(&shared);
    let mut response = state
        .fetch
        .get(address.clone())
        .send()
        .await
        .map_err(|e| ApiError::BadGateway(format!("could not fetch the file: {e}")))?;
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(ApiError::Unprocessable(format!("fetching the file was refused ({}). It has to be shared publicly, so that anyone with the link can view it", response.status())));
    }
    if !response.status().is_success() {
        return Err(ApiError::BadGateway(format!("fetching the file returned {}", response.status())));
    }
    if response.content_length().is_some_and(|len| len > max_bytes as u64) {
        return Err(ApiError::Unprocessable(format!("the file exceeds the {max_bytes} byte upload limit")));
    }
    let header = |name: reqwest::header::HeaderName| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let content_type = header(reqwest::header::CONTENT_TYPE);
    if remote::is_web_page(content_type.as_deref(), b"") {
        return Err(ApiError::Unprocessable(WEB_PAGE.into()));
    }
    // a name that says what the file is: the first of these with a format this API reads
    let last_segment = |url: &reqwest::Url| url.path_segments().and_then(|mut s| s.next_back()).map(str::to_string).filter(|n| !n.is_empty());
    let by_type = content_type.as_deref().and_then(remote::extension_of).map(|ext| format!("download.{ext}"));
    let name = [
        filename.map(str::to_string),
        header(reqwest::header::CONTENT_DISPOSITION).as_deref().and_then(remote::disposition_filename),
        last_segment(response.url()),
        last_segment(&shared),
        by_type,
    ]
    .into_iter()
    .flatten()
    .find(|name| reader::storage_extension(name).is_some())
    .ok_or_else(|| ApiError::Unprocessable(format!("the link does not say what kind of file it is. {UNSUPPORTED}")))?;
    let mut incoming = Incoming::create(&name, content_type, "url", max_bytes).await?;
    let result: ApiResult<()> = async {
        let mut first = true;
        while let Some(chunk) = response.chunk().await.map_err(|e| ApiError::BadGateway(format!("download interrupted: {e}")))? {
            if std::mem::take(&mut first) && remote::is_web_page(None, &chunk) {
                return Err(ApiError::Unprocessable(WEB_PAGE.into()));
            }
            incoming.write(&chunk).await?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => incoming.finish().await,
        Err(err) => {
            incoming.discard().await;
            Err(err)
        }
    }
}

/// Copies a file the primary API left on the shared volume. The original stays where it is.
async fn copy_shared(state: &AppState, requested: &str, filename: Option<&str>, max_bytes: usize) -> ApiResult<SavedFile> {
    let root = state
        .auth
        .shared_dir
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("path uploads need SHARED_UPLOAD_DIR".into()))?;
    let root = tokio::fs::canonicalize(root).await.map_err(|e| ApiError::Internal(format!("SHARED_UPLOAD_DIR: {e}")))?;
    let candidate = if FsPath::new(requested).is_absolute() { std::path::PathBuf::from(requested) } else { root.join(requested) };
    let not_found = || ApiError::NotFound("no such file in the shared upload directory".into());
    // canonicalize resolves .. and symlinks, so the check below can't be sidestepped
    let source = tokio::fs::canonicalize(&candidate).await.map_err(|_| not_found())?;
    if !source.starts_with(&root) || !source.is_file() {
        return Err(not_found());
    }
    let size = tokio::fs::metadata(&source).await?.len();
    if size > max_bytes as u64 {
        return Err(ApiError::Unprocessable(format!("the file exceeds the {max_bytes} byte upload limit")));
    }
    let name = filename.map(str::to_string).or_else(|| source.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
    let incoming = Incoming::create(&name, None, "transfer", max_bytes).await?;
    let (target, mut file) = (incoming.path.clone(), incoming.file);
    drop(incoming.out);
    tokio::fs::copy(&source, &target).await?;
    file.size = size;
    if size == 0 {
        let _ = tokio::fs::remove_file(&target).await;
        return Err(ApiError::BadRequest("the shared file is empty".into()));
    }
    Ok(file)
}

/// What `POST /datasets/upload` takes beside the file.
#[derive(Debug, Default, Deserialize)]
pub struct UploadParams {
    /// Rows to preview: 10 to MAX_PREVIEW_ROWS. Defaults to PREVIEW_ROWS.
    pub rows: Option<u32>,
    /// A dataset of the caller's to add this file's rows to: each worksheet is read
    /// with its settings and becomes a further import of the same collection.
    pub into: Option<String>,
    /// A dataset of the caller's whose settings each worksheet starts from, in a
    /// collection of its own.
    pub like: Option<String>,
    /// A schema of the caller's, by id or name, that each worksheet is read with: its
    /// collection is new, and its settings are a version of that schema.
    pub schema: Option<String>,
}

/// What a new upload follows: a dataset, which it joins or only borrows the settings
/// of, or a schema, which its collections come under.
enum Template {
    Dataset { dataset: DatasetInfo, join: bool },
    Schema(SchemaTemplate),
}

impl Template {
    /// Whether the upload's rows are added to the collection it follows.
    fn joins(&self) -> bool {
        matches!(self, Self::Dataset { join: true, .. })
    }

    fn doc(&self) -> MappingDoc {
        match self {
            Self::Dataset { dataset, .. } => dataset.doc(),
            Self::Schema(schema) => schema.version.doc(),
        }
    }

    fn field_spec(&self) -> &[FieldSpec] {
        match self {
            Self::Dataset { dataset, .. } => dataset.field_spec(),
            Self::Schema(schema) => &schema.field_spec,
        }
    }

    /// What the worksheet is compared with, for the reader.
    fn named(&self) -> Value {
        match self {
            Self::Dataset { dataset, .. } => json!({ "kind": "dataset", "id": dataset.id, "name": dataset.collection_name }),
            Self::Schema(schema) => json!({ "kind": "schema", "id": schema.id, "name": schema.name }),
        }
    }
}

/// How a worksheet read with another dataset's settings, or a schema's, compares with it:
/// the output fields it lacks, those it adds, and those whose type differs. Whole and
/// decimal numbers count as one type, since a short preview cannot tell them apart.
fn compatibility(template: &Template, doc: &MappingDoc, fields: &[FieldSpec], preview: &SheetPreview) -> Value {
    let same_type = |a: &str, b: &str| {
        let number = |t: &str| t == "integer" || t == "number";
        a == b || (number(a) && number(b)) || a == "null" || b == "null"
    };
    // by what the rows hold, not by the fields listed for them, which include any the
    // settings name whether or not this worksheet has a column for them
    let found = |path: &str| {
        preview.rows.iter().any(|row| {
            let mut at = row;
            path.split('.').all(|key| match at.get(key) {
                Some(next) => {
                    at = next;
                    true
                }
                None => false,
            })
        })
    };
    let before = template.field_spec();
    let missing: Vec<&str> = before.iter().map(|f| f.path.as_str()).filter(|path| !found(path)).collect();
    let added: Vec<&str> = fields.iter().map(|f| f.path.as_str()).filter(|path| found(path) && !before.iter().any(|old| old.path == *path)).collect();
    let changed: Vec<Value> = fields
        .iter()
        .filter(|f| found(&f.path))
        .filter_map(|f| {
            let old = before.iter().find(|old| old.path == f.path)?;
            (!same_type(&old.field_type, &f.field_type)).then(|| json!({ "path": f.path, "was": old.field_type, "now": f.field_type }))
        })
        .collect();
    let key_missing: Vec<&str> = doc.primary_key.iter().map(String::as_str).filter(|key| !found(key)).collect();
    json!({
        "with": template.named(),
        "compatible": missing.is_empty() && changed.is_empty() && key_missing.is_empty() && preview.errors.is_empty(),
        "missing": missing,
        "added": added,
        "changed": changed,
        "primary_key": doc.primary_key,
        "key_missing": key_missing,
    })
}

/// POST /datasets/upload. Multipart: `file`, plus optional `source` (JSON source options
/// applied to every worksheet, e.g. `{"decimal_comma": true}`). Or, for anyone but a guest,
/// a JSON body `{"url": ...}` with optional `filename` and `source`: the file is
/// downloaded, a share link to a web spreadsheet at its download address. In service
/// mode `{"path": ...}` takes a file from the shared directory.
/// `?rows=` sets how many rows of each worksheet the response previews. `?into=<dataset>`
/// adds the file to that dataset's collection, and `?like=<dataset>` starts new
/// collections from its settings; `?schema=<schema>` starts new collections under a schema
/// of the caller's. Each worksheet then reports its `compatibility`.
pub async fn upload(State(state): State<AppState>, caller: Caller, Query(params): Query<UploadParams>, request: Request) -> ApiResult<Json<Value>> {
    let rows = preview_rows(params.rows);
    caller.require_own(Action::Upload)?;
    let allowance = store::touch_principal(&state.db, &caller.me).await?;
    let max_bytes = state.max_upload_bytes(&caller);
    let template = match (&params.into, &params.like, &params.schema) {
        (Some(id), None, None) => Some(Template::Dataset { dataset: permitted(&state, Some(&caller), id, Action::Import).await?.0, join: true }),
        (None, Some(id), None) => Some(Template::Dataset { dataset: permitted(&state, Some(&caller), id, Action::Configure).await?.0, join: false }),
        (None, None, Some(reference)) => {
            let schema = store::schema_template(&state.db, &caller.me, reference).await?;
            Some(Template::Schema(schema.ok_or_else(|| ApiError::NotFound(format!("schema {reference} not found")))?))
        }
        (None, None, None) => None,
        _ => return Err(ApiError::BadRequest("send only one of into, like and schema".into())),
    };
    let is_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let (file, source) = if is_json {
        // a guest is a network address and a browser: too little to send this server fetching
        if caller.kind == AccountKind::Guest {
            return Err(ApiError::Forbidden("sign in to load a file from a URL; without an account, upload the file itself".into()));
        }
        let Json(body) = Json::<RemoteUpload>::from_request(request, &state)
            .await
            .map_err(|e| ApiError::BadRequest(format!("invalid upload request: {e}")))?;
        let file = match (&body.url, &body.path) {
            (Some(url), None) => fetch_url(&state, url, body.filename.as_deref(), max_bytes).await?,
            (None, Some(_)) if caller.kind != AccountKind::Service => {
                return Err(ApiError::Forbidden("path uploads are only available in service mode".into()));
            }
            (None, Some(path)) => copy_shared(&state, path, body.filename.as_deref(), max_bytes).await?,
            _ => return Err(ApiError::BadRequest("send either url or path".into())),
        };
        (file, body.source)
    } else {
        let mut multipart = Multipart::from_request(request, &state)
            .await
            .map_err(|e| ApiError::BadRequest(format!("send multipart/form-data with a 'file' field: {e}")))?;
        read_multipart(&mut multipart, max_bytes).await?
    };
    match process_upload(&state, &caller, &file, &source, rows, template.as_ref()).await {
        Ok(mut body) => {
            body["allowance"] = json!(allowance);
            Ok(Json(body))
        }
        Err(err) => {
            store::remove_upload_file(&file.storage_key);
            let _ = store::mark_upload_purged(&state.db, &file.id).await;
            Err(err)
        }
    }
}

async fn read_multipart(multipart: &mut Multipart, max_bytes: usize) -> ApiResult<(SavedFile, SourceOptions)> {
    let mut saved: Option<SavedFile> = None;
    let mut source = SourceOptions::default();
    let mut failure: Option<ApiError> = None;
    while let Some(field) = multipart.next_field().await.map_err(|e| ApiError::BadRequest(format!("invalid multipart body: {e}")))? {
        match field.name() {
            Some("file") if saved.is_none() && failure.is_none() => match save_file_field(field, max_bytes).await {
                Ok(file) => saved = Some(file),
                Err(err) => failure = Some(err),
            },
            Some("source") => {
                let text = field.text().await.map_err(|e| ApiError::BadRequest(e.to_string()))?;
                if !text.trim().is_empty() {
                    match serde_json::from_str(&text) {
                        Ok(parsed) => source = parsed,
                        Err(e) => failure = Some(ApiError::InvalidMapping(vec![mapping_error("source", e.to_string())])),
                    }
                }
            }
            _ => {}
        }
    }
    match (saved, failure) {
        (Some(file), None) => Ok((file, source)),
        (saved, Some(err)) => {
            if let Some(file) = saved {
                store::remove_upload_file(&file.storage_key);
            }
            Err(err)
        }
        (None, None) => Err(ApiError::BadRequest("send the spreadsheet in a multipart field named 'file'".into())),
    }
}

async fn process_upload(state: &AppState, caller: &Caller, file: &SavedFile, source: &SourceOptions, rows: u32, template: Option<&Template>) -> ApiResult<Value> {
    let me = &caller.me;
    let path = config().upload_dir.join(&file.storage_key);
    let sheets = reader::list_sheets(&path).await?;
    let upload = store::NewUpload {
        id: &file.id,
        filename: &file.filename,
        storage_key: &file.storage_key,
        content_type: file.content_type.as_deref(),
        size: file.size,
        source_kind: file.source_kind,
    };
    store::create_upload(&state.db, me, &upload, &sheets).await?;
    let stem = FsPath::new(&file.filename).file_stem().and_then(|s| s.to_str()).unwrap_or("upload").trim().to_string();
    let targets: Vec<(u32, Option<&str>)> = if sheets.is_empty() {
        vec![(0, None)]
    } else {
        sheets.iter().enumerate().map(|(i, s)| (i as u32, Some(s.as_str()))).collect()
    };

    let mut datasets = vec![];
    let mut skipped = vec![];
    for (index, sheet) in targets {
        let name = match (template, sheet) {
            // every worksheet is offered as a further import of the one collection
            (Some(Template::Dataset { dataset, join: true }), _) => dataset.collection_name.clone(),
            (_, Some(sheet)) => format!("{stem} / {sheet}"),
            (_, None) => stem.clone(),
        };
        match add_sheet(state, caller, file, &path, index, sheet, &name, source, rows, template).await {
            Ok(Some(overview)) => datasets.push(overview),
            Ok(None) => skipped.push(json!({ "sheet": sheet, "sheet_index": index, "reason": "the worksheet is empty" })),
            Err(err) => skipped.push(json!({ "sheet": sheet, "sheet_index": index, "reason": err.to_string() })),
        }
    }
    if datasets.is_empty() {
        // every worksheet often fails for one reason, which is worth saying once
        let mut reasons: Vec<String> = vec![];
        for reason in skipped.iter().filter_map(|s| s["reason"].as_str()) {
            if !reasons.iter().any(|r| r == reason) {
                reasons.push(reason.to_string());
            }
        }
        return Err(ApiError::Unprocessable(format!("no worksheet could be read: {}", reasons.join("; "))));
    }
    Ok(json!({
        "upload": { "id": file.id, "filename": file.filename, "size": file.size, "source_kind": file.source_kind, "sheets": sheets },
        "datasets": datasets,
        "skipped": skipped,
    }))
}

/// Settings borrowed for columns this worksheet does not have are left behind, so that
/// the rest of it is read; what is missing is reported with the comparison. Returns the
/// preview to go on with, and whether the document was cut down.
async fn leave_absent(path: &FsPath, index: u32, doc: &mut MappingDoc, preview: SheetPreview, rows: u32) -> ApiResult<(SheetPreview, bool)> {
    let absent: Vec<usize> = preview
        .errors
        .iter()
        .filter_map(|e| e.path.strip_prefix("fields[")?.strip_suffix("].source")?.parse().ok())
        .collect();
    if absent.is_empty() {
        return Ok((preview, false));
    }
    let mut at = 0;
    doc.fields.retain(|_| {
        at += 1;
        !absent.contains(&(at - 1))
    });
    let preview = reader::preview(path, index, doc, rows).await?.map_err(ApiError::InvalidMapping)?;
    Ok((preview, true))
}

#[allow(clippy::too_many_arguments)]
async fn add_sheet(
    state: &AppState,
    caller: &Caller,
    file: &SavedFile,
    path: &FsPath,
    index: u32,
    sheet: Option<&str>,
    name: &str,
    source: &SourceOptions,
    rows: u32,
    template: Option<&Template>,
) -> ApiResult<Option<Value>> {
    let (db, me) = (&state.db, &caller.me);
    // settings borrowed for a collection of its own: a name not already taken, so
    // that an earlier collection's settings are not picked up in their place
    let borrowed = template.filter(|t| !t.joins());
    let mut name = name.to_string();
    if borrowed.is_some() {
        let stem = name.clone();
        let mut copy = 2;
        while store::find_collection(db, me, &name).await?.is_some() {
            name = format!("{stem} ({copy})");
            copy += 1;
        }
    }
    let name = name.as_str();
    let existing = store::find_collection(db, me, name).await?;
    let reused = match &existing {
        Some(CollectionInfo { schema_id: Some(schema_id), .. }) => store::latest_version(db, schema_id).await?,
        _ => None,
    };
    let mut doc = match (&reused, borrowed) {
        (Some(version), _) => version.doc(),
        (None, Some(template)) => template.doc(),
        (None, None) => MappingDoc { source: source.clone(), ..Default::default() },
    };
    let mut preview = reader::preview(path, index, &doc, rows).await?.map_err(ApiError::InvalidMapping)?;
    if preview.natural_keys.is_empty() || preview.row_count == 0 {
        return Ok(None);
    }
    let mut trimmed = false;
    if reused.is_none() && borrowed.is_some() {
        (preview, trimmed) = leave_absent(path, index, &mut doc, preview, rows).await?;
    }
    if reused.is_none() && borrowed.is_none() && !doc.source.no_header {
        // pin what was detected, so the mapping screen shows it and later imports don't re-guess
        doc.source.header_row = doc.source.header_row.or(preview.header_row.map(|r| r as u32));
        if preview.data_start > preview.header_row.unwrap_or(0) + 1 {
            doc.source.data_start = doc.source.data_start.or(Some(preview.data_start as u32));
        }
    }
    let (field_spec, definition) = preview_spec(&preview, &doc);
    let mut collection = match existing {
        Some(collection) => collection,
        None => store::create_collection(db, me, name).await?,
    };
    // under a schema that is already there, the worksheet starts on that schema's own
    // version; changing its settings then makes the schema's next version
    let shared = match template {
        Some(Template::Schema(schema)) if reused.is_none() => {
            store::set_collection_schema(db, &collection.id, &schema.id).await?;
            collection.schema_id = Some(schema.id.clone());
            // read with fewer settings than the schema has, it needs a version of its own
            (!trimmed).then(|| schema.version.clone())
        }
        _ => None,
    };
    let version = match reused.or(shared) {
        Some(version) => version,
        None => {
            let schema_id = store::ensure_schema(db, me, &collection, &doc).await?;
            let mapping = Mapping::content(&doc, sheet, preview.header_row);
            store::create_version(db, &schema_id, &definition, &field_spec, mapping).await?
        }
    };
    let dataset_id = uuid::Uuid::now_v7().to_string();
    store::create_dataset(db, me, &dataset_id, &collection.id, &file.id, sheet, &version.id, caller.ip.as_deref()).await?;
    let mut overview = sheet_overview(&dataset_id, sheet, index, &preview, &doc, &field_spec);
    overview["collection"] = json!({ "id": collection.id, "name": collection.name, "reused_mapping": version.status == VersionStatus::Published });
    overview["schema_version"] = json!({ "id": version.id, "version": version.version, "status": version.status });
    overview["schema"] = store::get_dataset(db, &dataset_id).await?.summary()["schema"].take();
    if let Some(template) = template {
        overview["compatibility"] = compatibility(template, &doc, &field_spec, &preview);
        overview["compatibility"]["joins"] = json!(template.joins());
    }
    Ok(Some(overview))
}

/// What `GET /datasets` takes: paging, the order, and which statuses to list.
#[derive(Debug, Default, Deserialize)]
pub struct ListParams {
    pub limit: Option<u32>,
    pub start: Option<u32>,
    /// 1-based page, as an alternative to `start`.
    pub page: Option<u32>,
    /// `created_at` for oldest first; `-created_at`, the default, for newest first.
    pub sort: Option<String>,
    /// One status or several with commas between (`imported,importing`); all when left out.
    pub status: Option<String>,
}

/// GET /datasets: the caller's datasets, newest first unless `sort=created_at`.
pub async fn list(State(state): State<AppState>, caller: Caller, Query(params): Query<ListParams>) -> ApiResult<Json<Value>> {
    // a guest id is a network + browser hash, too weak to show anyone an upload history
    if caller.is_guest() {
        return Err(ApiError::Forbidden("sign in to see your upload history".into()));
    }
    caller.require_own(Action::Read)?;
    let oldest_first = match params.sort.as_deref().map(str::trim) {
        None | Some("") | Some("-created_at") | Some("created_at:desc") => false,
        Some("created_at") | Some("created_at:asc") => true,
        Some(other) => return Err(ApiError::BadRequest(format!("datasets are sorted by created_at or -created_at, not '{other}'"))),
    };
    let statuses: Vec<&str> = params.status.as_deref().unwrap_or("").split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if let Some(unknown) = statuses.iter().find(|s| !store::DATASET_STATUSES.contains(s)) {
        return Err(ApiError::BadRequest(format!("'{unknown}' is not a dataset status: use {}", store::DATASET_STATUSES.join(", "))));
    }
    let me = caller.me;
    store::touch_principal(&state.db, &me).await?;
    let limit = params.limit.unwrap_or(config().default_page_size).clamp(1, config().max_page_size);
    let start = params.start.unwrap_or_else(|| params.page.unwrap_or(1).saturating_sub(1) * limit);
    let (total, datasets) = store::list_datasets(&state.db, &me, start, limit, &statuses, oldest_first).await?;
    Ok(Json(json!({ "total": total, "start": start, "limit": limit, "datasets": datasets })))
}

/// The dataset, if the caller may do `action` on it, with the constraints that apply.
/// A dataset the caller may not touch is reported as not found.
async fn permitted(state: &AppState, caller: Option<&Caller>, id: &str, action: Action) -> ApiResult<(DatasetInfo, Constraints)> {
    let dataset = store::get_dataset(&state.db, id).await?;
    let constraints = authorise(caller, action, &dataset)?;
    Ok((dataset, constraints))
}

/// The dataset whose rows an address serves. The id of a dataset serves that import,
/// as it was, even after a later one has taken its place. The id of a collection
/// serves whichever import is current, so it is the address to hand out for rows that
/// will be added to or replaced.
async fn served(state: &AppState, caller: Option<&Caller>, id: &str, action: Action) -> ApiResult<(DatasetInfo, Constraints)> {
    match permitted(state, caller, id, action).await {
        Err(ApiError::NotFound(missing)) => match store::current_dataset_of(&state.db, id).await? {
            Some(current) => permitted(state, caller, &current, action).await,
            None => Err(ApiError::NotFound(missing)),
        },
        other => other,
    }
}

/// A row as stored, or cut down to the fields an access token allows.
fn shaped(row: String, fields: Option<&[String]>) -> ApiResult<Box<RawValue>> {
    let unreadable = |e: serde_json::Error| ApiError::Internal(format!("unreadable row: {e}"));
    match fields {
        None => RawValue::from_string(row).map_err(unreadable),
        Some(fields) => {
            let Value::Object(map) = serde_json::from_str(&row).map_err(unreadable)? else {
                return Err(ApiError::Internal("a row is not an object".into()));
            };
            serde_json::value::to_raw_value(&query::project(&map, fields)).map_err(unreadable)
        }
    }
}

#[derive(Serialize)]
struct Page<'a> {
    dataset: Value,
    fields: Vec<&'a FieldSpec>,
    total: i64,
    start: u32,
    limit: u32,
    rows: Vec<Box<RawValue>>,
}

/// GET /datasets/{id}: imported rows with filtering, sorting and pagination. Open to
/// anyone unless the data is private; then to its owner, or an access token granting `read`.
pub async fn show(
    State(state): State<AppState>,
    MaybeCaller(caller): MaybeCaller,
    Path(id): Path<String>,
    Query(params): Query<QueryParams>,
) -> ApiResult<Response> {
    let (dataset, constraints) = served(&state, caller.as_ref(), &id, Action::Read).await?;
    let built = query::build(&dataset.id, &params, dataset.field_spec(), config().default_page_size, config().max_page_size, &constraints)?;
    let features = store::plan_features(&state.db, &dataset.owner).await?;
    for (used, feature, what) in [
        (built.uses_filter, "filter", "Filtering"),
        (built.uses_sort, "sort", "Sorting"),
        (built.uses_search, "search", "Full-text search"),
    ] {
        if used && !features.iter().any(|f| f == feature) {
            return Err(ApiError::Forbidden(format!("{what} is not available on this dataset owner's plan")));
        }
    }
    let (count_sql, rows_sql) = (built.count_sql(), built.rows_sql());
    let total: i64 = built.binds.iter().fold(sqlx::query(&count_sql), bind_json).fetch_one(&state.db).await?.try_get(0)?;
    let fields = constraints.fields.as_deref();
    let rows = built
        .binds
        .iter()
        .fold(sqlx::query(&rows_sql), bind_json)
        .fetch_all(&state.db)
        .await?
        .iter()
        .map(|row| shaped(row.try_get(0)?, fields))
        .collect::<ApiResult<Vec<_>>>()?;
    let page = Page {
        dataset: dataset.summary(),
        // a token that limits the fields is not told about the others
        fields: dataset.field_spec().iter().filter(|spec| fields.is_none_or(|f| f.contains(&spec.path))).collect(),
        total,
        start: built.start,
        limit: built.limit,
        rows,
    };
    Ok(Json(page).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct ExportParams {
    /// `json` (one array, the default) or `jsonl` (one row per line).
    pub format: Option<String>,
    pub include_invalid: Option<bool>,
}

/// GET /datasets/{id}/export: every imported row as a download, streamed page by page.
/// Open like GET /datasets/{id}; an access token needs `export`.
pub async fn export(
    State(state): State<AppState>,
    MaybeCaller(caller): MaybeCaller,
    Path(id): Path<String>,
    Query(params): Query<ExportParams>,
) -> ApiResult<Response> {
    let (dataset, constraints) = served(&state, caller.as_ref(), &id, Action::Export).await?;
    if !matches!(dataset.status, DatasetStatus::Imported | DatasetStatus::Superseded) {
        return Err(ApiError::Conflict("this dataset has not been imported yet".into()));
    }
    let jsonl = match params.format.as_deref().unwrap_or("json") {
        "json" => false,
        "jsonl" | "ndjson" => true,
        other => return Err(ApiError::BadRequest(format!("unknown export format '{other}'; use json or jsonl"))),
    };
    let all = QueryParams { include_invalid: params.include_invalid, ..Default::default() };
    let built = query::build(&dataset.id, &all, dataset.field_spec(), 1000, 1000, &constraints)?;
    let (tx, rx) = async_channel::bounded::<Result<Bytes, std::io::Error>>(8);
    let db = state.db.clone();
    tokio::spawn(async move {
        let sql = format!("SELECT row_num, json(data) FROM dataset_rows WHERE {} AND row_num > ? ORDER BY row_num LIMIT 1000", built.where_sql);
        let (mut after, mut first) = (0i64, true);
        if !jsonl && tx.send(Ok(Bytes::from_static(b"["))).await.is_err() {
            return;
        }
        loop {
            let page = built.binds.iter().fold(sqlx::query(&sql), bind_json).bind(after).fetch_all(&db).await;
            let chunk = page.map_err(ApiError::from).and_then(|rows| {
                let mut chunk = String::new();
                for row in &rows {
                    after = row.try_get(0)?;
                    if !jsonl && !first {
                        chunk.push(',');
                    }
                    first = false;
                    chunk.push_str(shaped(row.try_get(1)?, constraints.fields.as_deref())?.get());
                    if jsonl {
                        chunk.push('\n');
                    }
                }
                Ok(chunk)
            });
            match chunk {
                Ok(chunk) if chunk.is_empty() => break,
                Ok(chunk) => {
                    if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                        return; // the client went away
                    }
                }
                Err(err) => {
                    // an error mid-stream can only abort the download
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }
        if !jsonl {
            let _ = tx.send(Ok(Bytes::from_static(b"]"))).await;
        }
    });
    let name: String = dataset
        .collection_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let (content_type, ext) = if jsonl { ("application/x-ndjson", "jsonl") } else { ("application/json", "json") };
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}.{ext}\"")),
        ],
        Body::from_stream(rx),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRequest {
    pub visibility: Visibility,
}

/// PATCH /datasets/{id}/access: sets who may read the dataset's collection.
/// Body: `{"visibility": "unlisted" | "public" | "private"}`.
pub async fn access(State(state): State<AppState>, caller: Caller, Path(id): Path<String>, Json(body): Json<AccessRequest>) -> ApiResult<Json<Value>> {
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Configure).await?;
    store::set_visibility(&state.db, &dataset, body.visibility).await?;
    let dataset = store::get_dataset(&state.db, &id).await?;
    Ok(Json(json!({ "dataset": dataset.summary() })))
}

/// DELETE /datasets/{id}: removes the dataset and its rows for good. Only this import
/// goes: if its collection served it, the import before it is served again. The
/// collection goes with its last dataset, and the source file with the last worksheet
/// read from it.
pub async fn remove(State(state): State<AppState>, caller: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Delete).await?;
    let deleted = store::delete_dataset(&state.db, &dataset).await?;
    Ok(Json(json!({
        "deleted": dataset.id,
        "collection": { "id": dataset.collection_id, "name": dataset.collection_name, "current": deleted.now_current, "removed": deleted.collection_removed },
        "source_removed": deleted.source_removed,
    })))
}

/// GET /datasets/{id}/preview: re-reads the source file with the saved mapping.
/// `?rows=` sets how many rows come back.
pub async fn preview(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(params): Query<PreviewParams>,
) -> ApiResult<Json<Value>> {
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Configure).await?;
    let path = dataset.require_source()?;
    let doc = dataset.doc();
    let preview = reader::preview(&path, dataset.sheet_index(), &doc, preview_rows(params.rows))
        .await?
        .map_err(ApiError::InvalidMapping)?;
    let (field_spec, _) = preview_spec(&preview, &doc);
    let overview = sheet_overview(&dataset.id, dataset.sheet.as_deref(), dataset.sheet_index(), &preview, &doc, &field_spec);
    Ok(Json(json!({ "dataset": dataset.summary(), "preview": overview })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ConfigureParams {
    /// Validate and preview without saving.
    pub dry_run: Option<bool>,
    /// Rows in the preview that comes back: 10 to MAX_PREVIEW_ROWS. Defaults to PREVIEW_ROWS.
    pub rows: Option<u32>,
}

/// PATCH /datasets/{id}/configure: replaces the dataset's mapping document, validates it
/// against the source file, saves it as a schema version and returns a fresh preview.
pub async fn configure(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(params): Query<ConfigureParams>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let db = &state.db;
    store::touch_principal(db, &caller.me).await?;
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Configure).await?;
    // collections and schemas belong to the dataset's owner, whoever is acting for them
    let me = Me::parse(&dataset.owner)?;
    if dataset.status == DatasetStatus::Importing {
        return Err(ApiError::Conflict("this dataset is being imported; try again when it finishes".into()));
    }
    let doc: MappingDoc = serde_json::from_slice(&body).map_err(|e| ApiError::InvalidMapping(vec![mapping_error("", e.to_string())]))?;
    let features = store::plan_features(db, &dataset.owner).await?;
    if !features.iter().any(|f| f == "custom_schema") {
        // guests may fix how the sheet is read (header rows, number formats ...) but not reshape it
        let locked: Vec<_> = doc
            .customised_parts()
            .into_iter()
            .map(|part| mapping_error(part, "sign in to customise the field mapping"))
            .collect();
        if !locked.is_empty() {
            return Err(ApiError::InvalidMapping(locked));
        }
    }
    if !doc.primary_key.is_empty() && !features.iter().any(|f| f == "links") {
        return Err(ApiError::Forbidden("primary keys need a plan with the 'links' feature".into()));
    }
    let path = dataset.require_source()?;
    let preview = reader::preview(&path, dataset.sheet_index(), &doc, preview_rows(params.rows))
        .await?
        .map_err(ApiError::InvalidMapping)?;
    if !preview.errors.is_empty() {
        return Err(ApiError::InvalidMapping(preview.errors));
    }
    let (field_spec, definition) = preview_spec(&preview, &doc);
    let overview = sheet_overview(&dataset.id, dataset.sheet.as_deref(), dataset.sheet_index(), &preview, &doc, &field_spec);
    if params.dry_run.unwrap_or(false) {
        return Ok(Json(json!({ "dataset": dataset.summary(), "saved": false, "definition": definition, "preview": overview })));
    }

    save_mapping(&state, &me, &dataset, &doc, &preview, &field_spec, &definition).await?;
    let dataset = store::get_dataset(db, &id).await?;
    Ok(Json(json!({ "dataset": dataset.summary(), "saved": true, "definition": dataset.definition, "preview": overview })))
}

async fn save_mapping(
    state: &AppState,
    me: &Me,
    dataset: &DatasetInfo,
    doc: &MappingDoc,
    preview: &SheetPreview,
    field_spec: &[FieldSpec],
    definition: &Value,
) -> ApiResult<()> {
    let db = &state.db;
    let current = CollectionInfo {
        id: dataset.collection_id.clone(),
        name: dataset.collection_name.clone(),
        schema_id: Some(dataset.schema_id.clone()),
    };
    let target = match doc.collection.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        None => current,
        Some(reference) => match store::find_collection(db, me, reference).await? {
            Some(found) => found,
            None => store::create_collection(db, me, reference).await?,
        },
    };
    let schema_id = store::ensure_schema(db, me, &target, doc).await?;
    let mapping = Mapping::content(doc, dataset.sheet.as_deref(), preview.header_row);
    let same_collection = target.id == dataset.collection_id;
    // saved again as it already stands: the version it is on will do, which matters for
    // a schema shared by several collections, where every new version is everyone's
    if same_collection && *definition == dataset.definition {
        return Ok(());
    }
    if same_collection && store::version_is_private_draft(db, &dataset.version_id, &dataset.id).await? {
        store::update_draft_version(db, &dataset.version_id, definition, field_spec, mapping).await?;
    } else {
        let version = store::create_version(db, &schema_id, definition, field_spec, mapping).await?;
        store::retarget_dataset(db, &dataset.id, &version.id, &target.id).await?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaRequest {
    /// A schema of the dataset owner's, by id or name.
    pub schema: String,
}

/// PATCH /datasets/{id}/schema: puts a dataset under a schema that already exists, so
/// that a worksheet is read with settings made once for another. Body: `{"schema": "<id
/// or name>"}`. The worksheet is read again with the schema's current version and the
/// response is as for configure, with `compatibility` in the preview. The dataset goes
/// onto that version itself, or onto a new one where the worksheet lacks some of its
/// columns; nothing is imported.
pub async fn apply_schema(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(params): Query<PreviewParams>,
    Json(body): Json<SchemaRequest>,
) -> ApiResult<Json<Value>> {
    let db = &state.db;
    store::touch_principal(db, &caller.me).await?;
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Configure).await?;
    let me = Me::parse(&dataset.owner)?;
    if dataset.status == DatasetStatus::Importing {
        return Err(ApiError::Conflict("this dataset is being imported; try again when it finishes".into()));
    }
    if !store::plan_features(db, &dataset.owner).await?.iter().any(|f| f == "custom_schema") {
        return Err(ApiError::Forbidden("using a schema again needs a plan with the 'custom_schema' feature".into()));
    }
    let reference = body.schema.trim();
    let schema = store::schema_template(db, &me, reference).await?.ok_or_else(|| ApiError::NotFound(format!("schema {reference} not found")))?;
    let path = dataset.require_source()?;
    let rows = preview_rows(params.rows);
    let mut doc = schema.version.doc();
    let preview = reader::preview(&path, dataset.sheet_index(), &doc, rows).await?.map_err(ApiError::InvalidMapping)?;
    let (preview, trimmed) = leave_absent(&path, dataset.sheet_index(), &mut doc, preview, rows).await?;
    let (field_spec, definition) = preview_spec(&preview, &doc);

    store::set_collection_schema(db, &dataset.collection_id, &schema.id).await?;
    let version = if trimmed {
        let mapping = Mapping::content(&doc, dataset.sheet.as_deref(), preview.header_row);
        store::create_version(db, &schema.id, &definition, &field_spec, mapping).await?
    } else {
        schema.version.clone()
    };
    if version.id != dataset.version_id {
        store::retarget_dataset(db, &dataset.id, &version.id, &dataset.collection_id).await?;
    }
    if dataset.schema_id != schema.id {
        store::drop_unused_schema(db, &dataset.schema_id).await?;
    }

    let template = Template::Schema(schema);
    let mut overview = sheet_overview(&dataset.id, dataset.sheet.as_deref(), dataset.sheet_index(), &preview, &doc, &field_spec);
    overview["compatibility"] = compatibility(&template, &doc, &field_spec, &preview);
    overview["compatibility"]["joins"] = json!(false);
    let dataset = store::get_dataset(db, &id).await?;
    overview["collection"] = json!({ "id": dataset.collection_id, "name": dataset.collection_name, "reused_mapping": false });
    overview["schema"] = dataset.summary()["schema"].take();
    Ok(Json(json!({ "dataset": dataset.summary(), "saved": true, "definition": dataset.definition, "preview": overview })))
}

/// PATCH /datasets/{id}/import: imports every row with the saved mapping.
/// Body (optional): `{"mode": "replace" | "upsert"}`.
pub async fn import(State(state): State<AppState>, caller: Caller, Path(id): Path<String>, body: Bytes) -> ApiResult<Json<Value>> {
    store::touch_principal(&state.db, &caller.me).await?;
    let (dataset, _) = permitted(&state, Some(&caller), &id, Action::Import).await?;
    let request: ImportRequest = if body.iter().all(u8::is_ascii_whitespace) {
        ImportRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::BadRequest(format!("invalid import options: {e}")))?
    };
    Ok(Json(importer::import(&state.db, &dataset, request).await?))
}

#[cfg(test)]
mod tests {
    use super::a1_letter;

    #[test]
    fn names_columns_like_a_spreadsheet() {
        assert_eq!(a1_letter(0), "A");
        assert_eq!(a1_letter(25), "Z");
        assert_eq!(a1_letter(26), "AA");
        assert_eq!(a1_letter(701), "ZZ");
        assert_eq!(a1_letter(702), "AAA");
    }
}
