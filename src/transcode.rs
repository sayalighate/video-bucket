//! ffprobe/ffmpeg planning and execution: turns any upload into HLS.
use crate::config::{Config, TranscodeMode};
use crate::store::{AudioTrack, Subtitle};
use crate::subtitles::track_label;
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
/// Subtitle codecs ffmpeg can convert to WebVTT. Bitmap subtitles (PGS, DVD) are skipped.
const TEXT_SUBS: [&str; 6] = ["subrip", "ass", "ssa", "mov_text", "webvtt", "text"];

#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    pub codec: String,
    pub lang: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub vcodec: String,
    pub pix_fmt: String,
    pub audios: Vec<StreamInfo>,
    pub subs: Vec<StreamInfo>,
    pub bit_rate: u64,
}

impl Probe {
    /// True when browsers can play the video as it is, so no re-encode is needed.
    /// With several audio tracks, audio is always handled separately, so only the video matters.
    pub fn copy_compatible(&self) -> bool {
        self.vcodec == "h264"
            && (self.pix_fmt == "yuv420p" || self.pix_fmt.is_empty())
            && (self.separate_audio()
                || self
                    .audios
                    .first()
                    .is_none_or(|a| a.codec == "aac" || a.codec == "mp3"))
    }

    /// Several audio tracks become separate HLS audio renditions the player can switch between.
    pub fn separate_audio(&self) -> bool {
        self.audios.len() > 1
    }
}

fn stream_info(s: &Value) -> StreamInfo {
    let tag = |k: &str| {
        s["tags"][k]
            .as_str()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
    };
    StreamInfo {
        codec: s["codec_name"].as_str().unwrap_or("").into(),
        lang: tag("language").filter(|l| !l.eq_ignore_ascii_case("und")),
        title: tag("title"),
    }
}

