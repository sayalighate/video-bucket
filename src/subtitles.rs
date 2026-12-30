//! Subtitle helpers: SRT to WebVTT conversion, track labels, and size-limited fetching.
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use url::Url;

/// Largest subtitle file accepted, in bytes.
pub const MAX_BYTES: usize = 1024 * 1024;
pub const MAX_PER_VIDEO: usize = 20;

/// Convert SRT (or pass through WebVTT) into WebVTT.
pub fn to_vtt(text: &str) -> Result<String> {
    let t = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    if t.trim_start().starts_with("WEBVTT") {
        return Ok(t);
    }
    let mut out = String::from("WEBVTT\n\n");
    let mut cues = 0;
    for line in t.lines() {
        if line.contains("-->") {
            out.push_str(&line.replace(',', "."));
            cues += 1;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if cues == 0 {
        bail!("no subtitle cues found (use an .srt or .vtt file)");
    }
    Ok(out)
}

pub fn lang_name(code: &str) -> Option<&'static str> {
    Some(match code.to_ascii_lowercase().as_str() {
        "en" | "eng" => "English",
        "hi" | "hin" => "Hindi",
        "es" | "spa" => "Spanish",
        "fr" | "fra" | "fre" => "French",
        "de" | "deu" | "ger" => "German",
        "it" | "ita" => "Italian",
        "pt" | "por" => "Portuguese",
        "ru" | "rus" => "Russian",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "zh" | "zho" | "chi" => "Chinese",
        "ar" | "ara" => "Arabic",
        "ta" | "tam" => "Tamil",
        "te" | "tel" => "Telugu",
        "bn" | "ben" => "Bengali",
        "mr" | "mar" => "Marathi",
        "ur" | "urd" => "Urdu",
        _ => return None,
    })
}

/// Clean text so it is safe inside a quoted HLS attribute and a UI label.
pub fn clean_label(s: &str) -> String {
    let s: String = s
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    s.trim().chars().take(60).collect()
}

/// Human label for a track: its title, else the language name, else "Track N".
pub fn track_label(title: Option<&str>, lang: Option<&str>, index: usize) -> String {
    let title = title.map(clean_label).filter(|t| !t.is_empty());
    if let Some(t) = title {
        return t;
    }
    let lang = lang
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("und"));
    match lang {
        Some(l) => lang_name(l)
            .map(String::from)
            .unwrap_or_else(|| clean_label(&l.to_ascii_uppercase())),
        None => format!("Track {}", index + 1),
    }
}

pub fn is_valid_sub_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 12 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn new_sub_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 3];
    rand::thread_rng().fill_bytes(&mut b);
    format!("u{}", hex::encode(b))
}

/// Download a text file, refusing anything larger than `MAX_BYTES`.
pub async fn fetch_text(client: &reqwest::Client, url: &Url) -> Result<String> {
    let resp = client
        .get(url.clone())
        .send()
        .await
        .context("could not connect")?;
    if !resp.status().is_success() {
        bail!("server answered {}", resp.status());
    }
    if resp.content_length().is_some_and(|l| l > MAX_BYTES as u64) {
        bail!("subtitle file is too large (limit 1 MB)");
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.context("download interrupted")?);
        if buf.len() > MAX_BYTES {
            bail!("subtitle file is too large (limit 1 MB)");
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_becomes_vtt() {
        let srt = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\nHello, world\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,250\r\nBye\r\n";
        let vtt = to_vtt(srt).unwrap();
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:03.000"));
        assert!(vtt.contains("Hello, world"), "commas in text stay");
        assert!(!vtt.contains('\r'));
    }

    #[test]
    fn vtt_passes_through() {
        let v = "WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n";
        assert_eq!(to_vtt(v).unwrap(), v);
    }

    #[test]
    fn rejects_non_subtitles() {
        assert!(to_vtt("just some text\nnothing else").is_err());
        assert!(to_vtt("").is_err());
    }

    #[test]
    fn labels() {
        assert_eq!(
            track_label(Some("Director's cut"), Some("eng"), 0),
            "Director's cut"
        );
        assert_eq!(track_label(None, Some("eng"), 0), "English");
        assert_eq!(track_label(None, Some("xyz"), 0), "XYZ");
        assert_eq!(track_label(None, Some("und"), 2), "Track 3");
        assert_eq!(track_label(Some("  "), None, 0), "Track 1");
        assert_eq!(track_label(Some("a\"b\n"), None, 0), "a'b");
        assert_eq!(track_label(Some(&"x".repeat(200)), None, 0).len(), 60);
    }

    #[test]
    fn sub_ids() {
        assert!(is_valid_sub_id(&new_sub_id()));
        assert!(is_valid_sub_id("s0"));
        assert!(!is_valid_sub_id(""));
        assert!(!is_valid_sub_id("../x"));
        assert!(!is_valid_sub_id("A"));
        assert!(!is_valid_sub_id("abcdefghijklm"));
    }
}
