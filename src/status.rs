//! Server metrics from `/proc`, hosted-site discovery from the Caddyfile, and Docker container info.
//! Everything that parses text is a pure function so it can be tested with fixtures.
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

/// One sample every `sample_secs` (10 s by default), so 360 samples cover an hour.
pub const HISTORY_LEN: usize = 360;
const PAGE_SIZE: u64 = 4096;

/* ---------- configuration ---------- */

#[derive(Clone, Debug)]
pub struct StatusConfig {
    pub bind: String,
    pub admin_hash: String,
    pub caddyfile: PathBuf,
    /// Mount points shown in the disk card.
    pub disks: Vec<PathBuf>,
    pub sample_secs: u64,
    pub session_ttl_secs: u64,
}

impl StatusConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let admin_hash = match get("SS_ADMIN_HASH") {
            Some(h) if !h.trim().is_empty() => h.trim().to_string(),
            _ => bail!("SS_ADMIN_HASH is required (create one with `video-bucket hash-password`)"),
        };
        let sample_secs = match get("SS_SAMPLE_SECS") {
            Some(v) => v.trim().parse::<u64>().ok().filter(|n| (1..=300).contains(n)),
            None => Some(10),
        };
        let Some(sample_secs) = sample_secs else {
            bail!("SS_SAMPLE_SECS must be a whole number from 1 to 300");
        };
        let disks: Vec<PathBuf> = get("SS_DISKS")
            .unwrap_or_else(|| "/".into())
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        Ok(StatusConfig {
            bind: get("SS_BIND").unwrap_or_else(|| "127.0.0.1:8097".into()),
            admin_hash,
            caddyfile: PathBuf::from(get("SS_CADDYFILE").unwrap_or_else(|| "/etc/caddy/Caddyfile".into())),
            disks,
            sample_secs,
            session_ttl_secs: 12 * 3600,
        })
    }
}

/* ---------- /proc parsers ---------- */

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

impl MemInfo {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }
    pub fn swap_used(&self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }
}

fn kb_field(s: &str, key: &str) -> Option<u64> {
    s.lines().find_map(|l| {
        let rest = l.strip_prefix(key)?.strip_prefix(':')?;
        rest.split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|kb| kb * 1024)
    })
}

pub fn parse_meminfo(s: &str) -> MemInfo {
    let total = kb_field(s, "MemTotal").unwrap_or(0);
    let available = kb_field(s, "MemAvailable").unwrap_or_else(|| {
        // Very old kernels have no MemAvailable.
        kb_field(s, "MemFree").unwrap_or(0)
            + kb_field(s, "Buffers").unwrap_or(0)
            + kb_field(s, "Cached").unwrap_or(0)
    });
    MemInfo {
        total,
        available: available.min(total),
        swap_total: kb_field(s, "SwapTotal").unwrap_or(0),
        swap_free: kb_field(s, "SwapFree").unwrap_or(0),
    }
}

pub fn parse_loadavg(s: &str) -> Option<[f64; 3]> {
    let mut it = s.split_whitespace().map(|x| x.parse::<f64>());
    Some([it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?])
}

