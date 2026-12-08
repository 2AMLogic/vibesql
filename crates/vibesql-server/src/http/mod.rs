//! HTTP REST and GraphQL API endpoints for VibeSQL

pub mod crud;
pub mod graphql;
pub mod rest;
pub mod storage;
#[cfg(all(test, feature = "opendal", feature = "storage-memory"))]
mod storage_size_sql_tests;
pub mod types;

pub use rest::{create_http_router, DEFAULT_DATABASE_NAME};
pub use storage::create_storage_router;
