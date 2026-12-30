//! Unit tests of items in the framework's internal crates that need an application, which only
//! this crate can build. Each file tests the module it's named after.

mod auth_pages;
mod broadcast_reverb;
mod cache_lock;
#[cfg(unix)]
mod console_signals;
mod event;
mod http_sse;
mod lang_messages;
mod mail_attachment;
mod mail_pending;
mod slack_channel;
mod sms_pending;
mod workflow_store;