pub fn parse_uptime(s: &str) -> Option<f64> {
    s.split_whitespace().next()?.parse().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

/// Parse the aggregate `cpu` line of `/proc/stat`.
pub fn parse_cpu_times(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let n: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
    if n.len() < 4 {
        return None;
    }
    let idle = n[3] + n.get(4).copied().unwrap_or(0); // idle + iowait
    let total: u64 = n.iter().take(8).sum();
    Some(CpuTimes {
        busy: total.saturating_sub(idle),
        total,
    })
}

pub fn cpu_percent(prev: CpuTimes, now: CpuTimes) -> f64 {
    let dt = now.total.saturating_sub(prev.total);
    if dt == 0 {
        return 0.0;
    }
    (now.busy.saturating_sub(prev.busy) as f64 / dt as f64 * 100.0).clamp(0.0, 100.0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetTotals {
    pub rx: u64,
    pub tx: u64,
}

/// Sum of bytes over real interfaces. Loopback and container bridges are skipped.
pub fn parse_net_dev(s: &str) -> NetTotals {
    let mut t = NetTotals::default();
    for line in s.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name == "lo" || name.starts_with("docker") || name.starts_with("br-") || name.starts_with("veth") {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if f.len() >= 9 {
            t.rx += f[0];
            t.tx += f[8];
        }
    }
    t
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ListenPort {
    pub port: u16,
    /// Bound to loopback only, so not reachable from outside the machine.
    pub local_only: bool,
}

/// Listening sockets from `/proc/net/tcp` or `/proc/net/tcp6`.
pub fn parse_listen_ports(table: &str) -> Vec<ListenPort> {
    let mut m: BTreeMap<u16, bool> = BTreeMap::new();
    for line in table.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[3] != "0A" {
            continue;
        }
        let Some((addr, port)) = f[1].rsplit_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port, 16) else {
            continue;
        };
        let local = addr == "0100007F" || addr == "00000000000000000000000001000000";
        m.entry(port).and_modify(|l| *l = *l && local).or_insert(local);
    }
    m.into_iter()
        .map(|(port, local_only)| ListenPort { port, local_only })
        .collect()
}

pub fn parse_passwd(s: &str) -> HashMap<u32, String> {
    s.lines()
        .filter_map(|l| {
            let mut p = l.split(':');
            let name = p.next()?;
            let uid = p.nth(1)?.parse().ok()?;
            Some((uid, name.to_string()))
        })
        .collect()
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub user: String,
    pub rss_bytes: u64,
}

/// The `n` processes using the most resident memory.
pub fn top_processes(n: usize) -> Vec<ProcInfo> {
    let users = parse_passwd(&std::fs::read_to_string("/etc/passwd").unwrap_or_default());
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let base = e.path();
        let Ok(statm) = std::fs::read_to_string(base.join("statm")) else {
            continue;
        };
        let Some(pages) = statm
            .split_whitespace()
            .nth(1)
            .and_then(|x| x.parse::<u64>().ok())
        else {
            continue;
        };
        if pages == 0 {
            continue; // kernel threads
        }
        let name = std::fs::read_to_string(base.join("comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        #[cfg(unix)]
        let uid = {
            use std::os::unix::fs::MetadataExt;
            e.metadata().map(|m| m.uid()).unwrap_or(u32::MAX)
        };
        #[cfg(not(unix))]
        let uid = u32::MAX;
        let user = users.get(&uid).cloned().unwrap_or_else(|| uid.to_string());
        out.push(ProcInfo {
            pid,
            name,
            user,
            rss_bytes: pages * PAGE_SIZE,
        });
    }
    out.sort_by(|a, b| b.rss_bytes.cmp(&a.rss_bytes).then(a.pid.cmp(&b.pid)));
    out.truncate(n);
    out
}

/* ---------- sampling ---------- */

/// Raw text of the `/proc` files one sample needs.
#[derive(Clone, Debug, Default)]
pub struct RawReadings {
    pub meminfo: String,
    pub loadavg: String,
    pub uptime: String,
    pub stat: String,
    pub net_dev: String,
}

impl RawReadings {
    pub fn read() -> std::io::Result<Self> {
        let r = |p: &str| std::fs::read_to_string(p);
        Ok(RawReadings {
            meminfo: r("/proc/meminfo")?,
            loadavg: r("/proc/loadavg")?,
            uptime: r("/proc/uptime")?,
            stat: r("/proc/stat")?,
            net_dev: r("/proc/net/dev")?,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Latest {
    pub at: u64,
    pub uptime_secs: f64,
    pub load: [f64; 3],
    pub cpu_percent: f64,
    pub mem_total: u64,
    pub mem_used: u64,
    pub mem_available: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_total: u64,
    pub tx_total: u64,
}

/// One point of the history charts.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Sample {
    pub t: u64,
    pub cpu: f64,
    pub mem: f64,
    pub swap: f64,
    pub load1: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
}

pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64 * 100.0
    }
}

#[derive(Default)]
pub struct Sampler {
    prev_cpu: Option<CpuTimes>,
    prev_net: Option<(NetTotals, u64)>,
    pub history: VecDeque<Sample>,
    pub latest: Option<Latest>,
}

impl Sampler {
    /// Add one reading taken at `now` (unix seconds). Rates need a previous reading, so the first is 0.
    pub fn ingest(&mut self, raw: &RawReadings, now: u64) -> Result<()> {
        let mem = parse_meminfo(&raw.meminfo);
        let load = parse_loadavg(&raw.loadavg).unwrap_or_default();
        let uptime = parse_uptime(&raw.uptime).unwrap_or(0.0);
        let Some(cpu_now) = parse_cpu_times(&raw.stat) else {
            bail!("could not read /proc/stat")
        };
        let net = parse_net_dev(&raw.net_dev);

        let cpu = self.prev_cpu.map(|p| cpu_percent(p, cpu_now)).unwrap_or(0.0);
        let (rx_bps, tx_bps) = match self.prev_net {
            Some((p, t)) if now > t => {
                let dt = (now - t) as f64;
                (
                    net.rx.saturating_sub(p.rx) as f64 / dt,
                    net.tx.saturating_sub(p.tx) as f64 / dt,
                )
            }
            _ => (0.0, 0.0),
        };
        self.prev_cpu = Some(cpu_now);
        self.prev_net = Some((net, now));

        self.history.push_back(Sample {
            t: now,
            cpu,
            mem: percent(mem.used(), mem.total),
            swap: percent(mem.swap_used(), mem.swap_total),
            load1: load[0],
            rx_bps,
            tx_bps,
        });
        while self.history.len() > HISTORY_LEN {
            self.history.pop_front();
        }
        self.latest = Some(Latest {
            at: now,
            uptime_secs: uptime,
            load,
            cpu_percent: cpu,
            mem_total: mem.total,
            mem_used: mem.used(),
            mem_available: mem.available,
            swap_total: mem.swap_total,
            swap_used: mem.swap_used(),
            rx_bps,
            tx_bps,
            rx_total: net.rx,
            tx_total: net.tx,
        });
        Ok(())
    }
}

/* ---------- Docker ---------- */

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Container {
    pub name: String,
    pub image: String,
    pub status: String,
    pub ports: String,
    pub cpu_percent: Option<f64>,
    pub mem_bytes: Option<u64>,
}

pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let factor: f64 = match unit.trim() {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0f64.powi(4),
        _ => return None,
    };
    Some((n * factor) as u64)
}

pub fn parse_docker_ps(out: &str) -> Vec<Container> {
    out.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| {
            let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
            Container {
                name: text("Names"),
                image: text("Image"),
                status: text("Status"),
                ports: text("Ports"),
                cpu_percent: None,
                mem_bytes: None,
            }
        })
        .collect()
}

/// name -> (cpu percent, memory bytes)
pub fn parse_docker_stats(out: &str) -> HashMap<String, (f64, u64)> {
    out.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let name = v["Name"].as_str()?.to_string();
            let cpu = v["CPUPerc"].as_str()?.trim_end_matches('%').parse::<f64>().ok()?;
            let mem = parse_size(v["MemUsage"].as_str()?.split('/').next()?)?;
            Some((name, (cpu, mem)))
        })
        .collect()
}

