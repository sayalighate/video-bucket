//! End-to-end: serve a generated video over HTTP, upload it through the RPC, and check the HLS output.
//! Skipped automatically when ffmpeg is not installed.
use axum::{routing::get, Router};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;
use video_bucket::{app, auth, config::Config, rpc};

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg").arg("-version").output().is_ok()
        && Command::new("ffprobe").arg("-version").output().is_ok()
}

fn make_video(path: &std::path::Path, vcodec: &str) {
    let ok = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=3",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=3"])
        .args(["-c:v", vcodec, "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
        .arg(path)
        .status()
        .unwrap()
        .success();
    assert!(ok, "could not generate test video");
}

async fn call(s: &app::AppState, token: Option<&str>, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    rpc::handle(s, token, body.to_string().as_bytes()).await
}

async fn run_upload(vcodec: &str, expect_renditions: &[&str]) {
    let work = tempfile::tempdir().unwrap();
    let sample = work.path().join("sample.mp4");
    make_video(&sample, vcodec);
    let bytes = std::fs::read(&sample).unwrap();

    let origin = Router::new().route(
        "/clip.mp4",
        get(move || {
            let b = bytes.clone();
            async move { ([("content-type", "video/mp4")], b) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });

    let hash = auth::hash_password("pw").unwrap();
    let data = work.path().join("data");
    let cfg = Config::from_lookup(|k| match k {
        "VB_ADMIN_HASH" => Some(hash.clone()),
        "VB_DATA_DIR" => Some(data.to_string_lossy().into_owned()),
        "VB_RESERVE_GB" => Some("0".into()),
        _ => None,
    })
    .unwrap();
    let state = app::build_state(cfg).unwrap();

    let token = call(&state, None, "auth.login", json!({"password":"pw"})).await["result"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = call(
        &state,
        Some(&token),
        "upload.from_url",
        json!({"url": format!("http://{addr}/clip.mp4"), "title": "Demo"}),
    )
    .await;
    let job_id = r["result"]["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("upload failed: {r}"))
        .to_string();

    let mut video_id = None;
    for _ in 0..240 {
        let j = call(&state, Some(&token), "jobs.get", json!({"id": job_id})).await["result"].clone();
        match j["state"].as_str().unwrap() {
            "done" => {
                video_id = j["video_id"].as_str().map(String::from);
                break;
            }
            "failed" => panic!("job failed: {}", j["message"]),
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    let id = video_id.expect("job did not finish in time");

    let list = call(&state, None, "videos.list", json!({})).await["result"].clone();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["title"], "Demo");
    let names: Vec<String> = serde_json::from_value(list[0]["renditions"].clone()).unwrap();
    assert_eq!(names, expect_renditions);
    assert!((list[0]["duration_secs"].as_f64().unwrap() - 3.0).abs() < 0.6);
    assert_eq!(list[0]["has_thumb"], true);

    let dir = state.store.video_dir(&id);
    let master = std::fs::read_to_string(dir.join("master.m3u8")).unwrap();
    assert!(master.contains("#EXT-X-STREAM-INF"));
    for n in expect_renditions {
        let pl = std::fs::read_to_string(dir.join(n).join("index.m3u8")).unwrap();
        assert!(pl.contains("#EXT-X-ENDLIST") && pl.contains("seg_00000.ts"));
    }
    assert!(dir.join("thumb.jpg").exists());
    // The temp download is gone once the job ends.
    assert!(std::fs::read_dir(state.cfg.tmp_dir()).unwrap().next().is_none());

    let del = call(&state, Some(&token), "videos.delete", json!({"id": id})).await;
    assert_eq!(del["result"]["deleted"], id);
    assert!(!dir.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn h264_source_is_remuxed_without_reencoding() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    run_upload("libx264", &["source"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn other_codecs_are_encoded_to_a_ladder() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    run_upload("mpeg4", &["240p"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn non_video_download_fails_cleanly() {
    let work = tempfile::tempdir().unwrap();
    let origin = Router::new().route(
        "/page",
        get(|| async { ([("content-type", "text/html")], "<html>sign in</html>") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });

    let hash = auth::hash_password("pw").unwrap();
    let data = work.path().join("data");
    let cfg = Config::from_lookup(|k| match k {
        "VB_ADMIN_HASH" => Some(hash.clone()),
        "VB_DATA_DIR" => Some(data.to_string_lossy().into_owned()),
        "VB_RESERVE_GB" => Some("0".into()),
        _ => None,
    })
    .unwrap();
    let state = app::build_state(cfg).unwrap();
    let token = call(&state, None, "auth.login", json!({"password":"pw"})).await["result"]["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = call(
        &state,
        Some(&token),
        "upload.from_url",
        json!({"url": format!("http://{addr}/page")}),
    )
    .await;
    let id = r["result"]["job_id"].as_str().unwrap().to_string();
    for _ in 0..100 {
        let j = call(&state, Some(&token), "jobs.get", json!({"id": id})).await["result"].clone();
        if j["state"] == "failed" {
            assert!(j["message"].as_str().unwrap().contains("web page"));
            assert!(state.store.list().is_empty());
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job did not fail");
}
