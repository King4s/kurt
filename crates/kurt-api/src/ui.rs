// Standalone Kurt Command Deck UI — embedded directly in the binary so no
// external files, CDN scripts, or build steps are required.

use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};

pub(crate) const INDEX_HTML: &str = include_str!("../ui/index.html");
const HUD_CSS: &str = include_str!("../ui/hud.css");
const CHARTS_JS: &str = include_str!("../ui/charts.js");
const APP_JS: &str = include_str!("../ui/app.js");

fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

pub async fn ui_index() -> Response {
    asset("text/html; charset=utf-8", INDEX_HTML)
}

pub async fn ui_css() -> Response {
    asset("text/css; charset=utf-8", HUD_CSS)
}

pub async fn ui_charts_js() -> Response {
    asset("application/javascript; charset=utf-8", CHARTS_JS)
}

pub async fn ui_app_js() -> Response {
    asset("application/javascript; charset=utf-8", APP_JS)
}
