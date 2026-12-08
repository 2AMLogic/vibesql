//! Server-level acceptance test for #6444: a blob uploaded through
//! `POST /api/storage/upload` (standalone mode) reports its real byte length
//! from `SELECT STORAGE_SIZE(...)` issued through `POST /api/query` on the same
//! server, and an unknown id reports NULL.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use tower::ServiceExt;
use vibesql_storage::BlobStorageConfig;

use super::{rest::create_http_router_with_storage_config, types::BlobUploadResponse};
use crate::{registry::DatabaseRegistry, subscription::SubscriptionManager};

async fn app() -> Router {
    let registry = DatabaseRegistry::new();
    registry
        .register_database(crate::http::DEFAULT_DATABASE_NAME, vibesql_storage::Database::new())
        .await;
    let db = registry
        .get_or_create(crate::http::DEFAULT_DATABASE_NAME)
        .await
        .expect("open default database");
    let memory_config =
        BlobStorageConfig { backend: "memory".to_string(), config: serde_json::json!({}) };
    create_http_router_with_storage_config(
        db,
        registry,
        Arc::new(SubscriptionManager::new()),
        None,
        None,
        false,
        memory_config,
    )
}

async fn query_single_value(app: &Router, sql: &str) -> serde_json::Value {
    let body = serde_json::json!({ "sql": sql });
    let request = Request::builder()
        .method("POST")
        .uri("/api/query")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "query failed: {sql}");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    result["rows"][0][0].clone()
}

#[tokio::test]
async fn storage_size_reports_uploaded_blob_length_via_sql() {
    let app = app().await;
    let payload = "Hello, STORAGE_SIZE!";

    let upload = Request::builder()
        .method("POST")
        .uri("/api/storage/upload")
        .header("content-type", "text/plain")
        .body(Body::from(payload))
        .unwrap();
    let response = app.clone().oneshot(upload).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let uploaded: BlobUploadResponse = serde_json::from_slice(&bytes).unwrap();

    let size = query_single_value(&app, &format!("SELECT STORAGE_SIZE('{}')", uploaded.id)).await;
    assert_eq!(size, serde_json::json!(payload.len()));

    let missing =
        query_single_value(&app, "SELECT STORAGE_SIZE('00000000-0000-4000-8000-000000000000')")
            .await;
    assert!(missing.is_null(), "unknown blob id must yield NULL, got {missing}");
}
