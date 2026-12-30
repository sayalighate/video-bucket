//! HTTP side of the server status page.
//!
//! Public: the page, headline numbers, history charts and which sites are up.
//! Admin only (password login): upstream ports, containers, processes and listening ports.
use crate::auth::{Auth, AuthError};
use crate::status::{self, Container, RawReadings, Route, RouteKind, Sampler, Site, StatusConfig};
use crate::storage;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{extract::DefaultBodyLimit, Json, Router};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const INDEX: &str = include_str!("../static/status.html");
const APP_JS: &str = include_str!("../static/status.js");
const STYLE: &str = include_str!("../static/status.css");
const DOCKER_CACHE: Duration = Duration::from_secs(15);

pub struct Inner {
    pub cfg: StatusConfig,
    pub auth: Auth,
    pub sampler: Mutex<Sampler>,
    docker: tokio::sync::Mutex<Option<(Instant, Vec<Container>)>>,
}

pub type Shared = Arc<Inner>;

pub fn build_state(cfg: StatusConfig) -> Shared {
    let auth = Auth::new(cfg.admin_hash.clone(), Duration::from_secs(cfg.session_ttl_secs));
    Arc::new(Inner {
        cfg,
        auth,
        sampler: Mutex::default(),
        docker: tokio::sync::Mutex::new(None),
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Take one reading now. Errors (unreadable /proc) are logged and skipped.
pub fn sample_once(state: &Shared) {
    match RawReadings::read() {
        Ok(raw) => {
            if let Err(e) = state.sampler.lock().unwrap().ingest(&raw, now_secs()) {
                tracing::warn!("sampling failed: {e:#}");
            }
        }
        Err(e) => tracing::warn!("cannot read /proc: {e}"),
    }
}

/// Background sampler: an early second reading so CPU shows quickly, then a steady interval.
pub fn spawn_sampler(state: Shared) {
    tokio::spawn(async move {
        sample_once(&state);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(state.cfg.sample_secs));
        loop {
            tick.tick().await;
            sample_once(&state);
        }
    });
}

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn is_admin(s: &Shared, h: &HeaderMap) -> bool {
    bearer(h).is_some_and(|t| s.auth.is_valid(t))
}

async fn containers(s: &Shared) -> Vec<Container> {
    let mut cache = s.docker.lock().await;
    if let Some((at, list)) = cache.as_ref() {
        if at.elapsed() < DOCKER_CACHE {
            return list.clone();
        }
    }
    let list = status::docker_containers().await;
    *cache = Some((Instant::now(), list.clone()));
    list
}

#[derive(Serialize)]
struct RouteView {
    path: String,
    kind: RouteKind,
    up: Option<bool>,
    /// Admin only.
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    /// Admin only: Docker container publishing the upstream port.
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<String>,
}

#[derive(Serialize)]
struct SiteView {
    address: String,
    routes: Vec<RouteView>,
}

async fn site_views(s: &Shared, admin: bool) -> Vec<SiteView> {
    let src = std::fs::read_to_string(&s.cfg.caddyfile).unwrap_or_default();
    let sites: Vec<Site> = status::parse_caddyfile(&src);

    let mut targets: Vec<String> = sites
        .iter()
        .flat_map(|x| x.routes.iter().filter_map(|r| r.target.clone()))
        .collect();
    targets.sort();
    targets.dedup();
    let probes = join_all(targets.iter().map(|t| status::tcp_up(t))).await;
    let up = |t: &str| targets.iter().position(|x| x == t).map(|i| probes[i]);

    let docker = if admin { containers(s).await } else { Vec::new() };
    let container_for = |t: &str| -> Option<String> {
        let port = status::target_port(t)?;
        docker
            .iter()
            .find(|c| status::published_ports(&c.ports).contains(&port))
            .map(|c| c.name.clone())
    };

    sites
        .into_iter()
        .map(|site| SiteView {
            address: site.address,
            routes: site
                .routes
                .into_iter()
                .map(|Route { path, kind, target }| RouteView {
                    path,
                    kind,
                    up: match (&kind, &target) {
                        (RouteKind::Files, _) => Some(true),
                        (_, Some(t)) => up(t),
                        _ => None,
                    },
                    container: if admin {
                        target.as_deref().and_then(&container_for)
                    } else {
                        None
                    },
                    target: if admin { target } else { None },
                })
                .collect(),
        })
        .collect()
}

fn read_trim(path: &str) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

async fn summary(State(s): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let admin = is_admin(&s, &headers);
    let latest = s.sampler.lock().unwrap().latest.clone();
    let disks: Vec<Value> = s
        .cfg
        .disks
        .iter()
        .filter_map(|p| {
            let d = storage::disk_info(p).ok()?;
            let used = d.total.saturating_sub(d.free);
            Some(json!({
                "mount": p.to_string_lossy(),
                "total": d.total,
                "used": used,
                "percent": status::percent(used, d.total),
            }))
        })
        .collect();
    let sites = site_views(&s, admin).await;
    Json(json!({
        "hostname": read_trim("/proc/sys/kernel/hostname"),
        "kernel": read_trim("/proc/sys/kernel/osrelease"),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "now": now_secs(),
        "sample_secs": s.cfg.sample_secs,
        "admin": admin,
        "latest": latest,
        "disks": disks,
        "sites": sites,
    }))
}

async fn history(State(s): State<Shared>) -> Json<Value> {
    let h: Vec<_> = s.sampler.lock().unwrap().history.iter().cloned().collect();
    Json(json!(h))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "sign in required" })),
    )
        .into_response()
}

