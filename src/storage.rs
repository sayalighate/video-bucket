//! Disk space checks used before and during uploads.
use serde::Serialize;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DiskInfo {
    pub total: u64,
    pub free: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    /// Free space is below the warning percentage.
    Low,
    /// Free space is below the reserve; uploads are refused.
    Critical,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("not enough disk space: need {} but only {} free", fmt_bytes(*.needed), fmt_bytes(*.free))]
pub struct SpaceError {
    pub needed: u64,
    pub free: u64,
}

pub fn disk_info(path: &Path) -> io::Result<DiskInfo> {
    Ok(DiskInfo {
        total: fs4::total_space(path)?,
        free: fs4::available_space(path)?,
    })
}

pub fn assess(d: &DiskInfo, warn_percent: f64, reserve: u64) -> Level {
    if d.free < reserve {
        return Level::Critical;
    }
    let pct = if d.total == 0 {
        0.0
    } else {
        d.free as f64 / d.total as f64 * 100.0
    };
    if pct < warn_percent {
        Level::Low
    } else {
        Level::Ok
    }
}

/// Space an upload of `incoming` bytes needs: the download plus the HLS output
/// (at most about the same size), on top of the reserve that must stay free.
pub fn required_for(incoming: u64, reserve: u64) -> u64 {
    incoming.saturating_mul(2).saturating_add(reserve)
}

pub fn check_upload(free: u64, incoming: Option<u64>, reserve: u64) -> Result<(), SpaceError> {
    let needed = required_for(incoming.unwrap_or(0), reserve);
    if free < needed {
        Err(SpaceError { needed, free })
    } else {
        Ok(())
    }
}

pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn levels() {
        let d = |free| DiskInfo {
            total: 100 * GB,
            free,
        };
        assert_eq!(assess(&d(50 * GB), 10.0, 2 * GB), Level::Ok);
        assert_eq!(assess(&d(9 * GB), 10.0, 2 * GB), Level::Low);
        assert_eq!(assess(&d(GB), 10.0, 2 * GB), Level::Critical);
        assert_eq!(assess(&DiskInfo { total: 0, free: 0 }, 10.0, 0), Level::Low);
    }

    #[test]
    fn upload_fit() {
        assert!(check_upload(10 * GB, Some(3 * GB), 2 * GB).is_ok()); // needs 8
        let e = check_upload(7 * GB, Some(3 * GB), 2 * GB).unwrap_err();
        assert_eq!(
            e,
            SpaceError {
                needed: 8 * GB,
                free: 7 * GB
            }
        );
        assert!(check_upload(3 * GB, None, 2 * GB).is_ok());
        assert!(check_upload(GB, None, 2 * GB).is_err());
        assert!(check_upload(u64::MAX, Some(u64::MAX), 1).is_ok());
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(3 * GB), "3.0 GB");
    }

    #[test]
    fn real_disk_is_readable() {
        let d = disk_info(Path::new(".")).unwrap();
        assert!(d.total > 0 && d.free <= d.total);
    }
}
