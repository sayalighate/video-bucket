# Video Bucket

A personal, Netflix-style video server written in Rust. Anyone can browse and play. Only the admin can upload or delete.

- **Streaming:** every upload becomes HLS (6 s segments). The browser player (hls.js) switches quality on its own.
- **Player:** resumes where you left off (remembered in the browser for 24 hours), playback speed 0.5x to 2x, audio track switching for files with several audio tracks, subtitles (embedded text tracks are extracted automatically, admins can add `.srt` or `.vtt`), and keyboard shortcuts.
- **Library:** search, sort, grid or list view, a personal "My List", and a "Continue watching" row.
- **Uploads over JSON-RPC:** direct links, Google Drive links, and torrents (magnet or `.torrent` URL).
- **Disk guard:** uploads are refused when they would not fit, downloads stop if the disk fills, and the admin panel shows a warning when space runs low.
- **One binary:** the web UI is embedded. Metadata is plain JSON files, so there is no database.

## Run

```
cargo build --release
./target/release/video-bucket hash-password     # prints an argon2 hash for VB_ADMIN_HASH
VB_ADMIN_HASH='...' ./target/release/video-bucket
```

The admin password can be changed from the admin panel. The new hash is saved to `VB_DATA_DIR/admin.hash` and overrides `VB_ADMIN_HASH`; delete that file to go back to the value in the environment.

Needs `ffmpeg` and `ffprobe` on the path (or set `VB_FFMPEG` and `VB_FFPROBE`).

| Variable | Default | Meaning |
|---|---|---|
| `VB_ADMIN_HASH` | required | Argon2 hash of the admin password |
| `VB_BIND` | `127.0.0.1:8095` | Listen address |
| `VB_DATA_DIR` | `data` | Videos and temporary downloads |
| `VB_RESERVE_GB` | `2` | Free space that must always remain |
| `VB_WARN_PERCENT` | `10` | Warn when free space is below this percent |
| `VB_TRANSCODE` | `auto` | `auto` remuxes H.264/AAC files and encodes the rest. `ladder` always builds 1080/720/480/360p |
| `VB_MAX_HEIGHT` | `1080` | Tallest rendition produced when encoding |
| `VB_SESSION_HOURS` | `24` | Admin session lifetime |

## RPC

`POST /rpc` with JSON-RPC 2.0. Admin methods need `Authorization: Bearer <token>` from `auth.login`.

| Method | Access | Params |
|---|---|---|
| `auth.login` | public | `password` |
| `auth.check`, `videos.list`, `videos.get` | public | `id` for `videos.get` |
| `auth.logout`, `storage.status`, `jobs.list` | admin | |
| `auth.change_password` | admin | `current`, `new` (8 to 256 characters). Signs out other sessions. |
| `jobs.get`, `videos.delete` | admin | `id` |
| `jobs.clear_finished` | admin | |
| `videos.add_subtitle` | admin | `id`, `label?`, `lang?`, and either `url` or `content` (SRT or VTT text, max 1 MB) |
| `videos.remove_subtitle` | admin | `id`, `sub_id` |
| `upload.from_url` | admin | `url`, `title?` |
| `upload.from_gdrive` | admin | `url` (file shared as "anyone with the link"), `title?` |
| `upload.from_torrent` | admin | `url` (magnet or `.torrent` link), `title?` |

Upload methods return `{job_id, warning}`. Poll `jobs.get` for state (`queued`, `downloading`, `processing`, `done`, `failed`) and progress.

```
curl -s localhost:8095/rpc -d '{"jsonrpc":"2.0","id":1,"method":"auth.login","params":{"password":"..."}}'
curl -s localhost:8095/rpc -H 'authorization: Bearer TOKEN' \
  -d '{"jsonrpc":"2.0","id":2,"method":"upload.from_url","params":{"url":"https://host/movie.mp4"}}'
```

Error codes: `-32001` unauthorized, `-32002` not enough disk space, `-32003` too many login attempts, `-32004` not found.

## Develop

```
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the same checks on every push. `scripts/remote-test.ps1` builds and tests on the server when no local toolchain is available.

## Deploy

See `deploy/`: a systemd user unit, a Caddy snippet that mounts the app at `/video-bucket/`, `install-caddy.sh` to apply it safely (backup, validate, reload, roll back on failure), and an example env file.

## Server status page

A second binary, `server-status`, serves a status page for the machine it runs on. It reads `/proc` directly (no extra services), keeps the last hour of samples in memory, lists the sites found in the Caddyfile with an up/down check, and shows Docker containers, top processes and listening ports after an admin sign-in.

- Public: CPU, memory, swap, disk, load, network, one-hour charts, and which sites are up.
- Signed in: upstream ports, container CPU and memory, processes, listening ports.
- Configuration: see `deploy/status.env.example` (`SS_ADMIN_HASH` is required).
- Routing: `deploy/install-shell-route.sh` puts the page at `/` and moves the existing web terminal to `/shell/`.