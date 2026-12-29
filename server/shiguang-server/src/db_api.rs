use crate::api::ServerState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use shiguang_protocol::*;
use std::sync::Arc;

pub fn routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/databases", get(list_databases).post(create_database))
        .route(
            "/databases/:id",
            get(get_database)
                .put(update_database)
                .delete(delete_database),
        )
        .route("/databases/:id/test", post(test_database))
        .route("/databases/:id/tables", get(list_tables))
        .route("/databases/:id/schema", get(get_schema))
        .route("/databases/:id/query", post(query_database))
}

fn bad_req(msg: impl ToString) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.to_string() }))).into_response()
}

fn not_found(msg: impl ToString) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": msg.to_string() }))).into_response()
}

async fn list_databases(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.list_databases() {
        Ok(list) => Json(list).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn get_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.get_database(&id) {
        Ok(Some(db)) => Json(db).into_response(),
        Ok(None) => not_found("未找到指定数据库连接"),
        Err(e) => bad_req(e),
    }
}

async fn create_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<UpsertDatabaseRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.create_database(req) {
        Ok(db) => Json(db).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn update_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<UpsertDatabaseRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.update_database(&id, req) {
        Ok(db) => Json(db).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn delete_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.delete_database(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn test_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    let res = state.db.test_connection(&id).await;
    Json(res).into_response()
}

#[derive(Deserialize)]
struct TablesQuery {
    #[serde(default)]
    database: Option<String>,
}

async fn list_tables(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<TablesQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.list_tables(&id, q.database.as_deref()).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}

#[derive(Deserialize)]
struct SchemaQuery {
    table: String,
    #[serde(default)]
    schema: Option<String>,
}

async fn get_schema(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SchemaQuery>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state
        .db
        .get_table_schema(&id, &q.table, q.schema.as_deref())
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}

async fn query_database(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<DbQueryRequest>,
) -> Response {
    if let Err(r) = state.authenticate(&headers, None) {
        return r;
    }
    match state.db.execute_sql(&id, req).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => bad_req(e),
    }
}