/// Host ports a container publishes, from docker's `Ports` column.
pub fn published_ports(ports: &str) -> Vec<u16> {
    ports
        .split(',')
        .filter_map(|p| {
            let (left, _) = p.split_once("->")?;
            left.rsplit_once(':')?.1.trim().parse().ok()
        })
        .collect()
}

async fn run_docker(args: &[&str], limit: Duration) -> Option<String> {
    let mut cmd = tokio::process::Command::new("docker");
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(limit, cmd.output()).await.ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Running containers with live CPU and memory. Empty when Docker is missing or not allowed.
pub async fn docker_containers() -> Vec<Container> {
    let fmt = "{{json .}}";
    let (ps, stats) = tokio::join!(
        run_docker(&["ps", "--format", fmt], Duration::from_secs(5)),
        run_docker(
            &["stats", "--no-stream", "--format", fmt],
            Duration::from_secs(12)
        ),
    );
    let mut list = parse_docker_ps(&ps.unwrap_or_default());
    let stats = parse_docker_stats(&stats.unwrap_or_default());
    for c in &mut list {
        if let Some((cpu, mem)) = stats.get(&c.name) {
            c.cpu_percent = Some(*cpu);
            c.mem_bytes = Some(*mem);
        }
    }
    list
}

/* ---------- hosted sites (from the Caddyfile) ---------- */

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RouteKind {
    Proxy,
    Files,
    Redirect,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Route {
    pub path: String,
    pub kind: RouteKind,
    /// Upstream `host:port` for proxies.
    pub target: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Site {
    pub address: String,
    pub routes: Vec<Route>,
}

enum Ctx {
    Site,
    Handle(usize),
    Other,
}

fn normalize_path(p: &str) -> String {
    if p == "*" {
        return "/".into();
    }
    p.trim_end_matches('*').to_string()
}

fn normalize_target(t: &str) -> String {
    t.trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .to_string()
}

/// A forgiving line-based reader for the Caddyfile subset we use: site blocks containing
/// `handle`/`handle_path` blocks with `reverse_proxy`, `file_server` or `redir`.
pub fn parse_caddyfile(src: &str) -> Vec<Site> {
    let mut sites: Vec<Site> = Vec::new();
    let mut stack: Vec<Ctx> = Vec::new();

    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "}" {
            stack.pop();
            continue;
        }
        let opens = line.ends_with('{');
        let head = if opens {
            line[..line.len() - 1].trim()
        } else {
            line
        };
        let mut words = head.split_whitespace();
        let word = words.next().unwrap_or("");

        if stack.is_empty() {
            if opens {
                if head.is_empty() {
                    stack.push(Ctx::Other); // global options block
                } else {
                    sites.push(Site {
                        address: head.to_string(),
                        routes: Vec::new(),
                    });
                    stack.push(Ctx::Site);
                }
            }
            continue;
        }
        if !matches!(stack[0], Ctx::Site) {
            if opens {
                stack.push(Ctx::Other);
            }
            continue;
        }
        let site = sites.last_mut().expect("a site is open");

        match word {
            "handle" | "handle_path" => {
                let path = words.next().map(normalize_path).unwrap_or_else(|| "/".into());
                if opens {
                    site.routes.push(Route {
                        path,
                        kind: RouteKind::Redirect,
                        target: None,
                    });
                    stack.push(Ctx::Handle(site.routes.len() - 1));
                }
            }
            "reverse_proxy" | "file_server" | "redir" => {
                let idx =
                    match stack
                        .iter()
                        .rev()
                        .find_map(|c| if let Ctx::Handle(i) = c { Some(*i) } else { None })
                    {
                        Some(i) => i,
                        None => {
                            // Directive directly inside the site block applies to every path.
                            site.routes.push(Route {
                                path: "/".into(),
                                kind: RouteKind::Redirect,
                                target: None,
                            });
                            site.routes.len() - 1
                        }
                    };
                let r = &mut site.routes[idx];
                match word {
                    "reverse_proxy" => {
                        r.kind = RouteKind::Proxy;
                        r.target = words.next().map(normalize_target);
                    }
                    "file_server" => r.kind = RouteKind::Files,
                    _ => {} // redir keeps the default kind
                }
                if opens {
                    stack.push(Ctx::Other);
                }
            }
            _ => {
                if opens {
                    stack.push(Ctx::Other);
                }
            }
        }
    }
    // Redirect-only routes (like /video-bucket -> /video-bucket/) are housekeeping, not sites.
    for s in &mut sites {
        s.routes.retain(|r| r.kind != RouteKind::Redirect);
    }
    sites
}

/// `host:port` of a proxy target, when it has a TCP port.
pub fn target_port(target: &str) -> Option<u16> {
    target.rsplit_once(':')?.1.parse().ok()
}

/// True when something accepts TCP connections at `target`.
pub async fn tcp_up(target: &str) -> bool {
    if target_port(target).is_none() {
        return false;
    }
    matches!(
        tokio::time::timeout(Duration::from_millis(600), tokio::net::TcpStream::connect(target)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
pub(crate) mod fixtures {
    pub const MEMINFO: &str = "MemTotal:         974848 kB\nMemFree:           70000 kB\nMemAvailable:     520000 kB\nBuffers:           30000 kB\nCached:           400000 kB\nSwapTotal:       2097148 kB\nSwapFree:        1048574 kB\n";
    pub const LOADAVG: &str = "0.52 0.41 0.30 2/412 12345\n";
    pub const UPTIME: &str = "1814400.55 3000000.12\n";
    pub const STAT_A: &str = "cpu  1000 0 500 8000 500 0 0 0 0 0\ncpu0 500 0 250 4000 250 0 0 0 0 0\n";
    pub const STAT_B: &str = "cpu  1300 0 600 8100 600 0 0 0 0 0\ncpu0 650 0 300 4050 300 0 0 0 0 0\n";
    pub const NET_A: &str = "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 999999 100 0 0 0 0 0 0 999999 100 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0\ndocker0: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n";
    pub const NET_B: &str = "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 1999999 100 0 0 0 0 0 0 1999999 100 0 0 0 0 0 0\n  eth0: 11000 10 0 0 0 0 0 0 7000 20 0 0 0 0 0 0\n";
    pub fn raw_a() -> super::RawReadings {
        super::RawReadings {
            meminfo: MEMINFO.into(),
            loadavg: LOADAVG.into(),
            uptime: UPTIME.into(),
            stat: STAT_A.into(),
            net_dev: NET_A.into(),
        }
    }
    pub fn raw_b() -> super::RawReadings {
        super::RawReadings {
            stat: STAT_B.into(),
            net_dev: NET_B.into(),
            ..raw_a()
        }
    }
    pub const CADDYFILE: &str = r#"
# comment
:80 {
	root * /usr/share/caddy
	file_server
}
v1nay.duckdns.org {
      handle /call {
            redir * /call/ permanent
      }
      handle_path /call/* {
            reverse_proxy 127.0.0.1:8096
      }
      handle /cockpit* {
            reverse_proxy 127.0.0.1:9090
      }
	handle_path /video-bucket/* {
		reverse_proxy 127.0.0.1:8095 {
			flush_interval -1
		}
	}
      handle {
            reverse_proxy 127.0.0.1:8080
      }
}

v1nay-mcp.duckdns.org {
      reverse_proxy 127.0.0.1:8000
}

v1nay-n8n.duckdns.org {
	reverse_proxy http://localhost:5678
}
"#;
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn meminfo() {
        let m = parse_meminfo(MEMINFO);
        assert_eq!(m.total, 974848 * 1024);
        assert_eq!(m.available, 520000 * 1024);
        assert_eq!(m.used(), (974848 - 520000) * 1024);
        assert_eq!(m.swap_used(), (2097148 - 1048574) * 1024);
        let old = parse_meminfo("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 50 kB\n");
        assert_eq!(old.available, 200 * 1024);
        assert_eq!(parse_meminfo(""), MemInfo::default());
    }

    #[test]
    fn load_and_uptime() {
        assert_eq!(parse_loadavg(LOADAVG), Some([0.52, 0.41, 0.30]));
        assert_eq!(parse_loadavg("junk"), None);
        assert_eq!(parse_uptime(UPTIME), Some(1814400.55));
        assert_eq!(parse_uptime(""), None);
    }

    #[test]
    fn cpu_usage_between_two_readings() {
        let a = parse_cpu_times(STAT_A).unwrap();
        let b = parse_cpu_times(STAT_B).unwrap();
        assert_eq!(
            a,
            CpuTimes {
                busy: 1500,
                total: 10000
            }
        );
        // busy grew by 400 while the total grew by 600.
        assert_eq!(
            b,
            CpuTimes {
                busy: 1900,
                total: 10600
            }
        );
        let p = cpu_percent(a, b);
        assert!((p - 400.0 / 600.0 * 100.0).abs() < 1e-9, "{p}");
        assert_eq!(cpu_percent(a, a), 0.0);
        assert_eq!(parse_cpu_times("nothing"), None);
        assert_eq!(parse_cpu_times("cpu 1 2"), None);
    }

    #[test]
    fn network_skips_loopback_and_bridges() {
        assert_eq!(parse_net_dev(NET_A), NetTotals { rx: 1000, tx: 2000 });
        assert_eq!(parse_net_dev(""), NetTotals::default());
    }

    #[test]
    fn listening_ports() {
        let v4 = "  sl  local_address rem_address   st tx_queue\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000\n   1: 00000000:0050 00000000:0000 0A 00000000:00000000\n   2: 0100007F:C350 0100007F:1F90 01 00000000:00000000\n   3: 0100007F:0050 00000000:0000 0A 00000000:00000000\n";
        let v6 = "  sl  local_address rem_address   st\n   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A\n   1: 00000000000000000000000001000000:0BB8 00000000000000000000000000000000:0000 0A\n";
        let mut all = parse_listen_ports(v4);
        all.extend(parse_listen_ports(v6));
        assert_eq!(
            all,
            vec![
                ListenPort {
                    port: 80,
                    local_only: false
                },
                ListenPort {
                    port: 8080,
                    local_only: true
                },
                ListenPort {
                    port: 22,
                    local_only: false
                },
                ListenPort {
                    port: 3000,
                    local_only: true
                },
            ]
        );
    }

    #[test]
    fn passwd() {
        let m = parse_passwd(
            "root:x:0:0:root:/root:/bin/bash\nvinay:x:1002:1002::/home/vinay:/bin/bash\nbad line\n",
        );
        assert_eq!(m.get(&0).map(String::as_str), Some("root"));
        assert_eq!(m.get(&1002).map(String::as_str), Some("vinay"));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn real_process_listing_works() {
        if !std::path::Path::new("/proc/self/statm").exists() {
            return; // not Linux
        }
        let top = top_processes(5);
        assert!(!top.is_empty() && top.len() <= 5);
        assert!(top.windows(2).all(|w| w[0].rss_bytes >= w[1].rss_bytes));
    }

    #[test]
    fn sampler_computes_rates_and_caps_history() {
        let mut s = Sampler::default();
        s.ingest(&raw_a(), 1000).unwrap();
        let first = s.latest.clone().unwrap();
        assert_eq!((first.cpu_percent, first.rx_bps, first.tx_bps), (0.0, 0.0, 0.0));
        s.ingest(&raw_b(), 1010).unwrap();
        let l = s.latest.clone().unwrap();
        assert!((l.cpu_percent - 400.0 / 600.0 * 100.0).abs() < 1e-9);
        assert_eq!(l.rx_bps, 1000.0); // 10000 bytes in 10 s
        assert_eq!(l.tx_bps, 500.0);
        assert_eq!(l.mem_used, (974848 - 520000) * 1024);
        assert_eq!(l.uptime_secs, 1814400.55);
        assert_eq!(s.history.len(), 2);
        for i in 0..(HISTORY_LEN as u64 + 20) {
            s.ingest(&raw_b(), 2000 + i).unwrap();
        }
        assert_eq!(s.history.len(), HISTORY_LEN);
        assert!(s.ingest(&RawReadings::default(), 5000).is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512B"), Some(512));
        assert_eq!(parse_size("1.5KiB"), Some(1536));
        assert_eq!(parse_size("100MiB"), Some(100 * 1024 * 1024));
        assert_eq!(parse_size("2GB"), Some(2_000_000_000));
        assert_eq!(parse_size("12.5kB"), Some(12_500));
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size("12"), None);
    }

    #[test]
    fn docker_output() {
        let ps = "{\"Names\":\"voice-city\",\"Image\":\"voice-city:latest\",\"Status\":\"Up 2 days\",\"Ports\":\"127.0.0.1:8091->8080/tcp\"}\n{\"Names\":\"n8n\",\"Image\":\"n8nio/n8n\",\"Status\":\"Up 3 days\",\"Ports\":\"0.0.0.0:5678->5678/tcp, [::]:5678->5678/tcp\"}\nnot json\n";
        let list = parse_docker_ps(ps);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "voice-city");
        assert_eq!(published_ports(&list[0].ports), [8091]);
        assert_eq!(published_ports(&list[1].ports), [5678, 5678]);
        assert!(published_ports("8080/tcp").is_empty());
        let stats = "{\"Name\":\"voice-city\",\"CPUPerc\":\"1.50%\",\"MemUsage\":\"85.2MiB / 952MiB\"}\n";
        let m = parse_docker_stats(stats);
        let (cpu, mem) = m["voice-city"];
        assert_eq!(cpu, 1.5);
        assert_eq!(mem, (85.2 * 1024.0 * 1024.0) as u64);
        assert!(parse_docker_stats("garbage").is_empty());
    }

    #[test]
    fn caddyfile_sites_and_routes() {
        let sites = parse_caddyfile(CADDYFILE);
        let addrs: Vec<&str> = sites.iter().map(|s| s.address.as_str()).collect();
        assert_eq!(
            addrs,
            [
                ":80",
                "v1nay.duckdns.org",
                "v1nay-mcp.duckdns.org",
                "v1nay-n8n.duckdns.org"
            ]
        );

        assert_eq!(
            sites[0].routes,
            [Route {
                path: "/".into(),
                kind: RouteKind::Files,
                target: None
            }]
        );

        let main: Vec<(&str, Option<&str>)> = sites[1]
            .routes
            .iter()
            .map(|r| (r.path.as_str(), r.target.as_deref()))
            .collect();
        assert_eq!(
            main,
            [
                ("/call/", Some("127.0.0.1:8096")),
                ("/cockpit", Some("127.0.0.1:9090")),
                ("/video-bucket/", Some("127.0.0.1:8095")),
                ("/", Some("127.0.0.1:8080")),
            ],
            "the /call redirect is dropped and options blocks do not confuse the parser"
        );
        assert_eq!(sites[2].routes[0].target.as_deref(), Some("127.0.0.1:8000"));
        assert_eq!(
            sites[3].routes[0].target.as_deref(),
            Some("localhost:5678"),
            "scheme is stripped"
        );
    }

    #[test]
    fn caddyfile_global_options_and_garbage() {
        let src = "{\n\temail me@example.com\n}\nexample.com {\n\treverse_proxy 127.0.0.1:1\n}\n";
        let sites = parse_caddyfile(src);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].address, "example.com");
        assert!(parse_caddyfile("").is_empty());
        assert!(parse_caddyfile("}\n}\n").is_empty());
    }

    #[test]
    fn ports_from_targets() {
        assert_eq!(target_port("127.0.0.1:8095"), Some(8095));
        assert_eq!(target_port("localhost"), None);
        assert_eq!(target_port("unix//run/x.sock"), None);
    }

    #[tokio::test]
    async fn tcp_probe() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        assert!(tcp_up(&addr.to_string()).await);
        drop(l);
        assert!(!tcp_up(&addr.to_string()).await);
        assert!(!tcp_up("no-port").await);
    }

    #[test]
    fn config() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string())
        };
        assert!(StatusConfig::from_lookup(get(&[])).is_err());
        let c = StatusConfig::from_lookup(get(&[("SS_ADMIN_HASH", "x")])).unwrap();
        assert_eq!(c.bind, "127.0.0.1:8097");
        assert_eq!(c.sample_secs, 10);
        assert_eq!(c.disks, [PathBuf::from("/")]);
        let c = StatusConfig::from_lookup(get(&[
            ("SS_ADMIN_HASH", "x"),
            ("SS_DISKS", "/, /data"),
            ("SS_SAMPLE_SECS", "5"),
        ]))
        .unwrap();
        assert_eq!(c.disks, [PathBuf::from("/"), PathBuf::from("/data")]);
        assert_eq!(c.sample_secs, 5);
        assert!(StatusConfig::from_lookup(get(&[("SS_ADMIN_HASH", "x"), ("SS_SAMPLE_SECS", "0")])).is_err());
    }
}