pub fn parse_probe(json: &str) -> Result<Probe> {
    let v: Value = serde_json::from_str(json).context("ffprobe returned invalid JSON")?;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .ok_or_else(|| anyhow!("file has no video stream"))?;
    let of_type = |t: &str| -> Vec<StreamInfo> {
        streams
            .iter()
            .filter(|s| s["codec_type"] == t)
            .map(stream_info)
            .collect()
    };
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
        audios: of_type("audio"),
        subs: of_type("subtitle"),
        bit_rate: num(&v["format"]["bit_rate"]).unwrap_or(0.0) as u64,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Copy,
    Encode {
        height: u32,
        v_kbps: u32,
    },
    /// One audio track as its own HLS playlist (`0:a:{track}` in the source).
    Audio {
        track: usize,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
    pub name: String,
    pub kind: Kind,
}

impl Rendition {
    pub fn is_audio(&self) -> bool {
        matches!(self.kind, Kind::Audio { .. })
    }
}

/// Video renditions first, then one audio rendition per track when there are several.
pub fn plan(p: &Probe, mode: TranscodeMode, max_height: u32) -> Vec<Rendition> {
    let copy_ok = matches!(mode, TranscodeMode::Auto | TranscodeMode::Copy) && p.copy_compatible();
    let mut out: Vec<Rendition> = if copy_ok {
        vec![Rendition {
            name: "source".into(),
            kind: Kind::Copy,
        }]
    } else {
        let limit = p.height.min(max_height.max(2));
        let mut v: Vec<Rendition> = LADDER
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
        if v.is_empty() {
            let h = limit & !1;
            v.push(Rendition {
                name: format!("{h}p"),
                kind: Kind::Encode {
                    height: h,
                    v_kbps: 700,
                },
            });
        }
        v
    };
    if p.separate_audio() {
        out.extend((0..p.audios.len()).map(|i| Rendition {
            name: format!("audio_{i}"),
            kind: Kind::Audio { track: i },
        }));
    }
    out
}

pub fn ffmpeg_args(input: &Path, out_dir: &Path, r: &Rendition, separate_audio: bool) -> Vec<String> {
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
    match &r.kind {
        Kind::Audio { track } => {
            a.extend(["-map".to_string(), format!("0:a:{track}")]);
            a.extend(["-vn", "-sn", "-dn", "-c:a", "aac"].map(String::from));
            a.extend([
                "-b:a".to_string(),
                format!("{AUDIO_KBPS}k"),
                "-ac".into(),
                "2".into(),
            ]);
        }
        Kind::Copy => {
            a.extend(["-map", "0:v:0"].map(String::from));
            if !separate_audio {
                a.extend(["-map", "0:a:0?"].map(String::from));
            }
            a.extend(["-sn", "-dn", "-c:v", "copy"].map(String::from));
            if separate_audio {
                a.push("-an".into());
            } else {
                a.extend(["-c:a", "copy"].map(String::from));
            }
        }
        Kind::Encode { height, v_kbps } => {
            a.extend(["-map", "0:v:0"].map(String::from));
            if !separate_audio {
                a.extend(["-map", "0:a:0?"].map(String::from));
            }
            a.extend(["-sn", "-dn"].map(String::from));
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
            ]);
            if separate_audio {
                a.push("-an".into());
            } else {
                a.extend([
                    "-c:a".to_string(),
                    "aac".into(),
                    "-b:a".into(),
                    format!("{AUDIO_KBPS}k"),
                    "-ac".into(),
                    "2".into(),
                ]);
            }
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

/// ffmpeg arguments that extract text subtitle stream `0:s:{index}` as WebVTT.
pub fn subtitle_args(input: &Path, index: usize, out: &Path) -> Vec<String> {
    vec![
        "-y".into(),
        "-nostdin".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        format!("0:s:{index}"),
        "-c:s".into(),
        "webvtt".into(),
        "-f".into(),
        "webvtt".into(),
        out.to_string_lossy().into_owned(),
    ]
}

/// Text subtitle streams as (index among subtitle streams, stream).
pub fn extractable_subs(p: &Probe) -> Vec<(usize, &StreamInfo)> {
    p.subs
        .iter()
        .enumerate()
        .filter(|(_, s)| TEXT_SUBS.contains(&s.codec.as_str()))
        .collect()
}

fn even(n: u32) -> u32 {
    n & !1
}

/// Unique, display-ready names for the audio tracks.
pub fn audio_labels(p: &Probe) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for (i, a) in p.audios.iter().enumerate() {
        let base = track_label(a.title.as_deref(), a.lang.as_deref(), i);
        let mut label = base.clone();
        let mut n = 2;
        while labels.contains(&label) {
            label = format!("{base} ({n})");
            n += 1;
        }
        labels.push(label);
    }
    labels
}

pub fn master_playlist(p: &Probe, renditions: &[Rendition]) -> String {
    let separate = p.separate_audio();
    let mut rows: Vec<(u64, String)> = renditions
        .iter()
        .filter(|r| !r.is_audio())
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
                Kind::Audio { .. } => unreachable!("filtered above"),
            };
            let audio = if separate { ",AUDIO=\"aud\"" } else { "" };
            (
                bw,
                format!(
                    "#EXT-X-STREAM-INF:BANDWIDTH={bw},RESOLUTION={w}x{h}{audio}\n{}/index.m3u8\n",
                    r.name
                ),
            )
        })
        .collect();
    rows.sort_by_key(|(bw, _)| *bw);
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    if separate {
        let labels = audio_labels(p);
        for (i, a) in p.audios.iter().enumerate() {
            let lang = a
                .lang
                .as_deref()
                .map(crate::subtitles::clean_label)
                .filter(|l| !l.is_empty())
                .map(|l| format!("LANGUAGE=\"{l}\","))
                .unwrap_or_default();
            let default = if i == 0 { "YES" } else { "NO" };
            out.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"{}\",{lang}DEFAULT={default},AUTOSELECT=YES,URI=\"audio_{i}/index.m3u8\"\n",
                labels[i]
            ));
        }
    }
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
    /// Video rendition names only.
    pub renditions: Vec<String>,
    pub audio_tracks: Vec<AudioTrack>,
    pub subtitles: Vec<Subtitle>,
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
    let separate = p.separate_audio();
    let n = plan.len() as f32;
    for (i, r) in plan.iter().enumerate() {
        tokio::fs::create_dir_all(out_dir.join(&r.name)).await?;
        let base = i as f32;
        let args = ffmpeg_args(input, out_dir, r, separate);
        run_ffmpeg(cfg, args, p.duration, |f| progress((base + f.min(1.0)) / n)).await?;
    }
    tokio::fs::write(out_dir.join("master.m3u8"), master_playlist(&p, &plan)).await?;

    // Embedded text subtitles become WebVTT files. A failure here never fails the upload.
    let mut subtitles = Vec::new();
    for (idx, s) in extractable_subs(&p) {
        let dir = out_dir.join("subs");
        let _ = tokio::fs::create_dir_all(&dir).await;
        let id = format!("s{idx}");
        let out = dir.join(format!("{id}.vtt"));
        let ok = command(&cfg.ffmpeg, &subtitle_args(input, idx, &out))
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        let non_empty = tokio::fs::metadata(&out)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false);
        if ok && non_empty {
            subtitles.push(Subtitle {
                id,
                label: track_label(s.title.as_deref(), s.lang.as_deref(), idx),
                lang: s.lang.clone().unwrap_or_default(),
            });
        } else {
            let _ = tokio::fs::remove_file(&out).await;
        }
    }

    let audio_tracks = if separate {
        audio_labels(&p)
            .into_iter()
            .zip(&p.audios)
            .map(|(label, a)| AudioTrack {
                label,
                lang: a.lang.clone().unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };

    let at = (p.duration * 0.1).min(30.0);
    let thumb = out_dir.join("thumb.jpg");
    let targs: Vec<String> = vec![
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
    ];
    let has_thumb = command(&cfg.ffmpeg, &targs)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
        && thumb.exists();
    progress(1.0);
    Ok(Processed {
        duration: p.duration,
        renditions: plan
            .iter()
            .filter(|r| !r.is_audio())
            .map(|r| r.name.clone())
            .collect(),
        audio_tracks,
        subtitles,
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
        {"codec_type":"audio","codec_name":"aac","tags":{"language":"eng","title":"Stereo"}},
        {"codec_type":"audio","codec_name":"ac3","tags":{"language":"hin"}},
        {"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}},
        {"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle","tags":{"language":"fra"}},
        {"codec_type":"subtitle","codec_name":"ass","tags":{"language":"und","title":"Signs"}}
      ],
      "format": {"duration":"125.5","bit_rate":"4000000"}
    }"#;

    fn stream(codec: &str, lang: Option<&str>) -> StreamInfo {
        StreamInfo {
            codec: codec.into(),
            lang: lang.map(String::from),
            title: None,
        }
    }

    fn probe_of(h: u32, v: &str, audios: &[(&str, Option<&str>)]) -> Probe {
        Probe {
            duration: 60.0,
            width: h * 16 / 9,
            height: h,
            vcodec: v.into(),
            pix_fmt: "yuv420p".into(),
            audios: audios.iter().map(|(c, l)| stream(c, *l)).collect(),
            subs: vec![],
            bit_rate: 3_000_000,
        }
    }

    fn aac1(h: u32, v: &str) -> Probe {
        probe_of(h, v, &[("aac", None)])
    }

    #[test]
    fn parses_probe_and_skips_cover_art() {
        let p = parse_probe(SAMPLE).unwrap();
        assert_eq!((p.width, p.height), (1920, 1080));
        assert_eq!(p.vcodec, "h264");
        assert_eq!(p.duration, 125.5);
        assert_eq!(p.bit_rate, 4_000_000);
        assert_eq!(p.audios.len(), 2);
        assert_eq!(p.audios[0].lang.as_deref(), Some("eng"));
        assert_eq!(p.audios[0].title.as_deref(), Some("Stereo"));
        assert_eq!(p.subs.len(), 3);
        assert_eq!(p.subs[2].lang, None, "und is dropped");
        assert!(p.separate_audio());
        assert!(
            p.copy_compatible(),
            "several audio tracks never block remuxing the video"
        );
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
        assert!(aac1(720, "h264").copy_compatible());
        assert!(probe_of(720, "h264", &[]).copy_compatible());
        assert!(!aac1(720, "hevc").copy_compatible());
        assert!(!probe_of(720, "h264", &[("ac3", None)]).copy_compatible());
        let mut p = aac1(720, "h264");
        p.pix_fmt = "yuv420p10le".into();
        assert!(!p.copy_compatible());
    }

    #[test]
    fn only_text_subtitles_are_extracted() {
        let p = parse_probe(SAMPLE).unwrap();
        let idx: Vec<usize> = extractable_subs(&p).into_iter().map(|(i, _)| i).collect();
        assert_eq!(idx, [0, 2], "the PGS bitmap track at index 1 is skipped");
    }

    #[test]
    fn plan_copies_when_possible() {
        let r = plan(&aac1(1080, "h264"), TranscodeMode::Auto, 1080);
        assert_eq!(
            r,
            vec![Rendition {
                name: "source".into(),
                kind: Kind::Copy
            }]
        );
        assert_eq!(plan(&aac1(1080, "h264"), TranscodeMode::Ladder, 1080).len(), 4);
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
            names(&aac1(1080, "hevc"), 1080),
            ["1080p", "720p", "480p", "360p"]
        );
        assert_eq!(names(&aac1(1080, "hevc"), 720), ["720p", "480p", "360p"]);
        assert_eq!(names(&aac1(500, "hevc"), 1080), ["480p", "360p"]);
        assert_eq!(names(&probe_of(240, "hevc", &[]), 1080), ["240p"]);
        assert_eq!(names(&aac1(2160, "vp9"), 1080), ["1080p", "720p", "480p", "360p"]);
    }

    #[test]
    fn plan_adds_audio_renditions_for_multiple_tracks() {
        let p = probe_of(
            720,
            "h264",
            &[("aac", Some("eng")), ("ac3", Some("hin")), ("aac", None)],
        );
        let names: Vec<String> = plan(&p, TranscodeMode::Auto, 1080)
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, ["source", "audio_0", "audio_1", "audio_2"]);
    }

    #[test]
    fn encode_args_with_muxed_audio() {
        let r = Rendition {
            name: "720p".into(),
            kind: Kind::Encode {
                height: 720,
                v_kbps: 2800,
            },
        };
        let a = ffmpeg_args(&PathBuf::from("in.mkv"), &PathBuf::from("out"), &r, false);
        let joined = a.join(" ");
        assert!(joined.contains("-i in.mkv"));
        assert!(joined.contains("-map 0:a:0?"));
        assert!(joined.contains("scale=-2:720"));
        assert!(joined.contains("-b:v 2800k"));
        assert!(joined.contains("-maxrate 2996k"));
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("-hls_time 6"));
        assert!(joined.contains("expr:gte(t,n_forced*6)"));
        assert!(a.last().unwrap().ends_with("index.m3u8"));
        assert!(a.last().unwrap().contains("720p"));
    }

    #[test]
    fn video_renditions_drop_audio_when_it_is_separate() {
        let r = Rendition {
            name: "720p".into(),
            kind: Kind::Encode {
                height: 720,
                v_kbps: 2800,
            },
        };
        let joined = ffmpeg_args(&PathBuf::from("in.mkv"), &PathBuf::from("out"), &r, true).join(" ");
        assert!(joined.contains("-an") && !joined.contains("-map 0:a"));
        let c = Rendition {
            name: "source".into(),
            kind: Kind::Copy,
        };
        let joined = ffmpeg_args(&PathBuf::from("in.mp4"), &PathBuf::from("out"), &c, true).join(" ");
        assert!(joined.contains("-c:v copy") && joined.contains("-an") && !joined.contains("-c:a copy"));
    }

    #[test]
    fn audio_rendition_args() {
        let r = Rendition {
            name: "audio_1".into(),
            kind: Kind::Audio { track: 1 },
        };
        let joined = ffmpeg_args(&PathBuf::from("in.mkv"), &PathBuf::from("out"), &r, true).join(" ");
        assert!(joined.contains("-map 0:a:1"));
        assert!(joined.contains("-vn"));
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("audio_1"));
        assert!(!joined.contains("-map 0:v"));
    }

    #[test]
    fn copy_args_do_not_reencode() {
        let r = Rendition {
            name: "source".into(),
            kind: Kind::Copy,
        };
        let joined = ffmpeg_args(&PathBuf::from("in.mp4"), &PathBuf::from("out"), &r, false).join(" ");
        assert!(joined.contains("-c:v copy -c:a copy"));
        assert!(!joined.contains("libx264"));
    }

    #[test]
    fn subtitle_extraction_args() {
        let a = subtitle_args(&PathBuf::from("in.mkv"), 2, &PathBuf::from("o/s2.vtt")).join(" ");
        assert!(a.contains("-map 0:s:2"));
        assert!(a.contains("-c:s webvtt"));
        assert!(a.ends_with("s2.vtt"));
    }

    #[test]
    fn master_is_sorted_and_scaled() {
        let p = aac1(1080, "hevc");
        let m = master_playlist(&p, &plan(&p, TranscodeMode::Auto, 1080));
        let first = m.find("360p/index.m3u8").unwrap();
        let last = m.find("1080p/index.m3u8").unwrap();
        assert!(first < last);
        assert!(m.starts_with("#EXTM3U"));
        assert!(m.contains("BANDWIDTH=5128000,RESOLUTION=1920x1080"));
        assert!(m.contains("RESOLUTION=640x360"));
        assert!(!m.contains("EXT-X-MEDIA"));
    }

    #[test]
    fn master_for_copy_uses_source_bitrate() {
        let p = aac1(720, "h264");
        let m = master_playlist(&p, &plan(&p, TranscodeMode::Auto, 1080));
        assert!(m.contains("BANDWIDTH=3000000,RESOLUTION=1280x720"));
        assert!(m.contains("source/index.m3u8"));
    }

    #[test]
    fn master_lists_alternate_audio() {
        let p = probe_of(
            720,
            "h264",
            &[("aac", Some("eng")), ("ac3", Some("hin")), ("aac", Some("eng"))],
        );
        let m = master_playlist(&p, &plan(&p, TranscodeMode::Auto, 1080));
        assert!(m.contains("TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=YES"));
        assert!(m.contains("NAME=\"Hindi\",LANGUAGE=\"hin\",DEFAULT=NO"));
        assert!(
            m.contains("NAME=\"English (2)\""),
            "duplicate names are made unique"
        );
        assert!(m.contains("URI=\"audio_2/index.m3u8\""));
        assert!(m.contains("RESOLUTION=1280x720,AUDIO=\"aud\""));
        assert_eq!(
            m.matches("EXT-X-STREAM-INF").count(),
            1,
            "audio playlists are not variants"
        );
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress_line("out_time_us=2500000"), Some(2.5));
        assert_eq!(parse_progress_line("out_time_us=-5"), Some(0.0));
        assert_eq!(parse_progress_line("frame=12"), None);
        assert_eq!(parse_progress_line("out_time_us=N/A"), None);
    }
}
