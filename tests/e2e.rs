//! End-to-end: serve a generated video over HTTP, upload it through the RPC, and check the HLS output.
//! Skipped automatically when ffmpeg is not installed.
use axum::{routing::get, Router};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use video_bucket::{app, auth, config::Config, rpc};

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg").arg("-version").output().is_ok()
        && Command::new("ffprobe").arg("-version").output().is_ok()
}

fn ffmpeg(args: &[&str], out: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-y", "-v", "error"])
        .args(args)
        .arg(out)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg could not generate the test video");
}

fn make_video(path: &Path, vcodec: &str) {
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-c:v",
            vcodec,
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        path,
    );
}

/// Two audio tracks (English, Hindi) and one embedded subtitle track.
fn make_rich_video(dir: &Path) -> std::path::PathBuf {
    let srt = dir.join("sub.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:02,000\nHello there\n\n").unwrap();
    let out = dir.join("rich.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=3",
            "-i",
            srt.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:s",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-c:s",
            "mov_text",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=hin",
            "-metadata:s:s:0",
            "language=eng",
        ],
        &out,
    );
    out
}

async fn call(s: &app::AppState, token: Option<&str>, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    rpc::handle(s, token, body.to_string().as_bytes()).await
}

/// Serve `body` at `/clip.mp4` and return a ready app state plus an admin token.
async fn setup(work: &Path, body: Vec<u8>, content_type: &'static str) -> (app::AppState, String, String) {
    let origin = Router::new().route(
        "/clip.mp4",
        get(move || {
            let b = body.clone();
            async move { ([("content-type", content_type)], b) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });

    let hash = auth::hash_password("pw").unwrap();
    let data = work.join("data");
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
    (state, token, format!("http://{addr}/clip.mp4"))
}

/// Start an upload and wait for the finished job. Returns the video id.
async fn upload_and_wait(state: &app::AppState, token: &str, url: &str) -> String {
    let r = call(
        state,
        Some(token),
        "upload.from_url",
        json!({"url": url, "title": "Demo"}),
    )
    .await;
    let job_id = r["result"]["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("upload failed: {r}"))
        .to_string();
    for _ in 0..240 {
        let j = call(state, Some(token), "jobs.get", json!({"id": job_id})).await["result"].clone();
        match j["state"].as_str().unwrap() {
            "done" => return j["video_id"].as_str().unwrap().to_string(),
            "failed" => panic!("job failed: {}", j["message"]),
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    panic!("job did not finish in time");
}

async fn run_upload(vcodec: &str, expect_renditions: &[&str]) {
    let work = tempfile::tempdir().unwrap();
    let sample = work.path().join("sample.mp4");
    make_video(&sample, vcodec);
    let (state, token, url) = setup(work.path(), std::fs::read(&sample).unwrap(), "video/mp4").await;
    let id = upload_and_wait(&state, &token, &url).await;

    let list = call(&state, None, "videos.list", json!({})).await["result"].clone();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["title"], "Demo");
    let names: Vec<String> = serde_json::from_value(list[0]["renditions"].clone()).unwrap();
    assert_eq!(names, expect_renditions);
    assert!((list[0]["duration_secs"].as_f64().unwrap() - 3.0).abs() < 0.6);
    assert_eq!(list[0]["has_thumb"], true);
    assert_eq!(list[0]["audio_tracks"], json!([]));
    assert_eq!(list[0]["subtitles"], json!([]));

    let dir = state.store.video_dir(&id);
    let master = std::fs::read_to_string(dir.join("master.m3u8")).unwrap();
    assert!(master.contains("#EXT-X-STREAM-INF"));
    assert!(!master.contains("EXT-X-MEDIA"));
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
async fn multiple_audio_tracks_and_embedded_subtitles() {
    if !have_ffmpeg() {
        eprintln!("ffmpeg not found, skipping");
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let rich = make_rich_video(work.path());
    let (state, token, url) = setup(work.path(), std::fs::read(rich).unwrap(), "video/mp4").await;
    let id = upload_and_wait(&state, &token, &url).await;

    let v = call(&state, None, "videos.get", json!({"id": id})).await["result"].clone();
    assert_eq!(v["renditions"], json!(["source"]));
    assert_eq!(v["audio_tracks"][0]["label"], "English");
    assert_eq!(v["audio_tracks"][1]["label"], "Hindi");
    assert_eq!(v["subtitles"][0]["id"], "s0");
    assert_eq!(v["subtitles"][0]["label"], "English");

    let dir = state.store.video_dir(&id);
    let master = std::fs::read_to_string(dir.join("master.m3u8")).unwrap();
    assert!(master.contains("TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\""));
    assert!(master.contains("NAME=\"Hindi\""));
    assert!(master.contains("AUDIO=\"aud\""));
    for n in ["source", "audio_0", "audio_1"] {
        let pl = std::fs::read_to_string(dir.join(n).join("index.m3u8")).unwrap();
        assert!(pl.contains("#EXT-X-ENDLIST"), "{n} playlist incomplete");
    }
    let vtt = std::fs::read_to_string(dir.join("subs").join("s0.vtt")).unwrap();
    assert!(vtt.starts_with("WEBVTT") && vtt.contains("Hello there"));

    // An admin can add a second subtitle track and remove it again.
    let added = call(
        &state,
        Some(&token),
        "videos.add_subtitle",
        json!({"id": id, "label": "Extra", "content": "1\n00:00:01,000 --> 00:00:02,000\nHi\n"}),
    )
    .await;
    let sub_id = added["result"]["id"].as_str().unwrap().to_string();
    let v = call(&state, None, "videos.get", json!({"id": id})).await["result"].clone();
    assert_eq!(v["subtitles"].as_array().unwrap().len(), 2);
    call(
        &state,
        Some(&token),
        "videos.remove_subtitle",
        json!({"id": id, "sub_id": sub_id}),
    )
    .await;
    let v = call(&state, None, "videos.get", json!({"id": id})).await["result"].clone();
    assert_eq!(v["subtitles"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn non_video_download_fails_cleanly() {
    let work = tempfile::tempdir().unwrap();
    let (state, token, url) = setup(work.path(), b"<html>sign in</html>".to_vec(), "text/html").await;
    let r = call(&state, Some(&token), "upload.from_url", json!({"url": url})).await;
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
