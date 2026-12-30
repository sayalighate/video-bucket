//! JSON-RPC 2.0 API. Browsing is public; everything that changes data needs an admin token.
use crate::app::{spawn_upload, AppState, Source};
use crate::auth::AuthError;
use crate::store::Subtitle;
use crate::{sources, storage, subtitles};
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
const PROTECTED: [&str; 12] = [
    "auth.logout",
    "auth.change_password",
    "storage.status",
    "upload.from_url",
    "upload.from_gdrive",
    "upload.from_torrent",
    "jobs.list",
    "jobs.get",
    "videos.delete",
    "videos.add_subtitle",
    "videos.remove_subtitle",
    "jobs.clear_finished",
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
        "auth.change_password" => change_password(state, token, p).await,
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
        "videos.add_subtitle" => add_subtitle(state, p).await,
        "videos.remove_subtitle" => remove_subtitle(state, p),
        "jobs.clear_finished" => Ok(json!({ "cleared": state.jobs.clear_finished() })),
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

#[derive(Deserialize)]
struct AddSubtitle {
    id: String,
    label: Option<String>,
    lang: Option<String>,
    url: Option<String>,
    content: Option<String>,
}

#[derive(Deserialize)]
struct RemoveSubtitle {
    id: String,
    sub_id: String,
}

async fn add_subtitle(state: &AppState, p: Value) -> RpcResult {
    let a: AddSubtitle = params(&p)?;
    let video = state
        .store
        .get(&a.id)
        .ok_or_else(|| err(NOT_FOUND, "video not found"))?;
    if video.subtitles.len() >= subtitles::MAX_PER_VIDEO {
        return Err(err(INVALID_PARAMS, "too many subtitle tracks on this video"));
    }
    let text = match (
        a.url.as_deref().map(str::trim).filter(|u| !u.is_empty()),
        a.content,
    ) {
        (Some(_), Some(_)) | (None, None) => {
            return Err(err(INVALID_PARAMS, "give either a url or the file content"));
        }
        (None, Some(c)) => {
            if c.len() > subtitles::MAX_BYTES {
                return Err(err(INVALID_PARAMS, "subtitle file is too large (limit 1 MB)"));
            }
            c
        }
        (Some(u), None) => {
            let url = sources::parse_http_url(u).map_err(|e| err(INVALID_PARAMS, e.to_string()))?;
            subtitles::fetch_text(&state.http, &url)
                .await
                .map_err(|e| err(INVALID_PARAMS, format!("{e:#}")))?
        }
    };
    let vtt = subtitles::to_vtt(&text).map_err(|e| err(INVALID_PARAMS, e.to_string()))?;
    let sub_id = subtitles::new_sub_id();
    let lang = a.lang.as_deref().map(subtitles::clean_label).unwrap_or_default();
    let label = subtitles::track_label(a.label.as_deref(), Some(&lang), video.subtitles.len());
    let dir = state.store.video_dir(&a.id).join("subs");
    std::fs::create_dir_all(&dir).map_err(|e| err(INTERNAL, e.to_string()))?;
    std::fs::write(dir.join(format!("{sub_id}.vtt")), vtt).map_err(|e| err(INTERNAL, e.to_string()))?;
    let sub = Subtitle {
        id: sub_id.clone(),
        label,
        lang,
    };
    let added = sub.clone();
    match state.store.update(&a.id, move |v| v.subtitles.push(added)) {
        Ok(Some(())) => Ok(json!(sub)),
        Ok(None) => {
            let _ = std::fs::remove_file(dir.join(format!("{sub_id}.vtt")));
            Err(err(NOT_FOUND, "video not found"))
        }
        Err(e) => Err(err(INTERNAL, e.to_string())),
    }
}

fn remove_subtitle(state: &AppState, p: Value) -> RpcResult {
    let a: RemoveSubtitle = params(&p)?;
    if !subtitles::is_valid_sub_id(&a.sub_id) {
        return Err(err(NOT_FOUND, "subtitle not found"));
    }
    let sub_id = a.sub_id.clone();
    let removed = state
        .store
        .update(&a.id, move |v| {
            let before = v.subtitles.len();
            v.subtitles.retain(|s| s.id != sub_id);
            before != v.subtitles.len()
        })
        .map_err(|e| err(INTERNAL, e.to_string()))?;
    if removed != Some(true) {
        return Err(err(NOT_FOUND, "subtitle not found"));
    }
    let _ = std::fs::remove_file(
        state
            .store
            .video_dir(&a.id)
            .join("subs")
            .join(format!("{}.vtt", a.sub_id)),
    );
    Ok(json!({ "removed": a.sub_id }))
}

const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 256;

async fn change_password(state: &AppState, token: Option<&str>, p: Value) -> RpcResult {
    #[derive(Deserialize)]
    struct A {
        current: String,
        new: String,
    }
    let a: A = params(&p)?;
    let len = a.new.chars().count();
    if !(MIN_PASSWORD..=MAX_PASSWORD).contains(&len) {
        return Err(err(
            INVALID_PARAMS,
            format!("new password must be {MIN_PASSWORD} to {MAX_PASSWORD} characters"),
        ));
    }
    if a.new == a.current {
        return Err(err(
            INVALID_PARAMS,
            "new password must differ from the current one",
        ));
    }
    let s = state.clone();
    let new_hash = tokio::task::spawn_blocking(move || s.auth.prepare_change(&a.current, &a.new))
        .await
        .map_err(|e| err(INTERNAL, e.to_string()))?
        .map_err(|e| match e {
            AuthError::Invalid => err(UNAUTHORIZED, "current password is wrong"),
            AuthError::Locked => err(TOO_MANY_ATTEMPTS, "too many attempts, try again in a minute"),
        })?;
    // Save first, so a crash between the two steps never leaves memory and disk disagreeing.
    write_private(&state.cfg.admin_hash_file(), &new_hash)
        .map_err(|e| err(INTERNAL, format!("could not save the new password: {e}")))?;
    state.auth.apply_hash(new_hash, token);
    Ok(json!({ "changed": true }))
}

fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("hash.tmp");
    std::fs::write(&tmp, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(tmp, path)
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
    async fn change_password_flow() {
        let (s, d) = test_state("0");
        let t = admin(&s).await;
        let other = admin(&s).await;
        let change = |cur: &str, new: &str| {
            call(
                &s,
                Some(&t),
                "auth.change_password",
                json!({"current":cur,"new":new}),
            )
        };
        assert_eq!(code(&change("pw", "short").await), INVALID_PARAMS);
        assert_eq!(code(&change("pw", "pw").await), INVALID_PARAMS);
        assert_eq!(code(&change("wrong", "brand-new-pass").await), UNAUTHORIZED);
        assert_eq!(
            code(
                &call(
                    &s,
                    None,
                    "auth.change_password",
                    json!({"current":"pw","new":"brand-new-pass"})
                )
                .await
            ),
            UNAUTHORIZED
        );
        assert!(!d.path().join("admin.hash").exists());
        let ok = change("pw", "brand-new-pass").await;
        assert_eq!(ok["result"]["changed"], true);
        assert!(std::fs::read_to_string(d.path().join("admin.hash"))
            .unwrap()
            .starts_with("$argon2"));
        assert_eq!(
            call(&s, Some(&t), "auth.check", json!({})).await["result"]["admin"],
            true
        );
        assert_eq!(
            call(&s, Some(&other), "auth.check", json!({})).await["result"]["admin"],
            false
        );
        assert_eq!(
            code(&call(&s, None, "auth.login", json!({"password":"pw"})).await),
            UNAUTHORIZED
        );
        assert!(
            call(&s, None, "auth.login", json!({"password":"brand-new-pass"})).await["result"]["token"]
                .is_string()
        );
    }

    #[tokio::test]
    async fn saved_password_survives_restart() {
        let (s, d) = test_state("0");
        let t = admin(&s).await;
        call(
            &s,
            Some(&t),
            "auth.change_password",
            json!({"current":"pw","new":"brand-new-pass"}),
        )
        .await;
        let cfg = Config::from_lookup(|k| match k {
            "VB_ADMIN_HASH" => Some(hash_password("pw").unwrap()),
            "VB_DATA_DIR" => Some(d.path().to_string_lossy().into_owned()),
            "VB_RESERVE_GB" => Some("0".into()),
            _ => None,
        })
        .unwrap();
        let restarted = build_state(cfg).unwrap();
        assert_eq!(
            code(&call(&restarted, None, "auth.login", json!({"password":"pw"})).await),
            UNAUTHORIZED
        );
        assert!(call(
            &restarted,
            None,
            "auth.login",
            json!({"password":"brand-new-pass"})
        )
        .await["result"]["token"]
            .is_string());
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
            audio_tracks: vec![],
            subtitles: vec![],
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

    fn put_video(s: &AppState) {
        let v = crate::store::Video {
            id: "aaaaaaaaaaaaaaaa".into(),
            title: "t".into(),
            duration_secs: 1.0,
            size_bytes: 10,
            created_at: 1,
            renditions: vec![],
            has_thumb: false,
            audio_tracks: vec![],
            subtitles: vec![],
        };
        s.store.save(&v).unwrap();
    }

    #[tokio::test]
    async fn add_and_remove_subtitle() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        put_video(&s);
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        let r = call(
            &s,
            Some(&t),
            "videos.add_subtitle",
            json!({"id":"aaaaaaaaaaaaaaaa","label":"English","lang":"en","content":srt}),
        )
        .await;
        let sub_id = r["result"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("add failed: {r}"))
            .to_string();
        assert_eq!(r["result"]["label"], "English");
        let file = s
            .store
            .video_dir("aaaaaaaaaaaaaaaa")
            .join("subs")
            .join(format!("{sub_id}.vtt"));
        assert!(std::fs::read_to_string(&file).unwrap().starts_with("WEBVTT"));
        let got = call(&s, None, "videos.get", json!({"id":"aaaaaaaaaaaaaaaa"})).await;
        assert_eq!(got["result"]["subtitles"][0]["id"], sub_id.as_str());
        let gone = call(
            &s,
            Some(&t),
            "videos.remove_subtitle",
            json!({"id":"aaaaaaaaaaaaaaaa","sub_id":sub_id}),
        )
        .await;
        assert_eq!(gone["result"]["removed"], sub_id.as_str());
        assert!(!file.exists());
        assert_eq!(
            code(
                &call(
                    &s,
                    Some(&t),
                    "videos.remove_subtitle",
                    json!({"id":"aaaaaaaaaaaaaaaa","sub_id":sub_id})
                )
                .await
            ),
            NOT_FOUND
        );
        assert_eq!(
            code(
                &call(
                    &s,
                    Some(&t),
                    "videos.remove_subtitle",
                    json!({"id":"aaaaaaaaaaaaaaaa","sub_id":"../x"})
                )
                .await
            ),
            NOT_FOUND
        );
    }

    #[tokio::test]
    async fn subtitle_validation() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        put_video(&s);
        let add = |p: Value| call(&s, Some(&t), "videos.add_subtitle", p);
        assert_eq!(
            code(&add(json!({"id":"bbbbbbbbbbbbbbbb","content":"x"})).await),
            NOT_FOUND
        );
        assert_eq!(code(&add(json!({"id":"aaaaaaaaaaaaaaaa"})).await), INVALID_PARAMS);
        assert_eq!(
            code(&add(json!({"id":"aaaaaaaaaaaaaaaa","content":"x","url":"http://a/b.srt"})).await),
            INVALID_PARAMS
        );
        assert_eq!(
            code(&add(json!({"id":"aaaaaaaaaaaaaaaa","content":"not subtitles"})).await),
            INVALID_PARAMS
        );
        assert_eq!(
            code(&add(json!({"id":"aaaaaaaaaaaaaaaa","url":"ftp://a/b.srt"})).await),
            INVALID_PARAMS
        );
        let huge = "x".repeat(subtitles::MAX_BYTES + 1);
        assert_eq!(
            code(&add(json!({"id":"aaaaaaaaaaaaaaaa","content":huge})).await),
            INVALID_PARAMS
        );
    }

    #[tokio::test]
    async fn clear_finished_jobs() {
        let (s, _d) = test_state("0");
        let t = admin(&s).await;
        let id = s.jobs.create("url", "x");
        s.jobs.fail(&id, "boom".into());
        let r = call(&s, Some(&t), "jobs.clear_finished", json!({})).await;
        assert_eq!(r["result"]["cleared"], 1);
        assert!(s.jobs.list().is_empty());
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
