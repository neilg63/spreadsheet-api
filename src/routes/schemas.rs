//! The caller's schemas: what a row of a collection looks like and how a worksheet is
//! read into it, kept as numbered versions. A schema starts out named after the
//! collection it was made for; given a name and description of its own it can be found
//! again and used for other files with the same columns (`POST /datasets/upload?schema=`).

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use crate::{
    auth::{Action, Caller},
    config::config,
    error::{ApiError, ApiResult},
    store,
};

const MAX_NAME: usize = 120;
const MAX_DESCRIPTION: usize = 2000;

#[derive(Debug, Default, Deserialize)]
pub struct ListParams {
    pub limit: Option<u32>,
    pub start: Option<u32>,
    /// 1-based page, as an alternative to `start`.
    pub page: Option<u32>,
}

/// Schemas belong to an account: a guest has none to keep, and an access token acts
/// for its owner only where it is granted `action` on the owner's datasets.
fn account(caller: &Caller, action: Action) -> ApiResult<()> {
    if caller.is_guest() {
        return Err(ApiError::Forbidden("sign in to keep and reuse schemas".into()));
    }
    caller.require_own(action)
}

/// GET /schemas: the caller's schemas, the most recently changed first.
pub async fn list(State(state): State<AppState>, caller: Caller, Query(params): Query<ListParams>) -> ApiResult<Json<Value>> {
    account(&caller, Action::Read)?;
    store::touch_principal(&state.db, &caller.me).await?;
    let limit = params.limit.unwrap_or(config().default_page_size).clamp(1, config().max_page_size);
    let start = params.start.unwrap_or_else(|| params.page.unwrap_or(1).saturating_sub(1) * limit);
    let (total, schemas) = store::list_schemas(&state.db, &caller.me, start, limit).await?;
    Ok(Json(json!({ "total": total, "start": start, "limit": limit, "schemas": schemas })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// PATCH /schemas/{id}: gives the schema a name, a description or both.
/// Body: `{"name": "...", "description": "..."}`; an empty description clears it.
pub async fn update(State(state): State<AppState>, caller: Caller, Path(id): Path<String>, Json(body): Json<UpdateRequest>) -> ApiResult<Json<Value>> {
    account(&caller, Action::Configure)?;
    store::touch_principal(&state.db, &caller.me).await?;
    if !store::plan_features(&state.db, &caller.me.id()).await?.iter().any(|f| f == "custom_schema") {
        return Err(ApiError::Forbidden("naming schemas needs a plan with the 'custom_schema' feature".into()));
    }
    let name = body.name.as_deref().map(str::trim);
    match name {
        Some("") => return Err(ApiError::BadRequest("a schema needs a name".into())),
        Some(name) if name.chars().count() > MAX_NAME => return Err(ApiError::BadRequest(format!("a schema name has at most {MAX_NAME} characters"))),
        _ => {}
    }
    if body.description.as_deref().is_some_and(|d| d.chars().count() > MAX_DESCRIPTION) {
        return Err(ApiError::BadRequest(format!("a schema description has at most {MAX_DESCRIPTION} characters")));
    }
    if name.is_none() && body.description.is_none() {
        return Err(ApiError::BadRequest("send a name, a description or both".into()));
    }
    store::update_schema(&state.db, &caller.me, &id, name, body.description.as_deref()).await?;
    Ok(Json(json!({ "schema": store::get_schema(&state.db, &caller.me, &id).await? })))
}

/// DELETE /schemas/{id}: removes a schema and its versions, once no dataset uses it.
pub async fn remove(State(state): State<AppState>, caller: Caller, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    account(&caller, Action::Delete)?;
    store::touch_principal(&state.db, &caller.me).await?;
    store::delete_schema(&state.db, &caller.me, &id).await?;
    Ok(Json(json!({ "deleted": id })))
}
