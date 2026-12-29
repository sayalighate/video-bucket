//! JSON-RPC 2.0 API. Browsing is public; everything that changes data needs an admin token.
use crate::app::{spawn_upload, AppState, Source};
use crate::auth::AuthError;
use crate::{sources, storage};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL: i64 = -32603;
pub const UNAUTHORIZED: i64 = -32001;
pub const NO_SPACE: i64 = -32002;
pub const TOO_MANY_ATTEMPTS: i64 = -32003;
pub const NOT_FOUND: i64 = -32004;

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

fn err(code: i64, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
    }
}

type RpcResult = Result<Value, RpcError>;

const PUBLIC: [&str; 4] = ["auth.login", "auth.check", "videos.list", "videos.get"];
const PROTECTED: [&str; 8] = [
    "auth.logout",
    "storage.status",
    "upload.from_url",
    "upload.from_gdrive",
    "upload.from_torrent",
    "jobs.list",
    "jobs.get",
    "videos.delete",
];

fn params<T: DeserializeOwned>(v: &Value) -> Result<T, RpcError> {
    serde_json::from_value(v.clone()).map_err(|e| err(INVALID_PARAMS, format!("invalid params: {e}")))
}

fn envelope(id: Value, outcome: RpcResult) -> Value {
    match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message}}),
    }
}

/// Handle one raw request body. `token` is the bearer token from the HTTP header, if any.
pub async fn handle(state: &AppState, token: Option<&str>, body: &[u8]) -> Value {
    let req: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return envelope(Value::Null, Err(err(PARSE_ERROR, "parse error"))),
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = match req.get("method").and_then(Value::as_str) {
        Some(m) if req.get("jsonrpc") == Some(&json!("2.0")) => m.to_string(),
        _ => return envelope(id, Err(err(INVALID_REQUEST, "invalid request"))),
    };
    let p = req.get("params").cloned().unwrap_or(Value::Null);
    envelope(id, dispatch(state, token, &method, p).await)
}

async fn dispatch(state: &AppState, token: Option<&str>, method: &str, p: Value) -> RpcResult {
    let is_public = PUBLIC.contains(&method);
    if !is_public && !PROTECTED.contains(&method) {
        return Err(err(METHOD_NOT_FOUND, format!("unknown method {method}")));
    }
    let authed = token.is_some_and(|t| state.auth.is_valid(t));
    if !is_public && !authed {
        return Err(err(UNAUTHORIZED, "unauthorized"));
    }
    match method {
        "auth.login" => login(state, p).await,
        "auth.check" => Ok(json!({ "admin": authed })),
        "auth.logout" => {
            if let Some(t) = token {
                state.auth.logout(t);
            }
            Ok(json!({ "ok": true }))
        }
        "videos.list" => Ok(json!(state.store.list())),
        "videos.get" => {
            let a: IdParam = params(&p)?;
            state
                .store
                .get(&a.id)
                .map(|v| json!(v))
                .ok_or_else(|| err(NOT_FOUND, "video not found"))
        }
        "videos.delete" => {
            let a: IdParam = params(&p)?;
            match state.store.delete(&a.id) {
                Ok(true) => Ok(json!({ "deleted": a.id })),
                Ok(false) => Err(err(NOT_FOUND, "video not found")),
                Err(e) => Err(err(INTERNAL, format!("delete failed: {e}"))),
            }
        }
        "storage.status" => storage_status(state),
        "upload.from_url" => {
            let a: UploadParams = params(&p)?;
            let url = sources::parse_http_url(&a.url).map_err(|e| err(INVALID_PARAMS, e.to_string()))?;
            start(state, Source::Url(url), a.title)
        }
        "upload.from_gdrive" => {
            let a: UploadParams = params(&p)?;
            let id = sources::gdrive_file_id(&a.url)
                .ok_or_else(|| err(INVALID_PARAMS, "not a Google Drive file link"))?;
            let url = sources::parse_http_url(&sources::gdrive_direct_url(&id))
                .map_err(|e| err(INTERNAL, e.to_string()))?;
            start(state, Source::Url(url), a.title)
        }
        "upload.from_torrent" => {
            let a: UploadParams = params(&p)?;
            let link = a.url.trim();
            let ok = sources::is_magnet(link) || sources::parse_http_url(link).is_ok();
            if !ok {
                return Err(err(INVALID_PARAMS, "expected a magnet link or a .torrent URL"));
            }
            start(state, Source::Torrent(link.to_string()), a.title)
        }
        "jobs.list" => Ok(json!(state.jobs.list())),
        "jobs.get" => {
            let a: IdParam = params(&p)?;
            state
                .jobs
                .get(&a.id)
                .map(|j| json!(j))
                .ok_or_else(|| err(NOT_FOUND, "job not found"))
        }
        _ => Err(err(METHOD_NOT_FOUND, "unknown method")),
    }
}

#[derive(Deserialize)]
struct IdParam {
    id: String,
}

#[derive(Deserialize)]
struct UploadParams {
    url: String,
    title: Option<String>,
}

