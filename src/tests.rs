//! End-to-end: upload -> configure -> import -> query -> re-import with upsert, through
//! the real router and an in-memory SQLite database with data/schema.sql applied.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    auth::{AuthMode, AuthSettings, Provider},
    config::config,
    db, routes,
};

async fn database() -> db::Database {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let uploads = std::env::temp_dir().join(format!("sheet-api-test-{}", std::process::id()));
        // SAFETY: set once, before any test reads the configuration
        unsafe {
            std::env::set_var("DB_PATH", "memory");
            std::env::set_var("UPLOAD_DIR", &uploads);
        }
    });
    db::connect(config()).await.expect("database")
}

/// Service mode, acting as `service/local` when no X-User-Ref is sent.
fn service_settings() -> AuthSettings {
    let mut auth = AuthSettings::from_env();
    auth.mode = AuthMode::Service;
    auth.url_private = true;
    auth.default_ref = Some("local".into());
    auth.service_token = None;
    auth
}

/// Demo mode, with guests told apart by X-Real-IP and no rate limit.
fn demo_settings() -> AuthSettings {
    let mut auth = AuthSettings::from_env();
    auth.mode = AuthMode::Demo;
    auth.url_private = false;
    auth.client_ip_header = Some(axum::http::HeaderName::from_static("x-real-ip"));
    auth.guest_salt = "test-salt".into();
    auth.cookie_secure = false;
    auth.rate_limit_per_minute = 0;
    auth.guest_max_upload_bytes = 2 * 1024 * 1024;
    auth.providers = vec![];
    auth
}

async fn app_with(auth: AuthSettings) -> Router {
    routes::router(routes::AppState::new(database().await, auth))
}

