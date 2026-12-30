//! HTTP layer: RPC endpoint, HLS media, and the embedded web UI.
use crate::{app::AppState, rpc};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{extract::DefaultBodyLimit, Json, Router};
use tower_http::services::ServeDir;

/// Large enough for a 1 MB subtitle file sent inside a JSON request.
const RPC_BODY_LIMIT: usize = 2 * 1024 * 1024;

const INDEX: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const STYLE: &str = include_str!("../static/style.css");
const HLS_JS: &[u8] = include_bytes!("../static/hls.min.js");

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

async fn rpc_endpoint(State(s): State<AppState>, headers: HeaderMap, body: Bytes) -> Json<serde_json::Value> {
    Json(rpc::handle(&s, bearer(&headers), &body).await)
}

fn asset(content_type: &'static str, body: impl Into<axum::body::Body>) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body.into(),
    )
        .into_response()
}

pub fn router(state: AppState) -> Router {
    let media = ServeDir::new(state.cfg.videos_dir());
    Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", INDEX) }))
        .route(
            "/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }),
        )
        .route(
            "/style.css",
            get(|| async { asset("text/css; charset=utf-8", STYLE) }),
        )
        .route(
            "/hls.min.js",
            get(|| async { asset("text/javascript; charset=utf-8", HLS_JS) }),
        )
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route(
            "/rpc",
            post(rpc_endpoint).layer(DefaultBodyLimit::max(RPC_BODY_LIMIT)),
        )
        .nest_service("/media", media)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::tests::test_state;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn get_path(app: &Router, path: &str) -> (StatusCode, String) {
        let r = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = r.status();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn serves_ui_and_health() {
        let (s, _d) = test_state("0");
        let app = router(s);
        let (st, body) = get_path(&app, "/").await;
        assert_eq!(st, StatusCode::OK);
        assert!(body.contains("<title>"));
        assert_eq!(get_path(&app, "/app.js").await.0, StatusCode::OK);
        assert_eq!(get_path(&app, "/style.css").await.0, StatusCode::OK);
        assert_eq!(get_path(&app, "/healthz").await.0, StatusCode::OK);
        assert_eq!(get_path(&app, "/nothing").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn rpc_over_http_with_bearer() {
        let (s, _d) = test_state("0");
        let app = router(s);
        let post = |body: &str, token: Option<&str>| {
            let mut r = Request::post("/rpc").header("content-type", "application/json");
            if let Some(t) = token {
                r = r.header("authorization", format!("Bearer {t}"));
            }
            app.clone().oneshot(r.body(Body::from(body.to_string())).unwrap())
        };
        let login = post(
            r#"{"jsonrpc":"2.0","id":1,"method":"auth.login","params":{"password":"pw"}}"#,
            None,
        )
        .await
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_slice(&login.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let token = v["result"]["token"].as_str().unwrap().to_string();
        let check = r#"{"jsonrpc":"2.0","id":2,"method":"jobs.list"}"#;
        let anon: serde_json::Value = serde_json::from_slice(
            &post(check, None)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(anon["error"]["code"], rpc::UNAUTHORIZED);
        let authed: serde_json::Value = serde_json::from_slice(
            &post(check, Some(&token))
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(authed["result"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn oversized_rpc_body_rejected() {
        let (s, _d) = test_state("0");
        let app = router(s);
        let big = "x".repeat(3 * 1024 * 1024);
        let r = app
            .oneshot(Request::post("/rpc").body(Body::from(big)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn media_is_served_with_ranges() {
        let (s, _d) = test_state("0");
        let dir = s.store.video_dir("aaaaaaaaaaaaaaaa");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("master.m3u8"), "#EXTM3U\n").unwrap();
        let app = router(s);
        assert_eq!(
            get_path(&app, "/media/aaaaaaaaaaaaaaaa/master.m3u8").await,
            (StatusCode::OK, "#EXTM3U\n".into())
        );
        assert_eq!(
            get_path(&app, "/media/../Cargo.toml").await.0,
            StatusCode::NOT_FOUND
        );
        let r = app
            .oneshot(
                Request::get("/media/aaaaaaaaaaaaaaaa/master.m3u8")
                    .header("range", "bytes=0-3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    }
}
