//! 首次运行落盘的默认配置模板（全部带注释，便于手改；红线 10）。

pub const DEFAULT_CONFIG_TOML: &str = r#"# Asmoday configuration (TOML).
# Written on first start; edit here or through Settings in the web UI.

[server]
# Listen address. Default "127.0.0.1": loopback only, reachable from this machine.
# "0.0.0.0", "::" and "auto" all mean all interfaces: the server binds a
# dual-stack socket (IPv4 + IPv6) when the environment supports it and falls
# back to IPv4-only "0.0.0.0" when IPv6 is unavailable (e.g. Docker's default
# bridge network). "auto" is kept as a legacy alias for the same behaviour.
# A concrete address binds only that address (e.g. "::1" for IPv6 loopback).
# When exposing it to the internet, put a reverse proxy (Caddy/Nginx) in front.
# CLI -H / env ASMODAY_HOST take precedence.
host = "127.0.0.1"
# Listen port. CLI -p / env ASMODAY_PORT take precedence.
port = 4242

[server.ssl]
# Built-in HTTPS: when enabled the server listens with TLS using the PEM
# certificate chain (cert_path) and PEM private key (key_path) below.
# No ACME: obtain the certificate yourself. Relative paths resolve against
# the program directory. Changes require a restart.
enabled = false
cert_path = ""
key_path = ""

[server.proxy]
# Trust X-Forwarded-* headers. Only enable behind a proxy you control: anyone
# who can reach the port could otherwise forge their source IP and bypass bans.
trust_proxy_headers = false
# CIDRs allowed to send those headers. Never use 0.0.0.0/0.
trusted_ips = ["127.0.0.1", "::1"]
# Sub-path deployment prefix, e.g. "/asmoday". Empty for root.
base_url = ""

[server.limits]
# Top-level entries per batch operation (copy / move / delete). 0 = unlimited.
# This counts selected entries, not files inside them.
batch_max_items = 100
# Total bytes per copy or cross-device move, in MiB. 0 = unlimited.
batch_max_bytes_mb = 2048

[auth]
# Local username/password login. Cannot be disabled together with proxy_trust.
# Forgot the password? Use --reset-password on the command line.
local_enabled = true

[auth.proxy_trust]
enabled = false
user_header = "Remote-User"

# Mount points. `name` is optional: when omitted it is derived from the last
# path segment. Set it only when two mounts would otherwise look the same.
# Duplicate paths are rejected; nested mounts are allowed and warn on startup.
# [[system.mounts]]
# path = "D:/Media"
# readonly = false

# Follow symlinks that point outside a mount point. Traversal stays on the link
# path; writes never follow the final segment.
# [system]
# follow_symlinks = true

# Media library symlink policy: "off" ignores symlinks entirely; "local" follows
# only those whose target lives on a local filesystem, skipping rclone / NFS /
# SMB / sshfs mounts. Within one library a real file is indexed once: links
# pointing back into the library are skipped (the real location is scanned
# anyway); links to content outside the library are indexed at the link path.
# File manager browsing is unaffected and always follows `follow_symlinks` above.
# media_symlink_scope = "local"

# External services proxied by the built-in gateway.
# [[services]]
# id = "grafana"
# name = "Dashboard"
# icon = "chart"
# type = "external"
# target_url = "http://192.168.1.50:3000"
# strip_prefix = true
# rewrite_html = false

# Hotlink protection for public shares: a request whose Referer host is not in
# this list gets 403. Requests without a Referer are allowed.
# [shares]
# referer_allowlist = ["example.com", "cdn.example.org"]

[media]
# Thumbnail cache ceiling (MiB) and idle retention (days). A unit is touched on
# every hit; the least recently used ones are evicted once it has been idle for
# `thumb_cache_max_age_days`, or when the cache exceeds the ceiling.
thumb_cache_max_size_mb = 1024
thumb_cache_max_age_days = 90
# External media tool path; empty = auto-detect on PATH.
# Accepts a binary or its folder.
ffmpeg_path = ""
# Per-file upload limit (MiB). 0 = only limited by disk space.
upload_max_size_mb = 0
# Legacy one-time seed for chunked uploads (MiB; 0 = single PUT). The live
# value lives in the database -- edit it in Settings -> Media from now on.
upload_chunk_size_mb = 10
# Legacy one-time seed for automatic retries of a failed chunk (0 = none).
# The live value lives in the database (Settings -> Media).
upload_retry_count = 5
# Media index background scan interval (seconds). It only stats directory mtimes
# and rewrites the directories that changed; this is also how long an external
# file copy can take to show up (unless you hit Rescan). 0 = disable;
# any value between 1 and 29 is rejected (minimum 30).
index_scan_interval_secs = 300
# Thumbnail pre-generation. Right after a scan the server renders a small batch
# so the next browse hits the disk cache instead of re-reading the source file
# over the network. `thumb_preheat_days` limits it to the last N days (0 = all)
# and applies to the manual run from Settings too. `thumb_preheat_per_scan` is
# that per-scan batch (0 = off); the manual run ignores it and walks the window.
thumb_preheat_days = 365
thumb_preheat_per_scan = 200

# aria2-compatible download engine. Any aria2 client (AriaNg, Aria2 Explorer,
# motrix ...) can connect to http://<host>:<port>/jsonrpc with the RPC secret.
# The secret lives in the database: view, copy or rotate it on the downloads page
# (Settings -> RPC access). It is generated automatically, never hand-edited.
# [download]
# enable = true
# Deprecated (v4.9.36): only imported once when the database has no secret yet.
# rpc_secret = ""
# Parallel connections per download (1-32).
# segments = 8
# Max concurrent active downloads.
# max_concurrent = 5
# Allowed target directories for RPC dir/out. Deprecated since v4.9.37: the
# downloads page owns this now (mount point + optional subfolder, applied
# immediately, stored in the database). When the database has no value yet,
# entries that map to a mount point are imported once as a seed.
# roots = []
# BitTorrent: magnet links, .torrent uploads, DHT + PEX + LSD. Set false to
# advertise HTTP-only (addTorrent / magnet are rejected, clients hide BT UI).
# enable_bt = true
# Incoming peer port range. Both 0 = no inbound listener (outbound only).
# bt_listen_port_min = 6881
# bt_listen_port_max = 6999
# Tracker-only mode without DHT.
# bt_disable_dht = false
# Additional trackers appended to every new torrent's announce list (same idea
# as aria2's bt-tracker). Deprecated since v4.9.39: the download engine page
# owns this list now (applies immediately to new downloads, stored in the
# database). When the database has no value yet, this list is imported once.
# bt_trackers = []

[log]
# debug | info | warn | error | off
console_level = "info"
file_level = "debug"
api_level = "info"
# text | json
format = "text"

# Terminal PTY overrides. Both empty = auto-detect (pwsh then powershell on
# Windows; $SHELL, zsh, bash, sh elsewhere).
# [terminal]
# shell = ""
# args = []
# idle_kill_seconds = 180
# max_sessions = 10
"#;