async fn app() -> Router {
    app_with(service_settings()).await
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn multipart(fixture: &str) -> Vec<u8> {
    let bytes = std::fs::read(format!("tests/fixtures/{fixture}")).unwrap();
    let mut body = format!(
        "--XBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{fixture}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend(bytes);
    body.extend(b"\r\n--XBOUNDARY--\r\n");
    body
}

/// Uploads a fixture with extra request headers; returns the status and body.
async fn upload_with(app: &Router, fixture: &str, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut request = Request::post("/datasets/upload").header("content-type", "multipart/form-data; boundary=XBOUNDARY");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    call(app, request.body(Body::from(multipart(fixture))).unwrap()).await
}

async fn upload(app: &Router, fixture: &str) -> Value {
    let (status, json) = upload_with(app, fixture, &[]).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    json
}

/// Any request with headers and an optional JSON body.
async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Value>) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(json) => {
            request = request.header("content-type", "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), headers)
}

async fn patch(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::patch(uri).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    call(app, request).await
}

async fn get(app: &Router, uri: &str) -> Value {
    let (status, json) = call(app, Request::get(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    json
}

fn skus(result: &Value) -> Vec<(String, f64)> {
    result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["sku"].as_str().unwrap().to_string(), r["price"]["amount"].as_f64().unwrap()))
        .collect()
}

#[tokio::test]
async fn upload_configure_import_query_and_upsert() {
    let app = app().await;
    let uploaded = upload(&app, "catalogue.xlsx").await;
    let products = &uploaded["datasets"][0];
    assert_eq!(products["sheet"], "Products");
    assert_eq!(products["header_row"], 4, "title rows are skipped");
    assert_eq!(uploaded["skipped"][0]["sheet"], "Empty");
    let id = products["dataset_id"].as_str().unwrap();

    let mapping = json!({
        "source": { "header_row": 4 },
        "primary_key": ["sku"],
        "fields": [
            { "source": "SKU", "required": true },
            { "source": "name", "searchable": true },
            { "source": "Unit Price", "path": "price.amount", "type": "number", "precision": 2 },
            { "source": "D", "path": "in_stock", "type": "boolean" }
        ],
        "patterns": [{ "source": "sales_[year]", "target": "sales[].{year}{units}", "type": "integer" }],
        "exclude": ["colour"]
    });
    let (status, bad) = patch(&app, &format!("/datasets/{id}/configure"), json!({ "fields": [{ "source": "nope" }] })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad["errors"][0]["path"], "fields[0].source");

    let (status, configured) = patch(&app, &format!("/datasets/{id}/configure"), mapping.clone()).await;
    assert_eq!(status, StatusCode::OK, "{configured}");
    assert_eq!(
        configured["preview"]["rows"][0],
        json!({ "sku": "A-1", "name": "Red widget", "price": { "amount": 2.5 }, "in_stock": true,
                "sales": [{ "year": 2024, "units": 10 }, { "year": 2025, "units": 12 }] })
    );

    let (status, imported) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!((imported["mode"].as_str(), imported["num_rows"].as_i64()), (Some("replace"), Some(4)));

    let filter = urlencode(r#"{"price.amount":{"$gte":3}}"#);
    let result = get(&app, &format!("/datasets/{id}?filter={filter}&sort=-price.amount")).await;
    assert_eq!(skus(&result), vec![("B-8".into(), 19.99), ("B-7".into(), 12.0), ("A-2".into(), 3.75)]);
    assert_eq!(get(&app, &format!("/datasets/{id}?q=gadget")).await["total"], 2);

    // next month's file, retargeted at the same collection: upsert by sku
    let october = upload(&app, "catalogue-october.xlsx").await;
    let october_id = october["datasets"][0]["dataset_id"].as_str().unwrap().to_string();
    let mut retarget = mapping.clone();
    retarget["collection"] = json!("catalogue / Products");
    let (status, _) = patch(&app, &format!("/datasets/{october_id}/configure"), retarget).await;
    assert_eq!(status, StatusCode::OK);
    let (status, merged) = patch(&app, &format!("/datasets/{october_id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(merged["mode"], "upsert");
    assert_eq!((merged["rows_retained"].as_i64(), merged["num_invalid"].as_i64()), (Some(3), Some(1)));

    let current = get(&app, &format!("/datasets/{october_id}?sort=sku")).await;
    assert_eq!(
        skus(&current),
        vec![("A-1".into(), 2.5), ("A-2".into(), 4.0), ("B-7".into(), 12.0), ("B-8".into(), 19.99), ("B-9".into(), 1.25)]
    );
    let previous = get(&app, &format!("/datasets/{id}")).await;
    assert_eq!(previous["dataset"]["status"], "superseded");
    assert_eq!(previous["dataset"]["collection"]["current"], json!(october_id));
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn preview_size_follows_the_rows_parameter() {
    let app = app().await;
    // sparse.csv: 60 rows, with `note` empty until row 41
    let (status, body) = call(
        &app,
        Request::post("/datasets/upload?rows=10")
            .header("content-type", "multipart/form-data; boundary=XBOUNDARY")
            .body(Body::from(multipart("sparse.csv")))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sheet = &body["datasets"][0];
    assert_eq!(sheet["rows"].as_array().unwrap().len(), 10);
    assert_eq!(sheet["row_count"], 60);
    let id = sheet["dataset_id"].as_str().unwrap();
    let note_samples = |preview: &Value| preview["columns"][2]["samples"].as_array().unwrap().len();

    // the default, with nothing in `note` yet
    let preview = get(&app, &format!("/datasets/{id}/preview")).await;
    assert_eq!(preview["preview"]["rows"].as_array().unwrap().len(), config().preview_rows as usize);
    assert_eq!(note_samples(&preview["preview"]), 0);

    // 50 rows reach the first values of `note`
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure?dry_run=true&rows=50"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["preview"]["rows"].as_array().unwrap().len(), 50);
    assert_eq!(note_samples(&body["preview"]), 1);

    // out-of-range requests are brought into range, not refused
    let preview = get(&app, &format!("/datasets/{id}/preview?rows=3")).await;
    assert_eq!(preview["preview"]["rows"].as_array().unwrap().len(), 10);
    let preview = get(&app, &format!("/datasets/{id}/preview?rows=999999")).await;
    assert_eq!(preview["preview"]["rows"].as_array().unwrap().len(), 60);

    let options = get(&app, "/mapping/options").await;
    assert_eq!(options["preview_rows"]["options"], json!([10, 30, 50, 100, 250, 500, 1000]));
}

fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| c.strip_prefix(&format!("{name}="))?.split(';').next().map(str::to_string))
}

/// Serves `router` on a random local port; returns its base URL.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test]
async fn a_file_loaded_from_a_url_is_named_by_the_server_and_a_web_page_is_refused() {
    use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
    use axum::routing::get as rget;
    let files = serve(
        Router::new()
            // as a web spreadsheet's export answers: no name in the address, one in the headers
            .route(
                "/export",
                rget(|| async { ([(CONTENT_TYPE, "text/csv"), (CONTENT_DISPOSITION, "attachment; filename=\"Members 2026.csv\"")], "email,name\na@example.org,A\n") }),
            )
            // no name anywhere, but a type that says what it is
            .route("/typed", rget(|| async { ([(CONTENT_TYPE, "text/csv; charset=utf-8")], "id\n1\n") }))
            // what a sheet that is not shared gives: a page to sign in on
            .route("/private", rget(|| async { ([(CONTENT_TYPE, "text/html; charset=utf-8")], "<!DOCTYPE html><html><body>Sign in</body></html>") }))
            .route("/disguised.csv", rget(|| async { "<!doctype html><html><body>Sign in</body></html>" }))
            .route("/unknown", rget(|| async { "id\n1\n" })),
    )
    .await;
    let app = app().await;

    let (status, named, _) = send(&app, "POST", "/datasets/upload", &[], Some(json!({ "url": format!("{files}/export?format=csv") }))).await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named["upload"]["filename"], "Members 2026.csv");
    assert_eq!(named["upload"]["source_kind"], "url");
    assert_eq!(named["datasets"][0]["rows"][0]["email"], "a@example.org");

    let (status, typed, _) = send(&app, "POST", "/datasets/upload", &[], Some(json!({ "url": format!("{files}/typed") }))).await;
    assert_eq!(status, StatusCode::OK, "{typed}");
    assert_eq!(typed["upload"]["filename"], "download.csv");

    for page in ["private", "disguised.csv"] {
        let (status, refused, _) = send(&app, "POST", "/datasets/upload", &[], Some(json!({ "url": format!("{files}/{page}") }))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert!(refused["message"].as_str().unwrap().contains("shared publicly"), "{refused}");
    }
    let (status, unknown, _) = send(&app, "POST", "/datasets/upload", &[], Some(json!({ "url": format!("{files}/unknown") }))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{unknown}");

    // with private addresses off, as in demo mode, the same server is out of reach
    let mut public_only = service_settings();
    public_only.url_private = false;
    let app = app_with(public_only).await;
    let (status, refused, _) = send(&app, "POST", "/datasets/upload", &[], Some(json!({ "url": format!("{files}/export") }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
}

#[tokio::test]
async fn service_mode_scopes_tenants_and_accepts_url_and_path_uploads() {
    let shared = std::env::temp_dir().join(format!("sheet-api-shared-{}", std::process::id()));
    std::fs::create_dir_all(shared.join("inbox")).unwrap();
    std::fs::copy("tests/fixtures/prices.ssv", shared.join("inbox/prices.ssv")).unwrap();
    std::fs::write(shared.with_extension("csv"), "secret,data\n1,2\n").unwrap();
    let files = serve(Router::new().route(
        "/files/prices.ssv",
        axum::routing::get(|| async { std::fs::read("tests/fixtures/prices.ssv").unwrap() }),
    ))
    .await;

    let mut auth = service_settings();
    auth.default_ref = None;
    auth.service_token = Some("s3cret".into());
    auth.shared_dir = Some(shared.clone());
    let app = app_with(auth.clone()).await;
    let acme = [("authorization", "Bearer s3cret"), ("x-user-ref", "acme/1")];

    assert_eq!(upload_with(&app, "prices.ssv", &[("x-user-ref", "acme/1")]).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(upload_with(&app, "prices.ssv", &[("authorization", "Bearer s3cret")]).await.0, StatusCode::UNAUTHORIZED);
    let (status, uploaded) = upload_with(&app, "prices.ssv", &acme).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    assert_eq!(uploaded["allowance"]["plan"], "Service");
    let id = uploaded["datasets"][0]["dataset_id"].as_str().unwrap();

    // another tenant can't see or change it
    let other = [("x-service-token", "s3cret"), ("x-user-ref", "globex/7")];
    let (status, _, _) = send(&app, "PATCH", &format!("/datasets/{id}/configure"), &other, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "GET", "/datasets", &other, None).await.1["total"], 0);
    assert_eq!(send(&app, "GET", "/datasets", &acme, None).await.1["total"], 1);

    let (status, copied, _) = send(&app, "POST", "/datasets/upload", &acme, Some(json!({ "path": "inbox/prices.ssv" }))).await;
    assert_eq!(status, StatusCode::OK, "{copied}");
    assert_eq!(copied["upload"]["source_kind"], "transfer");
    assert!(shared.join("inbox/prices.ssv").exists(), "the shared original is left in place");
    let outside = shared.with_extension("csv");
    for escape in ["../".to_string() + outside.file_name().unwrap().to_str().unwrap(), outside.to_string_lossy().to_string()] {
        let (status, _, _) = send(&app, "POST", "/datasets/upload", &acme, Some(json!({ "path": escape }))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{escape}");
    }

    let url = format!("{files}/files/prices.ssv");
    let (status, fetched, _) = send(&app, "POST", "/datasets/upload", &acme, Some(json!({ "url": url, "source": { "decimal_comma": true } }))).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["upload"]["source_kind"], "url");
    assert_eq!(fetched["datasets"][0]["rows"][0]["price"], 1.5);
    let (status, _, _) = send(&app, "POST", "/datasets/upload", &acme, Some(json!({ "url": "file:///etc/passwd" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut restricted = auth;
    restricted.url_hosts = vec!["example.org".into()];
    let app = app_with(restricted).await;
    let (status, _, _) = send(&app, "POST", "/datasets/upload", &acme, Some(json!({ "url": url }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn demo_guests_convert_and_preview_but_cannot_customise_or_list() {
    let app = app_with(demo_settings()).await;
    let guest = [("x-real-ip", "10.0.0.1"), ("user-agent", "TestBrowser/1")];
    // identity headers mean nothing in demo mode
    let (_, me, _) = send(&app, "GET", "/auth/me", &[guest[0], guest[1], ("x-user-ref", "service/local")], None).await;
    assert_eq!((me["account"].as_str(), me["allowance"]["plan"].as_str()), (Some("guest"), Some("Guest")));

    let (status, uploaded) = upload_with(&app, "catalogue.xlsx", &guest).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let id = uploaded["datasets"][0]["dataset_id"].as_str().unwrap().to_string();

    assert_eq!(send(&app, "GET", "/datasets", &guest, None).await.0, StatusCode::FORBIDDEN);
    let custom = json!({ "source": { "header_row": 4 }, "fields": [{ "source": "sku" }], "primary_key": ["sku"] });
    let (status, locked, _) = send(&app, "PATCH", &format!("/datasets/{id}/configure"), &guest, Some(custom)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let paths: Vec<&str> = locked["errors"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["primary_key", "fields"]);
    let (status, _, _) = send(&app, "PATCH", &format!("/datasets/{id}/configure"), &guest, Some(json!({ "source": { "header_row": 4 } }))).await;
    assert_eq!(status, StatusCode::OK);

    // someone on another network can't touch it, but the id works as a public link
    let stranger = [("x-real-ip", "10.0.0.2"), ("user-agent", "TestBrowser/1")];
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{id}/import"), &stranger, None).await.0, StatusCode::NOT_FOUND);
    let (status, imported, _) = send(&app, "PATCH", &format!("/datasets/{id}/import"), &guest, None).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(get(&app, &format!("/datasets/{id}")).await["total"], 4);

    let response = app.clone().oneshot(Request::get(format!("/datasets/{id}/export?format=jsonl")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.headers()["content-type"], "application/x-ndjson");
    assert!(response.headers()["content-disposition"].to_str().unwrap().contains("catalogue___Products.jsonl"));
    let text = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert_eq!(text.lines().count(), 4);
    let (_, all, _) = send(&app, "GET", &format!("/datasets/{id}/export"), &[], None).await;
    assert_eq!(all.as_array().map(Vec::len), Some(4));
    assert_eq!(all[0]["sku"], "A-1");

    let (status, too_big, _) = send(&app, "POST", "/datasets/upload", &guest, Some(json!({ "url": "http://x/a.csv" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{too_big}");
    let mut small = demo_settings();
    small.guest_max_upload_bytes = 100;
    let (status, rejected) = upload_with(&app_with(small).await, "catalogue.xlsx", &guest).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
}

#[tokio::test]
async fn demo_rate_limits_each_client_address() {
    let mut auth = demo_settings();
    auth.rate_limit_per_minute = 3;
    let app = app_with(auth).await;
    for _ in 0..3 {
        assert_eq!(send(&app, "GET", "/", &[("x-real-ip", "10.1.1.1")], None).await.0, StatusCode::OK);
    }
    let (status, body, headers) = send(&app, "GET", "/", &[("x-real-ip", "10.1.1.1")], None).await;
    assert_eq!((status, body["error"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")));
    assert!(headers["retry-after"].to_str().unwrap().parse::<u64>().unwrap() >= 1);
    assert_eq!(send(&app, "GET", "/", &[("x-real-ip", "10.1.1.2")], None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn demo_login_with_a_provider_keeps_the_guest_uploads() {
    use axum::{Form, extract::Query as Q, http::HeaderMap, routing::{get as rget, post as rpost}};
    use std::collections::HashMap;
    let provider = serve(
        Router::new()
            .route(
                "/token",
                rpost(|Form(form): Form<HashMap<String, String>>| async move {
                    let ok = form.get("code").map(String::as_str) == Some("good-code") && form.contains_key("code_verifier");
                    if ok {
                        (StatusCode::OK, axum::Json(json!({ "access_token": "tok123", "token_type": "bearer" })))
                    } else {
                        (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "invalid_grant" })))
                    }
                }),
            )
            .route(
                "/user",
                rget(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer tok123");
                    axum::Json(json!({ "id": 42, "login": "octo", "name": null, "email": null, "avatar_url": "https://img/42" }))
                }),
            )
            .route("/emails", rget(|| async { axum::Json(json!([{ "email": "octo@example.com", "primary": true, "verified": true }])) }))
            .route("/authorize", rget(|Q(_): Q<HashMap<String, String>>| async { "consent screen" })),
    )
    .await;
    let mut auth = demo_settings();
    auth.public_url = "http://api.test".into();
    auth.frontend_url = Some("http://app.test".into());
    auth.providers = vec![Provider {
        name: "github".into(),
        client_id: "client".into(),
        client_secret: "secret".into(),
        auth_url: format!("{provider}/authorize"),
        token_url: format!("{provider}/token"),
        profile_url: format!("{provider}/user"),
        emails_url: Some(format!("{provider}/emails")),
        scopes: vec!["read:user".into()],
    }];
    let app = app_with(auth).await;
    let browser = [("x-real-ip", "10.0.0.9"), ("user-agent", "TestBrowser/2")];
    let uploaded = upload_with(&app, "catalogue.xlsx", &browser).await.1;
    let guest_dataset = uploaded["datasets"][0]["dataset_id"].as_str().unwrap().to_string();
    let (_, me, _) = send(&app, "GET", "/auth/me", &browser, None).await;
    assert_eq!(me["login"][0]["url"], "http://api.test/auth/github/login");

    let (status, _, headers) = send(&app, "GET", "/auth/github/login?return_to=/datasets", &browser, None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers["location"].to_str().unwrap();
    assert!(location.starts_with(&format!("{provider}/authorize?")), "{location}");
    assert!(location.contains("code_challenge=") && location.contains("redirect_uri=http%3A%2F%2Fapi.test%2Fauth%2Fgithub%2Fcallback"));
    let state = cookie_value(&headers, "sheet_login").unwrap();
    assert!(location.contains(&format!("state={state}")));

    let callback = format!("/auth/github/callback?code=good-code&state={state}");
    // a callback link opened in a browser that didn't start the login is refused
    assert_eq!(send(&app, "GET", &callback, &browser, None).await.0, StatusCode::BAD_REQUEST);
    let login_cookie = format!("sheet_login={state}");
    let with_login = [browser[0], browser[1], ("cookie", login_cookie.as_str())];
    let (status, body, headers) = send(&app, "GET", &callback, &with_login, None).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(headers["location"], "http://app.test/datasets");
    let session = cookie_value(&headers, "sheet_session").unwrap();
    assert_eq!(cookie_value(&headers, "sheet_login").as_deref(), Some(""), "the login cookie is cleared");
    assert_eq!(send(&app, "GET", &callback, &with_login, None).await.0, StatusCode::BAD_REQUEST, "states are single use");

    let session_cookie = format!("sheet_session={session}");
    let signed_in = [browser[0], browser[1], ("cookie", session_cookie.as_str())];
    let (_, me, _) = send(&app, "GET", "/auth/me", &signed_in, None).await;
    assert_eq!((me["account"].as_str(), me["user_ref"].as_str()), (Some("registered"), Some("github/42")));
    assert_eq!((me["profile"]["email"].as_str(), me["allowance"]["plan"].as_str()), (Some("octo@example.com"), Some("Registered")));

    // signed in, a file may be loaded from a URL, though never from this machine or a private network
    let (status, inward, _) = send(&app, "POST", "/datasets/upload", &signed_in, Some(json!({ "url": "http://127.0.0.1:9/a.csv" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{inward}");
    assert!(inward["message"].as_str().unwrap().contains("public internet"), "{inward}");
    let (status, inward, _) = send(&app, "POST", "/datasets/upload", &signed_in, Some(json!({ "url": "http://localhost/a.csv" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{inward}");
    let (status, _, _) = send(&app, "POST", "/datasets/upload", &signed_in, Some(json!({ "path": "inbox/a.csv" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "paths are for service mode");

    // the guest's upload came along, and can now be customised
    let (_, history, _) = send(&app, "GET", "/datasets", &signed_in, None).await;
    let ids: Vec<&str> = history["datasets"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&guest_dataset.as_str()), "{history}");
    let custom = json!({ "source": { "header_row": 4 }, "fields": [{ "source": "sku", "required": true }], "primary_key": ["sku"] });
    let (status, body, _) = send(&app, "PATCH", &format!("/datasets/{guest_dataset}/configure"), &signed_in, Some(custom)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _, headers) = send(&app, "POST", "/auth/logout", &signed_in, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(cookie_value(&headers, "sheet_session").as_deref(), Some(""));
    assert_eq!(send(&app, "GET", "/auth/me", &signed_in, None).await.1["account"], "guest");
}




/// An application's signing key, as the application would hold it.
struct Signer {
    issuer: &'static str,
    key: jsonwebtoken::EncodingKey,
    public_key: String,
}

impl Signer {
    fn new(issuer: &'static str) -> Self {
        use base64::Engine;
        use ring::signature::KeyPair;
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        Signer {
            issuer,
            key: jsonwebtoken::EncodingKey::from_ed_der(pkcs8.as_ref()),
            public_key: base64::engine::general_purpose::STANDARD.encode(pair.public_key().as_ref()),
        }
    }

    fn config(&self) -> crate::auth::token::IssuerConfig {
        serde_json::from_value(json!({ "id": self.issuer, "name": "Partner app", "keys": [{ "kid": "k1", "public_key": self.public_key }] })).unwrap()
    }

    /// A token for `sub` with these grants; `edit` changes the claims before signing.
    fn token(&self, sub: &str, grants: Value, edit: impl FnOnce(&mut Value)) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut claims = json!({ "iss": self.issuer, "sub": sub, "aud": "spreadsheet-api", "iat": now, "exp": now + 600, "grants": grants });
        edit(&mut claims);
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        header.kid = Some("k1".into());
        format!("Bearer {}", jsonwebtoken::encode(&header, &claims, &self.key).unwrap())
    }
}

#[tokio::test]
async fn applications_control_access_with_signed_tokens() {
    let db = database().await;
    let mut auth = service_settings();
    auth.default_ref = None;
    let app = routes::router(routes::AppState::new(db.clone(), auth));
    let partner = Signer::new("partner");
    let rival = Signer::new("rival");
    crate::auth::token::register_issuers(&db, &[partner.config(), rival.config()]).await.unwrap();

    // the application's own server manages a tenant's data
    let manage = partner.token("acme/1", json!([{ "resource": "datasets", "actions": ["upload", "configure", "import", "read"] }]), |_| {});
    let manage = [("authorization", manage.as_str())];
    let (_, me, _) = send(&app, "GET", "/auth/me", &manage, None).await;
    assert_eq!((me["account"].as_str(), me["user_ref"].as_str()), (Some("token"), Some("partner/acme/1")));
    assert_eq!((me["allowance"]["plan"].as_str(), me["grants"][0]["resource"].as_str()), (Some("Service"), Some("datasets")));

    let read_only = partner.token("acme/1", json!([{ "resource": "datasets", "actions": ["read"] }]), |_| {});
    assert_eq!(upload_with(&app, "catalogue.xlsx", &[("authorization", read_only.as_str())]).await.0, StatusCode::FORBIDDEN);
    let (status, uploaded) = upload_with(&app, "catalogue.xlsx", &manage).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let id = uploaded["datasets"][0]["dataset_id"].as_str().unwrap().to_string();
    let mapping = json!({ "source": { "header_row": 4 }, "fields": [{ "source": "SKU" }, { "source": "name" }, { "source": "Unit Price", "path": "price" }] });
    let (status, body, _) = send(&app, "PATCH", &format!("/datasets/{id}/configure"), &manage, Some(mapping)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body, _) = send(&app, "PATCH", &format!("/datasets/{id}/import"), &[("authorization", read_only.as_str())], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body, _) = send(&app, "PATCH", &format!("/datasets/{id}/import"), &manage, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(send(&app, "GET", "/datasets", &manage, None).await.1["total"], 2, "one per worksheet");

    // unlisted until the application says otherwise
    assert_eq!(get(&app, &format!("/datasets/{id}")).await["total"], 4);
    let (status, body, _) = send(&app, "PATCH", &format!("/datasets/{id}/access"), &manage, Some(json!({ "visibility": "private" }))).await;
    assert_eq!((status, body["dataset"]["visibility"].as_str()), (StatusCode::OK, Some("private")), "{body}");
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &[], None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}/export"), &[], None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &manage, None).await.1["total"], 4);

    // a viewer is handed a narrow token: one dataset, some rows, some fields
    let narrow = json!([{ "resource": format!("dataset/{id}"), "actions": ["read"],
        "constraints": { "filter": { "sku": { "$in": ["A-1", "B-7"] } }, "fields": ["sku", "name"], "max_page_size": 1 } }]);
    let viewer = partner.token("viewer/9", narrow.clone(), |_| {});
    let viewer = [("authorization", viewer.as_str())];
    let (status, page, _) = send(&app, "GET", &format!("/datasets/{id}?limit=50&sort=sku"), &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!((page["total"].as_i64(), page["limit"].as_i64()), (Some(2), Some(1)));
    assert_eq!(page["rows"], json!([{ "sku": "A-1", "name": "Red widget" }]));
    assert_eq!(page["fields"].as_array().unwrap().len(), 2, "the other fields are not described either");
    // the token's filter cannot be widened, and it grants nothing else
    let all = urlencode(r#"{"$or":[{"sku":"A-2"},{"sku":"A-1"}]}"#);
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}?filter={all}"), &viewer, None).await.1["total"], 1);
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}/export"), &viewer, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{id}/import"), &viewer, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "GET", "/datasets", &viewer, None).await.0, StatusCode::FORBIDDEN);

    let exporter = partner.token("viewer/9", json!([{ "resource": format!("dataset/{id}"), "actions": ["export"], "constraints": { "fields": ["sku"] } }]), |_| {});
    let (status, rows, _) = send(&app, "GET", &format!("/datasets/{id}/export"), &[("authorization", exporter.as_str())], None).await;
    assert_eq!((status, rows.as_array().map(Vec::len)), (StatusCode::OK, Some(4)));
    assert_eq!(rows[0], json!({ "sku": "A-1" }));

    // another application cannot reach this data, whatever its token claims
    let outsider = rival.token("acme/1", json!([{ "resource": format!("dataset/{id}"), "actions": ["read"] }, { "resource": "datasets", "actions": ["read"] }]), |_| {});
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &[("authorization", outsider.as_str())], None).await.0, StatusCode::NOT_FOUND);

    // tokens that must not verify
    let refused = [
        ("signed by another key", rival.token("viewer/9", narrow.clone(), |c| c["iss"] = json!("partner"))),
        ("expired", partner.token("viewer/9", narrow.clone(), |c| {
            c["exp"] = json!(c["iat"].as_u64().unwrap() - 120);
            c["iat"] = json!(c["iat"].as_u64().unwrap() - 600);
        })),
        ("valid for too long", partner.token("viewer/9", narrow.clone(), |c| c["exp"] = json!(c["iat"].as_u64().unwrap() + 86_400))),
        ("for another service", partner.token("viewer/9", narrow.clone(), |c| c["aud"] = json!("someone-else"))),
        ("without iat", partner.token("viewer/9", narrow.clone(), |c| {
            c.as_object_mut().unwrap().remove("iat");
        })),
        ("an unknown resource", partner.token("viewer/9", json!([{ "resource": "endpoint/x", "actions": ["read"] }]), |_| {})),
        ("an unknown issuer", partner.token("viewer/9", narrow.clone(), |c| c["iss"] = json!("nobody"))),
    ];
    for (why, token) in &refused {
        let (status, body, _) = send(&app, "GET", &format!("/datasets/{id}"), &[("authorization", token.as_str())], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{why}: {body}");
    }

    // one token withdrawn early, then the whole application
    let revocable = partner.token("viewer/9", narrow.clone(), |c| c["jti"] = json!("t-1"));
    let revocable = [("authorization", revocable.as_str())];
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &revocable, None).await.0, StatusCode::OK);
    sqlx::query("INSERT INTO revoked_tokens (issuer, jti, expires_at) VALUES ('partner', 't-1', '2999-01-01T00:00:00.000Z')").execute(&db).await.unwrap();
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &revocable, None).await.0, StatusCode::UNAUTHORIZED);
    crate::auth::token::register_issuers(&db, &[rival.config()]).await.unwrap();
    assert_eq!(send(&app, "GET", &format!("/datasets/{id}"), &viewer, None).await.0, StatusCode::UNAUTHORIZED, "an application dropped from the file is disabled");
}

#[tokio::test]
async fn filters_compare_by_type_and_ignore_case_in_any_alphabet() {
    let app = app().await;
    let csv = "name,qty,tags,when\nÉclair,5,a;b,2024-03-01\nzebra,12,b;c,2025-01-15\nApple,,c,2023-12-31\n";
    let mut body = b"--XBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"mixed.csv\"\r\n\r\n".to_vec();
    body.extend(csv.as_bytes());
    body.extend(b"\r\n--XBOUNDARY--\r\n");
    let request = Request::post("/datasets/upload").header("content-type", "multipart/form-data; boundary=XBOUNDARY").body(Body::from(body)).unwrap();
    let (status, uploaded) = call(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let id = uploaded["datasets"][0]["dataset_id"].as_str().unwrap().to_string();
    let mapping = json!({ "fields": [{ "source": "tags", "format": "text[](;)" }, { "source": "name", "searchable": true }] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let names = |result: Value| -> Vec<String> { result["rows"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect() };
    let find = async |filter: Value| names(get(&app, &format!("/datasets/{id}?filter={}", urlencode(&filter.to_string()))).await);
    let rule = |field: &str, op: &str, value: Value| json!({ "field": field, "op": op, "value": value });

    assert_eq!(find(rule("name", "eq", json!("éclair"))).await, ["Éclair"], "case is ignored beyond A to Z");
    assert_eq!(find(rule("name", "starts_with", json!("ÉC"))).await, ["Éclair"]);
    assert_eq!(find(rule("name", "ends_with", json!("RA"))).await, ["zebra"]);
    assert_eq!(find(json!({ "name": "éclair" })).await, Vec::<String>::new(), "the MongoDB form of equality is exact");
    assert_eq!(find(json!({ "qty": { "$gt": 5 } })).await, ["zebra"]);
    assert_eq!(find(json!({ "qty": { "$gte": "5" } })).await, Vec::<String>::new(), "a number is not compared with text");
    assert_eq!(find(json!({ "not": rule("qty", "between", json!([1, 20])) })).await, ["Apple"], "an empty value is outside every range");
    // an empty cell of a text file arrives as "", which exists but is empty
    assert_eq!(find(json!({ "field": "qty", "op": "empty" })).await, ["Apple"]);
    assert_eq!(find(json!({ "qty": { "$exists": false } })).await, Vec::<String>::new());
    assert_eq!(find(json!({ "missing": { "$exists": false } })).await.len(), 3);
    assert_eq!(find(json!({ "qty": { "$ne": 5 } })).await, ["zebra", "Apple"]);
    assert_eq!(find(json!({ "when": { "$gte": "2024-01-01", "$lt": "2025-01-01" } })).await, ["Éclair"]);
    assert_eq!(find(json!({ "name": { "$regex": "^[a-z]+$" } })).await, ["zebra"]);
    assert_eq!(find(json!({ "name": { "$regex": "^a", "$options": "i" } })).await, ["Apple"]);
    assert_eq!(find(json!({ "tags": { "$has": "b" } })).await, ["Éclair", "zebra"]);
    assert_eq!(find(json!({ "tags": { "$all": ["b", "c"] } })).await, ["zebra"]);
    assert_eq!(find(rule("tags", "any", json!(["a", "c"]))).await, ["Éclair", "zebra", "Apple"]);
    assert_eq!(find(json!({ "tags": { "$size": 1 } })).await, ["Apple"]);
    assert_eq!(find(json!({ "name": { "$nin": ["zebra"] } })).await, ["Éclair", "Apple"]);

    assert_eq!(names(get(&app, &format!("/datasets/{id}?sort=-qty")).await), ["zebra", "Éclair", "Apple"]);
    assert_eq!(names(get(&app, &format!("/datasets/{id}?q=eclair")).await), ["Éclair"], "search ignores accents and case");
    assert_eq!(get(&app, &format!("/datasets/{id}?q=%22%20OR%20*")).await["total"], 0, "search syntax in the words is inert");
}

#[tokio::test]
async fn pattern_rules_nest_columns_that_start_or_end_the_same() {
    let app = app().await;
    let csv = "country,sales_west,sales_east,beef_consumption_per_capita,fish_consumption_per_capita\nFR,67.987,49.163,23.1,33.5\nJP,12.5,80.25,9.7,45.2\n";
    let mut body = b"--XBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"food.csv\"\r\n\r\n".to_vec();
    body.extend(csv.as_bytes());
    body.extend(b"\r\n--XBOUNDARY--\r\n");
    let request = Request::post("/datasets/upload").header("content-type", "multipart/form-data; boundary=XBOUNDARY").body(Body::from(body)).unwrap();
    let (status, uploaded) = call(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let sheet = &uploaded["datasets"][0];
    let id = sheet["dataset_id"].as_str().unwrap().to_string();

    // the sheet's own column names suggest both rules
    let suggested: Vec<(&str, &str)> =
        sheet["pattern_suggestions"].as_array().unwrap().iter().map(|s| (s["source"].as_str().unwrap(), s["target"].as_str().unwrap())).collect();
    assert_eq!(suggested, [("{name}_consumption_per_capita", "consumption_per_capita.{name}"), ("sales_{name}", "sales.{name}")]);
    assert_eq!(sheet["pattern_suggestions"][1]["columns"], json!(["sales_west", "sales_east"]));

    let mapping = json!({ "patterns": [
        { "source": "sales_{region}", "target": "sales.{region}" },
        { "source": "{product}_consumption_per_capita", "target": "consumption_per_capita.{product}" }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["preview"]["rows"][0],
        json!({ "country": "FR", "sales": { "west": 67.987, "east": 49.163 }, "consumption_per_capita": { "beef": 23.1, "fish": 33.5 } })
    );
    let (status, body) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = get(&app, &format!("/datasets/{id}?sort=-sales.east")).await;
    assert_eq!(rows["rows"][0]["consumption_per_capita"], json!({ "beef": 9.7, "fish": 45.2 }));
}

/// Uploads `csv` as a one-sheet file and returns the app's id for it.
async fn upload_csv(app: &Router, csv: &str) -> (String, Value) {
    upload_csv_to(app, "/datasets/upload", csv).await
}

/// Uploads CSV text to an upload address, which may carry `?into=` or `?like=`.
async fn upload_csv_to(app: &Router, uri: &str, csv: &str) -> (String, Value) {
    upload_csv_named(app, uri, "sheet.csv", csv).await
}

/// The same under a file name of the caller's choosing, which names the collection.
async fn upload_csv_named(app: &Router, uri: &str, filename: &str, csv: &str) -> (String, Value) {
    let mut body = format!("--XBOUNDARY\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\r\n").into_bytes();
    body.extend(csv.as_bytes());
    body.extend(b"\r\n--XBOUNDARY--\r\n");
    let request = Request::post(uri).header("content-type", "multipart/form-data; boundary=XBOUNDARY").body(Body::from(body)).unwrap();
    let (status, uploaded) = call(app, request).await;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let sheet = uploaded["datasets"][0].clone();
    (sheet["dataset_id"].as_str().unwrap().to_string(), sheet)
}

#[tokio::test]
async fn a_file_uploaded_into_a_dataset_is_checked_against_it_and_appended() {
    let app = app().await;
    let (first, _) = upload_csv(&app, "id,name\n1,a\n2,b\n").await;
    let (status, imported, _) = send(&app, "PATCH", &format!("/datasets/{first}/import"), &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{imported}");

    // the same columns: nothing to warn about, and it joins the first one's collection
    let (second, sheet) = upload_csv_to(&app, &format!("/datasets/upload?into={first}"), "id,name\n3,c\n4,d\n").await;
    let fit = &sheet["compatibility"];
    assert_eq!(fit["compatible"], true, "{fit}");
    assert_eq!(fit["joins"], true);
    assert_eq!(fit["with"]["id"], first.as_str());
    assert_eq!(sheet["collection"]["id"], imported["dataset"]["collection"]["id"]);

    // appended: the rows already there, then the new ones
    let (status, appended, _) = send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({ "mode": "append" }))).await;
    assert_eq!(status, StatusCode::OK, "{appended}");
    assert_eq!(appended["mode"], "append");
    assert_eq!(appended["rows_retained"], 2);
    assert_eq!(appended["rows_imported"], 2);
    assert_eq!(appended["num_rows"], 4);
    let (_, rows, _) = send(&app, "GET", &format!("/datasets/{second}"), &[], None).await;
    let names: Vec<&str> = rows["rows"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    // the first import is still there as it was, under its own id
    let (_, at_first, _) = send(&app, "GET", &format!("/datasets/{first}"), &[], None).await;
    assert_eq!(at_first["total"], 2);
    // the collection's id is the address that follows the rows as they are added to
    let collection = imported["dataset"]["collection"]["id"].as_str().unwrap();
    let (status, lasting, _) = send(&app, "GET", &format!("/datasets/{collection}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{lasting}");
    assert_eq!(lasting["total"], 4);
    assert_eq!(lasting["dataset"]["id"], second.as_str());

    // other columns: previewed all the same, with what differs spelt out
    let (_, other) = upload_csv_to(&app, &format!("/datasets/upload?into={second}"), "id,title,price\nx,c,1.5\n").await;
    let fit = &other["compatibility"];
    assert_eq!(fit["compatible"], false, "{fit}");
    assert_eq!(fit["missing"], json!(["name"]));
    assert_eq!(fit["added"], json!(["title", "price"]));
    assert_eq!(fit["changed"], json!([{ "path": "id", "was": "integer", "now": "string" }]));

    assert_eq!(send(&app, "POST", "/datasets/upload?into=nothing-of-mine", &[], None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_a_dataset_removes_its_rows_and_falls_back_to_the_import_before_it() {
    let app = app().await;
    let (first, _) = upload_csv(&app, "id,name\n1,a\n2,b\n").await;
    let (_, imported, _) = send(&app, "PATCH", &format!("/datasets/{first}/import"), &[], Some(json!({}))).await;
    let collection = imported["dataset"]["collection"]["id"].as_str().unwrap().to_string();
    let (second, _) = upload_csv_to(&app, &format!("/datasets/upload?into={first}"), "id,name\n3,c\n").await;
    let (status, _, _) = send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({ "mode": "append" }))).await;
    assert_eq!(status, StatusCode::OK);
    let source = |id: &str| {
        let id = id.to_string();
        let app = app.clone();
        async move { get(&app, &format!("/datasets?limit=50")).await["datasets"].as_array().unwrap().iter().find(|d| d["id"] == id.as_str()).cloned() }
    };
    assert_eq!(source(&second).await.unwrap()["source_available"], true);

    // another tenant cannot delete it, and is told nothing about it
    let (status, _, _) = send(&app, "DELETE", &format!("/datasets/{second}"), &[("x-user-ref", "someone-else")], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // the latest import goes: the collection serves the one before it again
    let (status, gone, _) = send(&app, "DELETE", &format!("/datasets/{second}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["deleted"], second.as_str());
    assert_eq!(gone["collection"]["current"], first.as_str());
    assert_eq!(gone["collection"]["removed"], false);
    assert_eq!(gone["source_removed"], true);
    assert_eq!(send(&app, "GET", &format!("/datasets/{second}"), &[], None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "DELETE", &format!("/datasets/{second}"), &[], None).await.0, StatusCode::NOT_FOUND);
    assert!(source(&second).await.is_none());
    let (status, lasting, _) = send(&app, "GET", &format!("/datasets/{collection}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{lasting}");
    assert_eq!(lasting["total"], 2);
    assert_eq!(lasting["dataset"]["id"], first.as_str());
    assert_eq!(lasting["dataset"]["status"], "imported");

    // the last one takes the collection with it, and its name is free again
    let (status, gone, _) = send(&app, "DELETE", &format!("/datasets/{first}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["collection"]["removed"], true);
    assert_eq!(send(&app, "GET", &format!("/datasets/{collection}"), &[], None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/datasets").await["total"], 0);
    let (again, sheet) = upload_csv(&app, "id,name\n1,a\n").await;
    assert_eq!(sheet["collection"]["name"], imported["dataset"]["collection"]["name"]);
    assert_eq!(send(&app, "DELETE", &format!("/datasets/{again}"), &[], None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_schema_can_be_named_listed_and_used_for_other_files_with_the_same_columns() {
    let app = app().await;
    let (first, sheet) = upload_csv(&app, "Product Code,Unit Price\nA1,9.5\nB2,4\n").await;
    let schema = sheet["schema"]["id"].as_str().unwrap().to_string();
    assert_eq!(sheet["schema"]["custom"], false, "named after its collection until someone names it");
    let mapping = json!({ "source": { "header_row": 1 }, "fields": [{ "source": "product_code", "path": "sku" }, { "source": "unit_price", "path": "price", "type": "number" }], "primary_key": ["sku"] });
    let (status, configured, _) = send(&app, "PATCH", &format!("/datasets/{first}/configure"), &[], Some(mapping)).await;
    assert_eq!(status, StatusCode::OK, "{configured}");
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{first}/import"), &[], Some(json!({}))).await.0, StatusCode::OK);

    // a name and a description of its own
    let named = json!({ "name": "Price list", "description": "One row per product, keyed by SKU" });
    let (status, updated, _) = send(&app, "PATCH", &format!("/schemas/{schema}"), &[], Some(named)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["schema"]["name"], "Price list");
    assert_eq!(updated["schema"]["custom"], true);
    assert_eq!(send(&app, "PATCH", &format!("/schemas/{schema}"), &[], Some(json!({ "name": "  " }))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&app, "PATCH", &format!("/schemas/{schema}"), &[("x-user-ref", "someone-else")], Some(json!({ "name": "Mine" }))).await.0, StatusCode::NOT_FOUND);

    // listed with its fields, key and what uses it; the dataset names it too
    let listed = get(&app, "/schemas").await;
    assert_eq!(listed["total"], 1, "{listed}");
    let entry = &listed["schemas"][0];
    assert_eq!(entry["name"], "Price list");
    assert_eq!(entry["description"], "One row per product, keyed by SKU");
    assert_eq!(entry["primary_key"], json!(["sku"]));
    assert_eq!(entry["datasets"], 1);
    assert_eq!(entry["version"]["status"], "published");
    let paths: Vec<&str> = entry["fields"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["sku", "price"]);
    assert_eq!(get(&app, "/datasets").await["datasets"][0]["schema"]["name"], "Price list");
    assert_eq!(get(&app, "/schemas").await["schemas"].as_array().unwrap().len(), 1);

    // another file with the same columns: read with the schema, in a collection of its own
    let (second, sheet) = upload_csv_to(&app, "/datasets/upload?schema=Price%20list", "Product Code,Unit Price\nC3,1.25\n").await;
    assert_eq!(sheet["schema"]["id"], schema.as_str());
    assert_eq!(sheet["compatibility"]["compatible"], true, "{}", sheet["compatibility"]);
    assert_eq!(sheet["compatibility"]["with"], json!({ "kind": "schema", "id": schema, "name": "Price list" }));
    assert_eq!(sheet["compatibility"]["joins"], false);
    assert_ne!(sheet["collection"]["id"], configured["dataset"]["collection"]["id"]);
    assert_eq!(sheet["rows"][0], json!({ "sku": "C3", "price": 1.25 }));
    // saved as it stands, the way the web app does before every import: no new version
    let (status, saved, _) = send(&app, "PATCH", &format!("/datasets/{second}/configure"), &[], Some(sheet["mapping"].clone())).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({}))).await.0, StatusCode::OK);
    let entry = get(&app, "/schemas").await["schemas"][0].clone();
    assert_eq!(entry["datasets"], 2);
    assert_eq!(entry["collections"].as_array().unwrap().len(), 2);
    assert_eq!(entry["versions"], 1, "nothing was changed, so no new version: {entry}");

    // a file without one of its columns is previewed all the same, with what is missing
    let (third, sheet) = upload_csv_to(&app, &format!("/datasets/upload?schema={schema}"), "Product Code,Colour\nD4,red\n").await;
    assert_eq!(sheet["compatibility"]["compatible"], false);
    assert_eq!(sheet["compatibility"]["missing"], json!(["price"]), "{sheet}");
    assert_eq!(send(&app, "POST", "/datasets/upload?schema=nothing-of-mine", &[], None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "POST", &format!("/datasets/upload?schema={schema}&like={first}"), &[], None).await.0, StatusCode::BAD_REQUEST);

    // a file uploaded on its own account is put under the schema afterwards: read with
    // its settings, and the schema made for it at upload is gone
    let (late, plain) = upload_csv_named(&app, "/datasets/upload", "march.csv", "Product Code,Unit Price\nF6,3.5\n").await;
    assert_ne!(plain["schema"]["id"], schema.as_str());
    assert_eq!(get(&app, "/schemas").await["total"], 2);
    let (status, applied, _) = send(&app, "PATCH", &format!("/datasets/{late}/schema"), &[], Some(json!({ "schema": "Price list" }))).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["dataset"]["schema"]["id"], schema.as_str());
    assert_eq!(applied["preview"]["schema"]["name"], "Price list");
    assert_eq!(applied["preview"]["compatibility"]["compatible"], true, "{}", applied["preview"]["compatibility"]);
    assert_eq!(applied["preview"]["rows"][0], json!({ "sku": "F6", "price": 3.5 }));
    assert_eq!(applied["preview"]["mapping"]["primary_key"], json!(["sku"]));
    assert_eq!(get(&app, "/schemas").await["total"], 1, "the schema it started with is not left behind");
    assert_eq!(get(&app, "/schemas").await["schemas"][0]["columns"], json!(["product_code", "unit_price"]));
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{late}/schema"), &[], Some(json!({ "schema": "no such" }))).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{late}/import"), &[], Some(json!({}))).await.0, StatusCode::OK);
    assert_eq!(send(&app, "DELETE", &format!("/datasets/{late}"), &[], None).await.0, StatusCode::OK);

    // in use, it cannot be deleted; named, it outlives its datasets and is then free to go
    assert_eq!(send(&app, "DELETE", &format!("/schemas/{schema}"), &[], None).await.0, StatusCode::CONFLICT);
    for id in [&first, &second, &third] {
        assert_eq!(send(&app, "DELETE", &format!("/datasets/{id}"), &[], None).await.0, StatusCode::OK);
    }
    let kept = get(&app, "/schemas").await;
    assert_eq!(kept["total"], 1, "{kept}");
    assert_eq!(kept["schemas"][0]["datasets"], 0);
    let (fourth, sheet) = upload_csv_to(&app, &format!("/datasets/upload?schema={schema}"), "Product Code,Unit Price\nE5,2\n").await;
    assert_eq!(sheet["rows"][0]["sku"], "E5");
    assert_eq!(sheet["rows"][0]["price"].as_f64(), Some(2.0));
    assert_eq!(send(&app, "DELETE", &format!("/datasets/{fourth}"), &[], None).await.0, StatusCode::OK);
    assert_eq!(send(&app, "DELETE", &format!("/schemas/{schema}"), &[], None).await.0, StatusCode::OK);
    assert_eq!(get(&app, "/schemas").await["total"], 0);
}

#[tokio::test]
async fn a_compound_primary_key_decides_which_appended_rows_update_and_which_are_new() {
    let app = app().await;
    let (first, _) = upload_csv(&app, "sku,region,qty\na,north,1\na,south,2\nb,north,3\n").await;
    let keyed = json!({ "primary_key": ["sku", "region"] });
    let (status, configured, _) = send(&app, "PATCH", &format!("/datasets/{first}/configure"), &[], Some(keyed)).await;
    assert_eq!(status, StatusCode::OK, "{configured}");
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{first}/import"), &[], Some(json!({}))).await.0, StatusCode::OK);

    let (second, sheet) = upload_csv_to(&app, &format!("/datasets/upload?into={first}"), "sku,region,qty\na,south,20\nc,north,4\n").await;
    assert_eq!(sheet["compatibility"]["primary_key"], json!(["sku", "region"]));
    assert_eq!(sheet["compatibility"]["key_missing"], json!([]));

    // with a key there is no plain append: a key would be stored twice
    let refused = send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({ "mode": "append" }))).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);

    let (status, merged, _) = send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(merged["mode"], "upsert");
    assert_eq!(merged["rows_retained"], 2);
    assert_eq!(merged["num_rows"], 4);
    let (_, rows, _) = send(&app, "GET", &format!("/datasets/{second}?sort=sku,region"), &[], None).await;
    let seen: Vec<String> = rows["rows"].as_array().unwrap().iter().map(|r| format!("{}/{}={}", r["sku"].as_str().unwrap(), r["region"].as_str().unwrap(), r["qty"])).collect();
    assert_eq!(seen, ["a/north=1", "a/south=20", "b/north=3", "c/north=4"]);

    // a file without one of the key's columns is flagged before anything is imported
    let (_, short) = upload_csv_to(&app, &format!("/datasets/upload?into={second}"), "sku,qty\na,9\n").await;
    assert_eq!(short["compatibility"]["compatible"], false);
    assert_eq!(short["compatibility"]["key_missing"], json!(["region"]));
}

#[tokio::test]
async fn a_new_upload_can_start_from_the_settings_of_another_dataset() {
    let app = app().await;
    let (first, _) = upload_csv(&app, "id,product_name_long\n1,a\n").await;
    let renamed = json!({ "fields": [{ "source": "product_name_long", "path": "name" }] });
    assert_eq!(send(&app, "PATCH", &format!("/datasets/{first}/configure"), &[], Some(renamed)).await.0, StatusCode::OK);
    let (_, imported, _) = send(&app, "PATCH", &format!("/datasets/{first}/import"), &[], Some(json!({}))).await;

    let (second, sheet) = upload_csv_to(&app, &format!("/datasets/upload?like={first}"), "id,product_name_long\n7,z\n").await;
    // its own collection, under a name that is not the first one's
    assert_ne!(sheet["collection"]["id"], imported["dataset"]["collection"]["id"]);
    assert_eq!(sheet["compatibility"]["joins"], false);
    assert_eq!(sheet["compatibility"]["compatible"], true, "{}", sheet["compatibility"]);
    // the rename came with it
    assert_eq!(sheet["mapping"]["fields"][0]["path"], "name");
    assert_eq!(sheet["rows"][0]["name"], "z");

    assert_eq!(send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({}))).await.0, StatusCode::OK);
    // the first is untouched
    let (_, rows, _) = send(&app, "GET", &format!("/datasets/{first}"), &[], None).await;
    assert_eq!(rows["total"], 1);
    assert_eq!(rows["rows"][0]["name"], "a");
}

#[tokio::test]
async fn an_imported_dataset_keeps_its_source_file_and_can_be_mapped_and_imported_again() {
    let app = app().await;
    let (id, _) = upload_csv(&app, "id,product_name_long\n1,a\n2,b\n").await;
    let (status, imported, _) = send(&app, "PATCH", &format!("/datasets/{id}/import"), &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(imported["dataset"]["source_available"], true);

    // the saved settings come back with a preview of the file, for changing them
    let (status, preview, _) = send(&app, "GET", &format!("/datasets/{id}/preview"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["preview"]["rows"][0]["product_name_long"], "a");

    let renamed = json!({ "fields": [{ "source": "product_name_long", "path": "name" }] });
    let (status, configured, _) = send(&app, "PATCH", &format!("/datasets/{id}/configure"), &[], Some(renamed)).await;
    assert_eq!(status, StatusCode::OK, "{configured}");
    let (status, again, _) = send(&app, "PATCH", &format!("/datasets/{id}/import"), &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    let (_, rows, _) = send(&app, "GET", &format!("/datasets/{id}"), &[], None).await;
    assert_eq!(rows["rows"][0]["name"], "a");
}

#[tokio::test]
async fn the_dataset_list_can_be_narrowed_by_status_and_turned_oldest_first() {
    let app = app().await;
    let (first, _) = upload_csv(&app, "id,name\n1,a\n").await;
    let (second, _) = upload_csv(&app, "ref,title\n1,b\n2,c\n").await;
    let (status, imported, _) = send(&app, "PATCH", &format!("/datasets/{second}/import"), &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{imported}");

    // newest first, unless asked otherwise
    let ids = |list: &Value| list["datasets"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let (_, newest, _) = send(&app, "GET", "/datasets", &[], None).await;
    assert_eq!(ids(&newest), [second.as_str(), first.as_str()]);
    let (_, oldest, _) = send(&app, "GET", "/datasets?sort=created_at", &[], None).await;
    assert_eq!(ids(&oldest), [first.as_str(), second.as_str()]);

    // only what has been imported, and the total counts the same
    let (_, done, _) = send(&app, "GET", "/datasets?status=imported", &[], None).await;
    assert_eq!(done["total"], 1);
    assert_eq!(ids(&done), [second.as_str()]);
    assert_eq!(done["datasets"][0]["num_rows"], 2);
    let (_, either, _) = send(&app, "GET", "/datasets?status=imported,mapping", &[], None).await;
    assert_eq!(either["total"], 2);

    assert_eq!(send(&app, "GET", "/datasets?status=done", &[], None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send(&app, "GET", "/datasets?sort=name", &[], None).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn pattern_rules_build_lists_and_leave_out_empty_cells() {
    let app = app().await;
    let csv = "id,filename_1,filename_2,filename_3,sales_de,sales_fr,sales_it\n1,abc.jpg,def.jpg,ghi.jpg,398373.98,832637.98,647631.98\n2,jkl.jpg,,mno.jpg,10.5,,30\n3,,,,,,\n";
    let (id, _) = upload_csv(&app, csv).await;
    let mapping = json!({ "patterns": [
        { "source": "filename_{n}", "target": "filenames[]" },
        { "source": "sales_{cc}", "target": "sales[]{cc}{value}" }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["preview"]["rows"];
    assert_eq!(
        rows[0],
        json!({ "id": 1, "filenames": ["abc.jpg", "def.jpg", "ghi.jpg"], "sales": [
            { "cc": "de", "value": 398373.98 }, { "cc": "fr", "value": 832637.98 }, { "cc": "it", "value": 647631.98 }
        ] })
    );
    assert_eq!(rows[1], json!({ "id": 2, "filenames": ["jkl.jpg", "mno.jpg"], "sales": [{ "cc": "de", "value": 10.5 }, { "cc": "it", "value": 30 }] }));
    assert_eq!(rows[2], json!({ "id": 3, "filenames": [], "sales": [] }));

    // the stored rows are the same, and a pattern in `exclude` leaves out every column it fits
    let mapping = json!({ "patterns": [{ "source": "sales_{cc}", "target": "sales[].{cc}{value}" }], "exclude": ["filename_*"] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = get(&app, &format!("/datasets/{id}")).await;
    assert_eq!(stored["rows"][1], json!({ "id": 2, "sales": [{ "cc": "de", "value": 10.5 }, { "cc": "it", "value": 30 }] }));
}

#[tokio::test]
async fn home_lists_every_route_with_its_method_and_parameters() {
    let app = app().await;
    let home = get(&app, "/").await;
    let routes = home["routes"].as_object().unwrap();
    for (name, route) in routes {
        assert!(route["method"].is_string() && route["path"].is_string() && route["description"].is_string(), "{name}: {route}");
        // every `{name}` in a path is explained
        let path = route["path"].as_str().unwrap();
        for part in path.split('/').filter(|p| p.starts_with('{')) {
            assert!(route["path_params"][part.trim_matches(['{', '}'])].is_string(), "{name} does not explain {part}");
        }
    }
    let listed: Vec<(&str, &str)> = routes.values().map(|r| (r["method"].as_str().unwrap(), r["path"].as_str().unwrap())).collect();
    for expected in [
        ("GET", "/"), ("POST", "/datasets/upload"), ("GET", "/datasets"), ("GET", "/datasets/{id}"), ("GET", "/datasets/{id}/export"),
        ("GET", "/datasets/{id}/preview"), ("PATCH", "/datasets/{id}/configure"), ("PATCH", "/datasets/{id}/import"), ("PATCH", "/datasets/{id}/schema"),
        ("PATCH", "/datasets/{id}/access"), ("DELETE", "/datasets/{id}"), ("GET", "/schemas"), ("PATCH", "/schemas/{id}"), ("DELETE", "/schemas/{id}"), ("GET", "/auth/me"), ("GET", "/mapping/options"),
    ] {
        assert!(listed.contains(&expected), "{expected:?} is not listed");
    }
    assert_eq!(routes["dataset"]["query_params"].as_object().unwrap().len(), 7);
    assert!(!routes.contains_key("login"), "sign-in routes exist only in demo mode");

    let demo = get(&app_with(demo_settings()).await, "/").await;
    assert_eq!(demo["routes"]["login"]["path"], "/auth/{provider}/login");
    assert_eq!(demo["routes"]["logout"]["method"], "POST");
}

#[tokio::test]
async fn a_long_worksheet_is_imported_as_far_as_the_row_limit() {
    let app = app().await;
    let (id, _) = upload_csv(&app, "id,name\n1,a\n2,b\n3,c\n4,d\n").await;
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), json!({ "source": { "max_rows": 3 } })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, imported) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!((imported["num_rows"].as_i64(), imported["truncated"].as_bool(), imported["row_limit"].as_i64()), (Some(3), Some(true), Some(3)));

    // exactly at the limit is not cut short
    let (id, _) = upload_csv(&app, "id,name\n1,a\n2,b\n3,c\n").await;
    patch(&app, &format!("/datasets/{id}/configure"), json!({ "source": { "max_rows": 3 } })).await;
    let (_, imported) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!((imported["num_rows"].as_i64(), imported["truncated"].as_bool()), (Some(3), Some(false)), "{imported}");
}

#[tokio::test]
async fn a_field_can_be_left_out_of_rows_where_it_is_empty() {
    let app = app().await;
    let csv = "id,note,qty,width,height,kept,ok,day\n1,hello,5,2,3,x,yes,2024-01-02\n2,,n/a,,,,maybe,soon\n3,,,,,,,\n";
    let (id, _) = upload_csv(&app, csv).await;
    let mapping = json!({ "fields": [
        { "source": "note", "omit_empty": true },
        { "source": "qty", "type": "integer", "omit_empty": true },
        { "source": "width", "path": "size.width", "type": "integer", "omit_empty": true },
        { "source": "height", "path": "size.height", "type": "integer", "omit_empty": true },
        { "source": "ok", "type": "boolean", "omit_empty": true },
        { "source": "day", "type": "date", "omit_empty": true }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["preview"]["rows"];
    assert_eq!(rows[0]["note"], "hello");
    assert_eq!((rows[0]["qty"].as_i64(), rows[0]["size"]["width"].as_i64()), (Some(5), Some(2)));
    let second = rows[1].as_object().unwrap();
    // empty text, values that cannot be read as the field's type, and an object left with nothing in it
    assert_eq!((rows[0]["ok"].as_bool(), rows[0]["day"].as_str()), (Some(true), Some("2024-01-02")));
    for gone in ["note", "qty", "size", "ok", "day"] {
        assert!(!second.contains_key(gone), "{gone} should be left out: {}", rows[1]);
    }
    assert!(second.contains_key("kept"), "a column without the option keeps its key: {}", rows[1]);
    // a blank date cell is empty too, not a made-up date
    let third = rows[2].as_object().unwrap();
    for gone in ["note", "qty", "size", "ok", "day"] {
        assert!(!third.contains_key(gone), "{gone} should be left out: {}", rows[2]);
    }

    let (status, imported) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    let stored = get(&app, &format!("/datasets/{id}")).await;
    let second = stored["rows"][1].as_object().unwrap();
    assert!(!second.contains_key("note") && !second.contains_key("qty") && !second.contains_key("size"), "{}", stored["rows"][1]);
}

#[tokio::test]
async fn scientific_notation_is_read_in_columns_set_to_a_number() {
    let app = app().await;
    let (id, sheet) = upload_csv(&app, "id,code,amount,count\n1,1E5,1.5e3,2.5e2\n2,12E3,6.02E23,1e0\n").await;
    // left alone, text that only looks like a number stays text
    assert_eq!(sheet["rows"][0]["amount"], "1.5e3", "{sheet}");
    let mapping = json!({ "fields": [
        { "source": "amount", "type": "number" },
        { "source": "count", "type": "integer" }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["preview"]["rows"];
    assert_eq!((rows[0]["code"].as_str(), rows[0]["amount"].as_f64(), rows[0]["count"].as_i64()), (Some("1E5"), Some(1500.0), Some(250)));
    assert_eq!((rows[1]["amount"].as_f64(), rows[1]["count"].as_i64()), (Some(6.02e23), Some(1)));
}

#[tokio::test]
async fn whole_numbers_are_cut_off_or_rounded_to_the_nearest() {
    let app = app().await;
    let (id, _) = upload_csv(&app, "id,cut,near,also\n1,1.999,1.999,1.5\n2,-1.5,-1.5,1.499\n").await;
    let mapping = json!({ "fields": [
        { "source": "cut", "type": "integer" },
        { "source": "near", "type": "integer", "format": "d0" },
        { "source": "also", "type": "number", "precision": 0 }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["preview"]["rows"];
    assert_eq!((rows[0]["cut"].as_i64(), rows[0]["near"].as_i64(), rows[0]["also"].as_i64()), (Some(1), Some(2), Some(2)), "{rows}");
    assert_eq!((rows[1]["cut"].as_i64(), rows[1]["near"].as_i64(), rows[1]["also"].as_i64()), (Some(-1), Some(-2), Some(1)), "{rows}");
}

#[tokio::test]
async fn columns_are_joined_as_text_or_as_a_datetime_and_split_into_named_parts() {
    let app = app().await;
    let csv = "id,first,middle,last,area,number,day,start,screen\n\
        1,Ada,King,Lovelace,020,7946,19/07/2026,5:45 PM,1024x800\n\
        2,Alan,,Turing,0161,496,20/07/2026,9.05,640x480\n\
        3,Grace,,Hopper,,,21/07/2026,,\n";
    let (id, _) = upload_csv(&app, csv).await;
    let mapping = json!({
        "source": { "datetime": "simple" },
        "fields": [
            { "source": "first", "path": "name", "join": { "with": ["middle", "last"] } },
            { "source": "area", "path": "phone", "join": { "with": ["Number"], "separator": "-", "keep_sources": true } },
            { "source": "day", "path": "starts_at", "join": { "with": ["start"], "mode": "datetime" } },
            { "source": "screen", "type": "integer", "parts": { "names": ["width", "height"], "separator": "x" } }
        ]
    });
    let (status, body) = patch(&app, &format!("/datasets/{id}/configure"), mapping.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = &body["preview"]["rows"];
    assert_eq!(rows[0], json!({
        "id": 1, "name": "Ada King Lovelace", "phone": "020-7946", "number": "7946",
        "starts_at": "2026-07-19T17:45:00", "screen": { "width": 1024, "height": 800 }
    }), "{rows}");
    // an empty cell takes no part in joined text; a dot stands for the colon in a time
    assert_eq!((rows[1]["name"].as_str(), rows[1]["starts_at"].as_str()), (Some("Alan Turing"), Some("2026-07-20T09:05:00")), "{rows}");
    // a date with no time is midnight
    assert_eq!(rows[2]["starts_at"], "2026-07-21T00:00:00", "{rows}");
    assert!(rows[0].get("middle").is_none() && rows[0].get("start").is_none(), "joined columns are not fields of their own: {rows}");

    // the parts are fields of the stored schema, and the rows are imported as previewed
    let (status, imported) = patch(&app, &format!("/datasets/{id}/import"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    let stored = get(&app, &format!("/datasets/{id}")).await;
    assert_eq!(stored["rows"][0]["screen"]["height"], 800, "{stored}");
    assert_eq!(stored["rows"][0]["starts_at"], "2026-07-19T17:45:00", "{stored}");

    // what does not fit is reported where it is in the document
    let (other, _) = upload_csv(&app, csv).await;
    let bad = json!({ "fields": [
        { "source": "first", "join": { "with": ["nobody"] } },
        { "source": "day", "join": { "with": ["start", "last"], "mode": "datetime" } },
        { "source": "screen", "parts": { "names": ["width", "wide high", "width"] } },
        { "source": "area", "join": { "with": ["area"] } }
    ] });
    let (status, body) = patch(&app, &format!("/datasets/{other}/configure"), bad).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let text = body.to_string();
    for path in ["fields[0].join.with[0]", "fields[1].join.with", "fields[2].parts.names[1]", "fields[2].parts.names[2]", "fields[3].join.with[0]"] {
        assert!(text.contains(path), "{path} should be reported: {body}");
    }
}
