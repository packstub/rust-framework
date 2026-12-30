//! HTTP, routing, Inertia, views, auth, sessions, storage, and broadcasting integration tests.

mod support;

mod authentication;
mod authorization;
mod broadcast;
mod broadcast_channels;
mod cookies;
mod files;
mod head;
mod head_inertia;
mod headers;
mod http;
mod http_client;
mod http_client_retries;
mod http_client_uploads;
mod inertia;
mod localization;
mod middleware_functions;
#[cfg(feature = "database-sqlite")]
mod personal_access_tokens;
mod rate_limiting;
mod requests;
mod resources;
mod root_views;
mod routing;
mod server;
#[cfg(feature = "database-sqlite")]
mod session_database;
#[cfg(feature = "redis")]
mod session_redis;
mod session_stores;
mod signed;
mod social;
mod sse;
mod storage;
mod storage_http;
mod storage_laravel_cloud;
#[cfg(feature = "s3")]
mod storage_s3;
mod streamed;
mod streaming;
mod uploads;
mod view_engines;
mod views;
mod web;
