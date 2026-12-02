//! Раздача вшитого веб-клиента LAN-хабом (D47-3).
//!
//! Файлы `web/dist` попадают в бинарник через `build.rs` (`WEB_FILES`); сама
//! раздача (заголовки, кэш, поиск) живёт в `rcdesk_server::https::web` (AD-2a).

use axum::http::{Method, Uri};
use axum::response::Response;

pub use rcdesk_server::https::web::{content_type, lookup, respond, Asset, CSP};

include!(concat!(env!("OUT_DIR"), "/web_files.rs"));

/// Файлы, вшитые в этот бинарник (пусто, если `web/dist` не был собран).
pub fn embedded_files() -> &'static [(&'static str, &'static [u8])] {
    WEB_FILES
}

/// Фоллбэк роутера хаба: всё, что не `/ws` и не `/healthz`.
pub async fn handler(method: Method, uri: Uri) -> Response {
    respond(WEB_FILES, &method, uri.path())
}