async fn details(State(s): State<Shared>, headers: HeaderMap) -> Response {
    if !is_admin(&s, &headers) {
        return unauthorized();
    }
    let containers = containers(&s).await;
    let processes = tokio::task::spawn_blocking(|| status::top_processes(12))
        .await
        .unwrap_or_default();
    let ports = {
        let v4 = std::fs::read_to_string("/proc/net/tcp").unwrap_or_default();
        let v6 = std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
        let mut all = status::parse_listen_ports(&v4);
        for p in status::parse_listen_ports(&v6) {
            match all.iter_mut().find(|x| x.port == p.port) {
                Some(x) => x.local_only = x.local_only && p.local_only,
                None => all.push(p),
            }
        }
        all.sort_by_key(|p| p.port);
        all
    };
    Json(json!({ "containers": containers, "processes": processes, "ports": ports })).into_response()
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(State(s): State<Shared>, Json(body): Json<Login>) -> Response {
    let s2 = s.clone();
    let res = tokio::task::spawn_blocking(move || s2.auth.login(&body.password)).await;
    match res {
        Ok(Ok(token)) => Json(json!({ "token": token })).into_response(),
        Ok(Err(AuthError::Invalid)) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "wrong password" })),
        )
            .into_response(),
        Ok(Err(AuthError::Locked)) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too many attempts, try again in a minute" })),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn logout(State(s): State<Shared>, headers: HeaderMap) -> Json<Value> {
    if let Some(t) = bearer(&headers) {
        s.auth.logout(t);
    }
    Json(json!({ "ok": true }))
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