async fn login(state: &AppState, p: Value) -> RpcResult {
    #[derive(Deserialize)]
    struct A {
        password: String,
    }
    let a: A = params(&p)?;
    let s = state.clone();
    let res = tokio::task::spawn_blocking(move || s.auth.login(&a.password))
        .await
        .map_err(|e| err(INTERNAL, e.to_string()))?;
    match res {
        Ok(token) => Ok(json!({ "token": token })),
        Err(AuthError::Invalid) => Err(err(UNAUTHORIZED, "wrong password")),
        Err(AuthError::Locked) => Err(err(TOO_MANY_ATTEMPTS, "too many attempts, try again in a minute")),
    }
}

fn storage_status(state: &AppState) -> RpcResult {
    let cfg = &state.cfg;
    let d = storage::disk_info(&cfg.data_dir).map_err(|e| err(INTERNAL, format!("cannot read disk: {e}")))?;
    let level = storage::assess(&d, cfg.warn_percent, cfg.reserve_bytes);
    let pct = if d.total == 0 {
        0.0
    } else {
        d.free as f64 / d.total as f64 * 100.0
    };
    let message = match level {
        storage::Level::Ok => None,
        storage::Level::Low => Some(format!(
            "Low disk space: {} free ({pct:.0}%). Delete videos before uploading more.",
            storage::fmt_bytes(d.free)
        )),
        storage::Level::Critical => Some(format!(
            "Disk almost full: {} free. Uploads are disabled until you delete videos.",
            storage::fmt_bytes(d.free)
        )),
    };
    Ok(json!({
        "total": d.total,
        "free": d.free,
        "used_by_videos": state.store.list().iter().map(|v| v.size_bytes).sum::<u64>(),
        "free_percent": pct,
        "reserve_bytes": cfg.reserve_bytes,
        "level": level,
        "message": message,
    }))
}

