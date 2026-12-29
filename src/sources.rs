//! Upload sources: direct links, Google Drive links, and streaming downloads.
use crate::storage;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use url::Url;

pub fn parse_http_url(s: &str) -> Result<Url> {
    let u = Url::parse(s.trim()).map_err(|_| anyhow!("not a valid URL"))?;
    match u.scheme() {
        "http" | "https" if u.host_str().is_some() => Ok(u),
        _ => bail!("only http and https links are supported"),
    }
}

/// Extract the file id from the common Google Drive link shapes.
pub fn gdrive_file_id(link: &str) -> Option<String> {
    let u = Url::parse(link.trim()).ok()?;
    let host = u.host_str()?;
    if host != "drive.google.com" && host != "docs.google.com" && host != "drive.usercontent.google.com" {
        return None;
    }
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let segs: Vec<&str> = u.path_segments()?.collect();
    if let Some(i) = segs.iter().position(|s| *s == "d") {
        if let Some(id) = segs.get(i + 1).filter(|s| valid(s)) {
            return Some(id.to_string());
        }
    }
    u.query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.into_owned())
        .filter(|v| valid(v))
}

pub fn gdrive_direct_url(id: &str) -> String {
    format!("https://drive.usercontent.google.com/download?id={id}&export=download&confirm=t")
}

pub fn is_magnet(s: &str) -> bool {
    s.trim().starts_with("magnet:?") && s.contains("xt=urn:btih:")
}

/// Keep only safe filename characters.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_string();
    let cleaned: String = cleaned.chars().take(120).collect();
    if cleaned.is_empty() {
        "video".into()
    } else {
        cleaned
    }
}

pub fn filename_from(content_disposition: Option<&str>, url: &Url) -> String {
    if let Some(cd) = content_disposition {
        // filename*=UTF-8''name.mp4 wins over filename="name.mp4"
        for part in cd.split(';').map(str::trim) {
            if let Some(v) = part.strip_prefix("filename*=") {
                let v = v.split("''").last().unwrap_or(v);
                let decoded = Url::parse(&format!("http://x/{v}"))
                    .ok()
                    .map(|u| percent_decode(u.path().trim_start_matches('/')))
                    .unwrap_or_else(|| v.to_string());
                return sanitize_filename(&decoded);
            }
        }
        for part in cd.split(';').map(str::trim) {
            if let Some(v) = part.strip_prefix("filename=") {
                return sanitize_filename(v.trim_matches('"'));
            }
        }
    }
    let last = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    sanitize_filename(&percent_decode(last))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(Ok(v)) = s.get(i + 1..i + 3).map(|h| u8::from_str_radix(h, 16)) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn title_from_filename(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let t = stem.replace(['_', '.'], " ");
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        "Untitled".into()
    } else {
        t
    }
}

const RECHECK_EVERY: u64 = 32 * 1024 * 1024;

/// Stream `url` into `dir`, refusing up front or aborting midway when space runs out.
/// `progress` receives (bytes_done, total_if_known).
pub async fn download(
    client: &reqwest::Client,
    url: &Url,
    dir: &Path,
    reserve: u64,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf> {
    let resp = client
        .get(url.clone())
        .send()
        .await
        .context("could not connect")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("server answered {status}");
    }
    let headers = resp.headers();
    let ctype = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ctype.starts_with("text/html") {
        bail!("link returned a web page, not a video (is it public and a direct file link?)");
    }
    let cd = headers
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let total = resp.content_length();
    let free = storage::disk_info(dir).context("cannot read disk space")?.free;
    storage::check_upload(free, total, reserve)?;

    let name = filename_from(cd.as_deref(), url);
    let path = dir.join(&name);
    let mut file = tokio::fs::File::create(&path).await?;
    let mut done = 0u64;
    let mut next_check = RECHECK_EVERY;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("download interrupted")?;
        file.write_all(&chunk).await?;
        done += chunk.len() as u64;
        progress(done, total);
        if done >= next_check {
            next_check += RECHECK_EVERY;
            let free = storage::disk_info(dir)?.free;
            if free < reserve {
                bail!(
                    "disk is nearly full ({} free), download stopped",
                    storage::fmt_bytes(free)
                );
            }
        }
    }
    file.flush().await?;
    if done == 0 {
        bail!("downloaded file is empty");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_urls() {
        assert!(parse_http_url("https://a.com/x.mp4").is_ok());
        assert!(parse_http_url("  http://a.com/x ").is_ok());
        assert!(parse_http_url("ftp://a.com/x").is_err());
        assert!(parse_http_url("file:///etc/passwd").is_err());
        assert!(parse_http_url("javascript:alert(1)").is_err());
        assert!(parse_http_url("nonsense").is_err());
    }

    #[test]
    fn gdrive_ids() {
        let id = Some("1AbC_d-EfG".to_string());
        assert_eq!(
            gdrive_file_id("https://drive.google.com/file/d/1AbC_d-EfG/view?usp=sharing"),
            id
        );
        assert_eq!(gdrive_file_id("https://drive.google.com/open?id=1AbC_d-EfG"), id);
        assert_eq!(
            gdrive_file_id("https://drive.google.com/uc?export=download&id=1AbC_d-EfG"),
            id
        );
        assert_eq!(
            gdrive_file_id("https://drive.google.com/u/0/file/d/1AbC_d-EfG/preview"),
            id
        );
        assert_eq!(gdrive_file_id("https://evil.com/file/d/1AbC_d-EfG/view"), None);
        assert_eq!(gdrive_file_id("https://drive.google.com/drive/folders/"), None);
        assert_eq!(gdrive_file_id("https://drive.google.com/open?id=a%26b"), None);
        assert_eq!(gdrive_file_id("not a url"), None);
    }

    #[test]
    fn gdrive_url_shape() {
        let u = gdrive_direct_url("XYZ");
        assert!(u.starts_with("https://drive.usercontent.google.com/download?id=XYZ"));
    }

    #[test]
    fn magnets() {
        assert!(is_magnet("magnet:?xt=urn:btih:abcdef&dn=x"));
        assert!(!is_magnet("magnet:?dn=x"));
        assert!(!is_magnet("http://a.com"));
    }

    #[test]
    fn filenames() {
        let s = sanitize_filename("../../etc/passwd");
        assert!(!s.contains('/') && !s.starts_with('.'));
        assert_eq!(sanitize_filename("My Movie (2020).mp4"), "My Movie (2020).mp4");
        assert_eq!(sanitize_filename("a\\b:c*d.mkv"), "a_b_c_d.mkv");
        assert_eq!(sanitize_filename("..."), "video");
        assert_eq!(sanitize_filename(&"x".repeat(500)).len(), 120);
    }

    #[test]
    fn filename_from_headers_and_url() {
        let u = Url::parse("https://a.com/path/some%20clip.mp4?x=1").unwrap();
        assert_eq!(filename_from(None, &u), "some clip.mp4");
        assert_eq!(
            filename_from(Some("attachment; filename=\"a b.mkv\""), &u),
            "a b.mkv"
        );
        assert_eq!(
            filename_from(Some("attachment; filename*=UTF-8''na%20me.mp4"), &u),
            "na me.mp4"
        );
        assert_eq!(
            filename_from(None, &Url::parse("https://a.com/").unwrap()),
            "video"
        );
    }

    #[test]
    fn titles() {
        assert_eq!(
            title_from_filename("My_Cool.Movie.2020.mp4"),
            "My Cool Movie 2020"
        );
        assert_eq!(title_from_filename(""), "Untitled");
    }

    #[test]
    fn percent_decoding_edges() {
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%41"), "A");
    }
}
