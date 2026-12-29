//! ffprobe/ffmpeg planning and execution: turns any upload into HLS.
use crate::config::{Config, TranscodeMode};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

pub const SEGMENT_SECS: u32 = 6;
/// (height, video kbit/s), highest first.
const LADDER: [(u32, u32); 4] = [(1080, 5000), (720, 2800), (480, 1200), (360, 700)];
const AUDIO_KBPS: u32 = 128;

#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub vcodec: String,
    pub pix_fmt: String,
    pub acodec: Option<String>,
    pub bit_rate: u64,
}

impl Probe {
    /// True when browsers can play the streams as they are, so no re-encode is needed.
    pub fn copy_compatible(&self) -> bool {
        self.vcodec == "h264"
            && (self.pix_fmt == "yuv420p" || self.pix_fmt.is_empty())
            && self.acodec.as_deref().map_or(true, |a| a == "aac" || a == "mp3")
    }
}

pub fn parse_probe(json: &str) -> Result<Probe> {
    let v: Value = serde_json::from_str(json).context("ffprobe returned invalid JSON")?;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .ok_or_else(|| anyhow!("file has no video stream"))?;
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    let num = |x: &Value| -> Option<f64> { x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_f64()) };
    let duration = num(&v["format"]["duration"])
        .or_else(|| num(&video["duration"]))
        .unwrap_or(0.0);
    let height = video["height"].as_u64().unwrap_or(0) as u32;
    let width = video["width"].as_u64().unwrap_or(0) as u32;
    if height == 0 || width == 0 {
        bail!("video stream has no dimensions");
    }
    Ok(Probe {
        duration,
        width,
        height,
        vcodec: video["codec_name"].as_str().unwrap_or("").into(),
        pix_fmt: video["pix_fmt"].as_str().unwrap_or("").into(),
        acodec: audio.and_then(|a| a["codec_name"].as_str()).map(String::from),
        bit_rate: num(&v["format"]["bit_rate"]).unwrap_or(0.0) as u64,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Copy,
    Encode { height: u32, v_kbps: u32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
    pub name: String,
    pub kind: Kind,
}

pub fn plan(p: &Probe, mode: TranscodeMode, max_height: u32) -> Vec<Rendition> {
    let copy_ok = matches!(mode, TranscodeMode::Auto | TranscodeMode::Copy) && p.copy_compatible();
    if copy_ok {
        return vec![Rendition {
            name: "source".into(),
            kind: Kind::Copy,
        }];
    }
    let limit = p.height.min(max_height.max(2));
    let mut out: Vec<Rendition> = LADDER
        .iter()
        .filter(|(h, _)| *h <= limit)
        .map(|(h, k)| Rendition {
            name: format!("{h}p"),
            kind: Kind::Encode {
                height: *h,
                v_kbps: *k,
            },
        })
        .collect();
    if out.is_empty() {
        let h = limit & !1;
        out.push(Rendition {
            name: format!("{h}p"),
            kind: Kind::Encode {
                height: h,
                v_kbps: 700,
            },
        });
    }
    out
}

pub fn ffmpeg_args(input: &Path, out_dir: &Path, r: &Rendition) -> Vec<String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = [
        "-y",
        "-nostdin",
        "-v",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
        "-i",
    ]
    .iter()
    .map(|x| x.to_string())
    .collect();
    a.push(s(input));
    a.extend(["-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn"].map(String::from));
    match &r.kind {
        Kind::Copy => {
            a.extend(["-c:v", "copy", "-c:a", "copy"].map(String::from));
        }
        Kind::Encode { height, v_kbps } => {
            let maxrate = v_kbps * 107 / 100;
            a.extend([
                "-vf".to_string(),
                format!("scale=-2:{height}"),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "veryfast".into(),
                "-profile:v".into(),
                "main".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-b:v".into(),
                format!("{v_kbps}k"),
                "-maxrate".into(),
                format!("{maxrate}k"),
                "-bufsize".into(),
                format!("{}k", v_kbps * 3 / 2),
                "-force_key_frames".into(),
                format!("expr:gte(t,n_forced*{SEGMENT_SECS})"),
                "-sc_threshold".into(),
                "0".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                format!("{AUDIO_KBPS}k"),
                "-ac".into(),
                "2".into(),
            ]);
        }
    }
    let seg = out_dir.join(&r.name).join("seg_%05d.ts");
    a.extend([
        "-f".to_string(),
        "hls".into(),
        "-hls_time".into(),
        SEGMENT_SECS.to_string(),
        "-hls_playlist_type".into(),
        "vod".into(),
        "-hls_segment_filename".into(),
        s(&seg),
        s(&out_dir.join(&r.name).join("index.m3u8")),
    ]);
    a
}

fn even(n: u32) -> u32 {
    n & !1
}

pub fn master_playlist(p: &Probe, renditions: &[Rendition]) -> String {
    let mut rows: Vec<(u64, String)> = renditions
        .iter()
        .map(|r| {
            let (bw, w, h) = match &r.kind {
                Kind::Copy => (
                    if p.bit_rate > 0 { p.bit_rate } else { 5_000_000 },
                    p.width,
                    p.height,
                ),
                Kind::Encode { height, v_kbps } => {
                    let w = even((p.width as f64 * *height as f64 / p.height as f64).round() as u32);
                    ((*v_kbps as u64 + AUDIO_KBPS as u64) * 1000, w, *height)
                }
            };
            (
                bw,
                format!(
                    "#EXT-X-STREAM-INF:BANDWIDTH={bw},RESOLUTION={w}x{h}\n{}/index.m3u8\n",
                    r.name
                ),
            )
        })
        .collect();
    rows.sort_by_key(|(bw, _)| *bw);
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    for (_, row) in rows {
        out.push_str(&row);
    }
    out
}

/// Parse an ffmpeg `-progress` line, returning seconds of output produced.
pub fn parse_progress_line(line: &str) -> Option<f64> {
    let us: i64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    Some(us.max(0) as f64 / 1_000_000.0)
}

fn command(bin: &str, args: &[String]) -> Command {
    #[cfg(unix)]
    let mut c = {
        let mut c = Command::new("nice");
        c.args(["-n", "19", bin]);
        c
    };
    #[cfg(not(unix))]
    let mut c = Command::new(bin);
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    c
}

pub async fn probe(cfg: &Config, input: &Path) -> Result<Probe> {
    let args: Vec<String> = [
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([input.to_string_lossy().into_owned()])
    .collect();
    let out = command(&cfg.ffprobe, &args)
        .output()
        .await
        .context("could not run ffprobe")?;
    if !out.status.success() {
        bail!(
            "not a readable video file: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_probe(&String::from_utf8_lossy(&out.stdout))
}

async fn run_ffmpeg(cfg: &Config, args: Vec<String>, duration: f64, on_frac: impl Fn(f32)) -> Result<()> {
    let mut child = command(&cfg.ffmpeg, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run ffmpeg")?;
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await? {
        if let (Some(t), true) = (parse_progress_line(&line), duration > 0.0) {
            on_frac((t / duration) as f32);
        }
    }
    let status = child.wait().await?;
    if !status.success() {
        let err = err_task.await.unwrap_or_default();
        let tail: String = err
            .trim()
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("ffmpeg failed: {tail}");
    }
    Ok(())
}

pub struct Processed {
    pub duration: f64,
    pub renditions: Vec<String>,
    pub has_thumb: bool,
}

/// Convert `input` into HLS inside `out_dir`. `progress` gets 0.0..=1.0 overall.
pub async fn process(
    cfg: &Config,
    input: &Path,
    out_dir: &Path,
    progress: impl Fn(f32),
) -> Result<Processed> {
    let p = probe(cfg, input).await?;
    let plan = plan(&p, cfg.transcode, cfg.max_height);
    let n = plan.len() as f32;
    for (i, r) in plan.iter().enumerate() {
        tokio::fs::create_dir_all(out_dir.join(&r.name)).await?;
        let base = i as f32;
        run_ffmpeg(cfg, ffmpeg_args(input, out_dir, r), p.duration, |f| {
            progress((base + f.min(1.0)) / n)
        })
        .await?;
    }
    tokio::fs::write(out_dir.join("master.m3u8"), master_playlist(&p, &plan)).await?;

    let at = (p.duration * 0.1).min(30.0);
    let thumb = out_dir.join("thumb.jpg");
    let targs: Vec<String> = [
        "-y".to_string(),
        "-nostdin".into(),
        "-v".into(),
        "error".into(),
        "-ss".into(),
        format!("{at:.2}"),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-frames:v".into(),
        "1".into(),
        "-vf".into(),
        "scale=480:-2".into(),
        "-q:v".into(),
        "4".into(),
        thumb.to_string_lossy().into_owned(),
    ]
    .into();
    let has_thumb = command(&cfg.ffmpeg, &targs)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
        && thumb.exists();
    progress(1.0);
    Ok(Processed {
        duration: p.duration,
        renditions: plan.into_iter().map(|r| r.name).collect(),
        has_thumb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const SAMPLE: &str = r#"{
      "streams": [
        {"codec_type":"video","codec_name":"mjpeg","width":10,"height":10,"disposition":{"attached_pic":1}},
        {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p","disposition":{"attached_pic":0}},
        {"codec_type":"audio","codec_name":"aac"}
      ],
      "format": {"duration":"125.5","bit_rate":"4000000"}
    }"#;

    fn probe_of(h: u32, v: &str, a: Option<&str>) -> Probe {
        Probe {
            duration: 60.0,
            width: h * 16 / 9,
            height: h,
            vcodec: v.into(),
            pix_fmt: "yuv420p".into(),
            acodec: a.map(String::from),
            bit_rate: 3_000_000,
        }
    }

    #[test]
    fn parses_probe_and_skips_cover_art() {
        let p = parse_probe(SAMPLE).unwrap();
        assert_eq!((p.width, p.height), (1920, 1080));
        assert_eq!(p.vcodec, "h264");
        assert_eq!(p.duration, 125.5);
        assert_eq!(p.bit_rate, 4_000_000);
        assert!(p.copy_compatible());
    }

    #[test]
    fn probe_errors() {
        assert!(parse_probe("not json").is_err());
        assert!(parse_probe(r#"{"streams":[{"codec_type":"audio"}],"format":{}}"#).is_err());
        assert!(
            parse_probe(r#"{"streams":[{"codec_type":"video","codec_name":"h264"}],"format":{}}"#).is_err()
        );
    }

    #[test]
    fn copy_compatibility() {
        assert!(probe_of(720, "h264", Some("aac")).copy_compatible());
        assert!(probe_of(720, "h264", None).copy_compatible());
        assert!(!probe_of(720, "hevc", Some("aac")).copy_compatible());
        assert!(!probe_of(720, "h264", Some("ac3")).copy_compatible());
        let mut p = probe_of(720, "h264", Some("aac"));
        p.pix_fmt = "yuv420p10le".into();
        assert!(!p.copy_compatible());
    }

    #[test]
    fn plan_copies_when_possible() {
        let r = plan(&probe_of(1080, "h264", Some("aac")), TranscodeMode::Auto, 1080);
        assert_eq!(
            r,
            vec![Rendition {
                name: "source".into(),
                kind: Kind::Copy
            }]
        );
        // Ladder mode always encodes.
        assert!(plan(&probe_of(1080, "h264", Some("aac")), TranscodeMode::Ladder, 1080).len() == 4);
    }

    #[test]
    fn plan_never_upscales_and_respects_cap() {
        let names = |p: &Probe, cap| {
            plan(p, TranscodeMode::Auto, cap)
                .into_iter()
                .map(|r| r.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&probe_of(1080, "hevc", Some("aac")), 1080),
            ["1080p", "720p", "480p", "360p"]
        );
        assert_eq!(
            names(&probe_of(1080, "hevc", Some("aac")), 720),
            ["720p", "480p", "360p"]
        );
        assert_eq!(names(&probe_of(500, "hevc", Some("aac")), 1080), ["480p", "360p"]);
        assert_eq!(names(&probe_of(240, "hevc", None), 1080), ["240p"]);
        assert_eq!(
            names(&probe_of(2160, "vp9", None), 1080),
            ["1080p", "720p", "480p", "360p"]
        );
    }

    #[test]
    fn encode_args() {
        let r = Rendition {
            name: "720p".into(),
            kind: Kind::Encode {
                height: 720,
                v_kbps: 2800,
            },
        };
        let a = ffmpeg_args(&PathBuf::from("in.mkv"), &PathBuf::from("out"), &r);
        let joined = a.join(" ");
        assert!(joined.contains("-i in.mkv"));
        assert!(joined.contains("scale=-2:720"));
        assert!(joined.contains("-b:v 2800k"));
        assert!(joined.contains("-maxrate 2996k"));
        assert!(joined.contains("-hls_time 6"));
        assert!(joined.contains("expr:gte(t,n_forced*6)"));
        assert!(a.last().unwrap().ends_with("index.m3u8"));
        assert!(a.last().unwrap().contains("720p"));
    }

    #[test]
    fn copy_args_do_not_reencode() {
        let r = Rendition {
            name: "source".into(),
            kind: Kind::Copy,
        };
        let joined = ffmpeg_args(&PathBuf::from("in.mp4"), &PathBuf::from("out"), &r).join(" ");
        assert!(joined.contains("-c:v copy -c:a copy"));
        assert!(!joined.contains("libx264"));
    }

    #[test]
    fn master_is_sorted_and_scaled() {
        let p = probe_of(1080, "hevc", Some("aac"));
        let m = master_playlist(&p, &plan(&p, TranscodeMode::Auto, 1080));
        let first = m.find("360p/index.m3u8").unwrap();
        let last = m.find("1080p/index.m3u8").unwrap();
        assert!(first < last);
        assert!(m.starts_with("#EXTM3U"));
        assert!(m.contains("BANDWIDTH=5128000,RESOLUTION=1920x1080"));
        assert!(m.contains("RESOLUTION=640x360"));
    }

    #[test]
    fn master_for_copy_uses_source_bitrate() {
        let p = probe_of(720, "h264", Some("aac"));
        let m = master_playlist(&p, &plan(&p, TranscodeMode::Auto, 1080));
        assert!(m.contains("BANDWIDTH=3000000,RESOLUTION=1280x720"));
        assert!(m.contains("source/index.m3u8"));
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress_line("out_time_us=2500000"), Some(2.5));
        assert_eq!(parse_progress_line("out_time_us=-5"), Some(0.0));
        assert_eq!(parse_progress_line("frame=12"), None);
        assert_eq!(parse_progress_line("out_time_us=N/A"), None);
    }
}