fn start(state: &AppState, src: Source, title: Option<String>) -> RpcResult {
    let cfg = &state.cfg;
    let d = storage::disk_info(&cfg.data_dir).map_err(|e| err(INTERNAL, format!("cannot read disk: {e}")))?;
    let level = storage::assess(&d, cfg.warn_percent, cfg.reserve_bytes);
    if level == storage::Level::Critical {
        return Err(err(
            NO_SPACE,
            format!(
                "not enough disk space: {} free, {} must stay free",
                storage::fmt_bytes(d.free),
                storage::fmt_bytes(cfg.reserve_bytes)
            ),
        ));
    }
    let label = match &src {
        Source::Url(u) => u.to_string(),
        Source::Torrent(s) => s.clone(),
    };
    let job_id = state.jobs.create(src.kind(), &label);
    spawn_upload(state.clone(), job_id.clone(), src, title);
    let warning = (level == storage::Level::Low)
        .then(|| format!("Low disk space: only {} free.", storage::fmt_bytes(d.free)));
    Ok(json!({ "job_id": job_id, "warning": warning }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::build_state;
    use crate::auth::hash_password;
    use crate::config::Config;

    pub fn test_state(reserve_gb: &str) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let hash = hash_password("pw").unwrap();
        let cfg = Config::from_lookup(|k| match k {
            "VB_ADMIN_HASH" => Some(hash.clone()),
            "VB_DATA_DIR" => Some(dir.path().to_string_lossy().into_owned()),
            "VB_RESERVE_GB" => Some(reserve_gb.into()),
            _ => None,
        })
        .unwrap();
        (build_state(cfg).unwrap(), dir)
    }

    async fn call(s: &AppState, token: Option<&str>, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        handle(s, token, body.to_string().as_bytes()).await
    }

    async fn admin(s: &AppState) -> String {
        let r = call(s, None, "auth.login", json!({"password":"pw"})).await;
        r["result"]["token"].as_str().unwrap().to_string()
    }

    fn code(v: &Value) -> i64 {
        v["error"]["code"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn protocol_errors() {
        let (s, _d) = test_state("0");
        assert_eq!(handle(&s, None, b"{oops").await["error"]["code"], PARSE_ERROR);
        assert_eq!(handle(&s, None, b"[1]").await["error"]["code"], INVALID_REQUEST);
        assert_eq!(
            handle(&s, None, br#"{"jsonrpc":"1.0","method":"x"}"#).await["error"]["code"],
            INVALID_REQUEST
        );
        assert_eq!(code(&call(&s, None, "nope", json!({})).await), METHOD_NOT_FOUND);
        let ok = call(&s, None, "videos.list", Value::Null).await;
        assert_eq!(ok["jsonrpc"], "2.0");
        assert_eq!(ok["id"], 1);
    }

    #[tokio::test]
    async fn public_methods_need_no_token() {
        let (s, _d) = test_state("0");
        assert_eq!(
            call(&s, None, "videos.list", json!({})).await["result"],
            json!([])
        );
        assert_eq!(
            call(&s, None, "auth.check", json!({})).await["result"]["admin"],
            false
        );
        assert_eq!(
            code(&call(&s, None, "videos.get", json!({"id":"aaaaaaaaaaaaaaaa"})).await),
            NOT_FOUND
        );
    }

    #[tokio::test]
    async fn protected_methods_require_token() {
        let (s, _d) = test_state("0");
        for m in PROTECTED {
            assert_eq!(code(&call(&s, None, m, json!({})).await), UNAUTHORIZED, "{m}");
            assert_eq!(
                code(&call(&s, Some("bogus"), m, json!({})).await),
                UNAUTHORIZED,
                "{m}"
            );
        }
    }

    #[tokio::test]
    async fn login_flow() {
        let (s, _d) = test_state("0");
        let bad = call(&s, None, "auth.login", json!({"password":"nope"})).await;
        assert_eq!(code(&bad), UNAUTHORIZED);
        assert_eq!(
            code(&call(&s, None, "auth.login", json!({})).await),
            INVALID_PARAMS
        );
        let t = admin(&s).await;
        assert_eq!(
            call(&s, Some(&t), "auth.check", json!({})).await["result"]["admin"],
            true
        );
        call(&s, Some(&t), "auth.logout", json!({})).await;
        assert_eq!(
            call(&s, Some(&t), "auth.check", json!({})).await["result"]["admin"],
            false
        );
    }

    #[tokio::test]
    async fn login_lockout() {
        let (s, _d) = test_state("0");
        for _ in 0..5 {
            call(&s, None, "auth.login", json!({"password":"x"})).await;
        }
        assert_eq!(
            code(&call(&s, None, "auth.login", json!({"password":"pw"})).await),
            TOO_MANY_ATTEMPTS
        );
    }

    #[tokio::test]
    async fn delete_video() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        let v = crate::store::Video {
            id: "aaaaaaaaaaaaaaaa".into(),
            title: "t".into(),
            duration_secs: 1.0,
            size_bytes: 10,
            created_at: 1,
            renditions: vec![],
            has_thumb: false,
        };
        s.store.save(&v).unwrap();
        assert_eq!(
            call(&s, None, "videos.list", json!({})).await["result"][0]["title"],
            "t"
        );
        assert_eq!(
            code(&call(&s, None, "videos.delete", json!({"id":"aaaaaaaaaaaaaaaa"})).await),
            UNAUTHORIZED
        );
        let r = call(&s, Some(&t), "videos.delete", json!({"id":"aaaaaaaaaaaaaaaa"})).await;
        assert_eq!(r["result"]["deleted"], "aaaaaaaaaaaaaaaa");
        assert_eq!(
            code(&call(&s, Some(&t), "videos.delete", json!({"id":"aaaaaaaaaaaaaaaa"})).await),
            NOT_FOUND
        );
        assert_eq!(
            code(&call(&s, Some(&t), "videos.delete", json!({"id":"../.."})).await),
            NOT_FOUND
        );
    }

    #[tokio::test]
    async fn upload_validation() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        let bad = [
            ("upload.from_url", json!({"url":"ftp://x/y"})),
            ("upload.from_url", json!({"url":"file:///etc/passwd"})),
            ("upload.from_url", json!({})),
            (
                "upload.from_gdrive",
                json!({"url":"https://example.com/file/d/abc/view"}),
            ),
            ("upload.from_torrent", json!({"url":"hello"})),
            ("upload.from_torrent", json!({"url":"magnet:?dn=nohash"})),
        ];
        for (m, p) in bad {
            assert_eq!(
                code(&call(&s, Some(&t), m, p.clone()).await),
                INVALID_PARAMS,
                "{m} {p}"
            );
        }
        assert!(s.jobs.list().is_empty());
    }

    #[tokio::test]
    async fn upload_refused_when_disk_is_full() {
        // Reserve far larger than any real disk.
        let (s, _d) = test_state("100000000");
        let t = admin(&s).await;
        let r = call(
            &s,
            Some(&t),
            "upload.from_url",
            json!({"url":"http://127.0.0.1:1/x.mp4"}),
        )
        .await;
        assert_eq!(code(&r), NO_SPACE);
        assert!(s.jobs.list().is_empty());
    }

    #[tokio::test]
    async fn storage_status_reports_level() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        let r = call(&s, Some(&t), "storage.status", json!({})).await;
        assert!(r["result"]["total"].as_u64().unwrap() > 0);
        assert!(["ok", "low"].contains(&r["result"]["level"].as_str().unwrap()));
        let (s2, _d2) = test_state("100000000");
        let t2 = admin(&s2).await;
        let r2 = call(&s2, Some(&t2), "storage.status", json!({})).await;
        assert_eq!(r2["result"]["level"], "critical");
        assert!(r2["result"]["message"].as_str().unwrap().contains("almost full"));
    }

    #[tokio::test]
    async fn failed_download_becomes_failed_job() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        let r = call(
            &s,
            Some(&t),
            "upload.from_url",
            json!({"url":"http://127.0.0.1:1/x.mp4"}),
        )
        .await;
        let id = r["result"]["job_id"].as_str().unwrap().to_string();
        for _ in 0..100 {
            if s.jobs.get(&id).unwrap().state == crate::jobs::JobState::Failed {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("job never failed");
    }
}