async fn harden(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, "x-content-type-options", "nosniff");
    set(h, "x-frame-options", "DENY");
    set(h, "referrer-policy", "no-referrer");
    set(
        h,
        "content-security-policy",
        "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
    );
    if !h.contains_key(header::CACHE_CONTROL) {
        set(h, "cache-control", "no-store");
    }
    res
}

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", INDEX) }))
        .route(
            "/status.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS) }),
        )
        .route(
            "/status.css",
            get(|| async { asset("text/css; charset=utf-8", STYLE) }),
        )
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/status/summary.json", get(summary))
        .route("/status/history.json", get(history))
        .route("/status/details.json", get(details))
        .route(
            "/status/login",
            post(login).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/status/logout", post(logout))
        .layer(middleware::from_fn(harden))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::hash_password;
    use crate::status::fixtures::{raw_a, raw_b, CADDYFILE};
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_state() -> (Shared, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let caddy = dir.path().join("Caddyfile");
        std::fs::write(&caddy, CADDYFILE).unwrap();
        let hash = hash_password("pw").unwrap();
        let cfg = StatusConfig::from_lookup(|k| match k {
            "SS_ADMIN_HASH" => Some(hash.clone()),
            "SS_CADDYFILE" => Some(caddy.to_string_lossy().into_owned()),
            "SS_DISKS" => Some(dir.path().to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        let s = build_state(cfg);
        {
            let mut sm = s.sampler.lock().unwrap();
            sm.ingest(&raw_a(), 1000).unwrap();
            sm.ingest(&raw_b(), 1010).unwrap();
        }
        (s, dir)
    }

    async fn send(app: &Router, req: axum::http::Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let r = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, v)
    }

    fn get_req(path: &str, token: Option<&str>) -> axum::http::Request<Body> {
        let mut r = axum::http::Request::get(path);
        if let Some(t) = token {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        r.body(Body::empty()).unwrap()
    }

    async fn token(app: &Router) -> String {
        let req = axum::http::Request::post("/status/login")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"password":"pw"}"#))
            .unwrap();
        send(app, req).await.2["token"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn pages_and_security_headers() {
        let (s, _d) = test_state();
        let app = router(s);
        let r = app.clone().oneshot(get_req("/", None)).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["x-frame-options"], "DENY");
        assert!(r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'self'"));
        for p in ["/status.js", "/status.css", "/healthz"] {
            assert_eq!(
                app.clone().oneshot(get_req(p, None)).await.unwrap().status(),
                StatusCode::OK,
                "{p}"
            );
        }
        assert_eq!(
            app.clone()
                .oneshot(get_req("/nope", None))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn public_summary_hides_internals() {
        let (s, _d) = test_state();
        let app = router(s);
        let (st, h, v) = send(&app, get_req("/status/summary.json", None)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(v["admin"], false);
        assert_eq!(v["latest"]["mem_total"], 974848u64 * 1024);
        assert_eq!(v["disks"].as_array().unwrap().len(), 1);
        let sites = v["sites"].as_array().unwrap();
        assert_eq!(sites[1]["address"], "v1nay.duckdns.org");
        let route = &sites[1]["routes"][0];
        assert_eq!(route["path"], "/call/");
        assert!(
            route.get("target").is_none() && route.get("container").is_none(),
            "no upstream ports in public view"
        );
        assert!(!v.to_string().contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn admin_summary_shows_targets() {
        let (s, _d) = test_state();
        let app = router(s);
        let t = token(&app).await;
        let (_, _, v) = send(&app, get_req("/status/summary.json", Some(&t))).await;
        assert_eq!(v["admin"], true);
        assert_eq!(v["sites"][1]["routes"][0]["target"], "127.0.0.1:8096");
    }

    #[tokio::test]
    async fn details_need_login() {
        let (s, _d) = test_state();
        let app = router(s);
        assert_eq!(
            send(&app, get_req("/status/details.json", None)).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&app, get_req("/status/details.json", Some("bogus"))).await.0,
            StatusCode::UNAUTHORIZED
        );
        let t = token(&app).await;
        let (st, _, v) = send(&app, get_req("/status/details.json", Some(&t))).await;
        assert_eq!(st, StatusCode::OK);
        assert!(v["containers"].is_array() && v["processes"].is_array() && v["ports"].is_array());
        let out = axum::http::Request::post("/status/logout")
            .header("authorization", format!("Bearer {t}"))
            .body(Body::empty())
            .unwrap();
        send(&app, out).await;
        assert_eq!(
            send(&app, get_req("/status/details.json", Some(&t))).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn login_failures_and_lockout() {
        let (s, _d) = test_state();
        let app = router(s);
        let bad = || {
            axum::http::Request::post("/status/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"password":"nope"}"#))
                .unwrap()
        };
        for _ in 0..5 {
            assert_eq!(send(&app, bad()).await.0, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(send(&app, bad()).await.0, StatusCode::TOO_MANY_REQUESTS);
        let junk = axum::http::Request::post("/status/login")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap();
        assert!(send(&app, junk).await.0.is_client_error());
    }

    #[tokio::test]
    async fn history_lists_samples() {
        let (s, _d) = test_state();
        let app = router(s);
        let (st, _, v) = send(&app, get_req("/status/history.json", None)).await;
        assert_eq!(st, StatusCode::OK);
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[1]["rx_bps"], 1000.0);
    }
}
