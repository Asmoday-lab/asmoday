//! 配置系统：TOML 强类型解析、默认配置生成、校验与落盘。
//!
//! 红线约束：
//! - 格式固定为 TOML，不提供 YAML 入口；
//! - 不存在“关闭认证”的配置开关，且禁止把本地登录与代理信任同时关掉。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// 默认配置文件名（相对二进制所在目录）。
pub const CONFIG_FILENAME: &str = "config.toml";
/// 默认监听端口。
pub const DEFAULT_PORT: u16 = 4242;
/// 环境变量覆盖配置路径（设计文档 5.3）。
pub const ENV_CONFIG_PATH: &str = "ASMODAY_CONFIG_PATH";
/// 分块上传默认参数（`[media]` 种子值与数据库首次导入共用，对齐 FileBrowser 10 MiB / 5 次）
pub const DEFAULT_UPLOAD_CHUNK_SIZE_MB: u64 = 10;
pub const DEFAULT_UPLOAD_RETRY_COUNT: u64 = 5;
/// 单个分片自动重试上限：防止误填把失败任务无限拖住
pub const MAX_UPLOAD_RETRY_COUNT: u64 = 20;

/// 首次运行时落盘的默认配置：全部带注释，端口 4242，无挂载点、无外部服务。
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

// ---------------------------------------------------------------------------
// 类型定义
// ---------------------------------------------------------------------------

/// 根配置结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Config {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub system: SystemConfig,
    pub services: Vec<ServiceConfig>,
    /// 分享 / 图床防盗链（设计文档 3.1）
    pub shares: SharesConfig,
    /// 媒体缓存策略（设计文档 3.4 / 4.2）
    pub media: MediaConfig,
    /// aria2 兼容下载引擎（设计文档 3.10，v4.9.26）
    pub download: DownloadConfig,
    /// 日志分级与多输出（设计文档 3.7）
    pub log: LogConfig,
    /// 终端 PTY 拉起覆盖（设计文档 3.3.5）
    pub terminal: TerminalConfig,
}

/// `[terminal]`：PTY 拉起覆盖（设计文档 3.3.5）。
///
/// 两项都缺省时走自动探测；`shell` 非空则优先于 `$SHELL` 与平台探测；
/// `args` 非空则**完全替换**内置启动参数（`-l` / `-NoExit` 等一律不再追加），
/// 供 `["-c", "tmux new -A -s asmoday"]` 这类自定义接入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    /// 覆盖自动探测的 shell（绝对路径或 PATH 内可执行名；空 = 自动探测）
    pub shell: String,
    /// 覆盖默认启动参数（空 = 用内置参数）
    pub args: Vec<String>,
    /// 断线后 PTY 保活秒数（默认 180）。手机切网 / 锁屏回来不该直接丢 shell，
    /// 低功耗设备又不能让僵尸终端常驻，所以做成可调。
    pub idle_kill_seconds: u64,
    /// 单用户并发 PTY 上限（默认 10）
    pub max_sessions: usize,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            shell: String::new(),
            args: Vec::new(),
            idle_kill_seconds: 180,
            max_sessions: 10,
        }
    }
}

/// 危险配置自检结果（设置页警告条 / 启动日志共用）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SafetyIssue {
    /// `warn` 或 `error`
    pub level: &'static str,
    /// 前端 i18n key：`settings.safety.<code>`
    pub code: &'static str,
}

/// `[media]`：缩略图缓存的容量与**闲置**过期策略 + 外部媒体工具位置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    /// 缓存总容量上限（MiB）
    pub thumb_cache_max_size_mb: u64,
    /// 缓存单元最长闲置天数（mtime = 最后访问时间，命中即续期；不是「生成后固定过期」）
    pub thumb_cache_max_age_days: u64,
    /// 预生成缩略图的时间窗（天）。0 = 不限，只处理最近这么多天的图片
    #[serde(default = "default_preheat_days")]
    pub thumb_preheat_days: u64,
    /// 每轮索引扫描后自动预生成多少张（0 = 关闭自动预生成）
    #[serde(default = "default_preheat_per_scan")]
    pub thumb_preheat_per_scan: usize,
    /// 外部媒体工具路径：填了就用填的（可执行文件或安装目录），留空则从系统
    /// `PATH` 自动探测（可用 `ASMODAY_FFMPEG_PATH` 覆盖）。
    pub ffmpeg_path: String,
    /// 单文件上传上限（MiB）。0 = 不限制，仅受磁盘空间约束（设计文档 3.2.3）
    pub upload_max_size_mb: u64,
    /// 分块上传片大小（MiB），0 = 关闭分块（设计文档 3.2.3.1）。
    ///
    /// 仅作一次性种子：权威值在数据库 `settings.upload_settings`，设置页
    /// 「媒体」可改；库里已有值后这里不再生效（与下载 RPC 密钥同一模型）。
    pub upload_chunk_size_mb: u64,
    /// 分片失败自动重试次数（0 = 不重试）。同上：数据库权威，这里仅一次性种子。
    pub upload_retry_count: u64,
    /// 媒体索引后台轮询间隔（秒）。0 = 关闭后台扫描（退回「请求时自己核对」）。
    ///
    /// 后台每轮只读目录 mtime 并比对索引里的戳，变化的目录才重写；这条链路
    /// 决定「外部新增的文件多久能被看到」（v4.8.0）。
    pub index_scan_interval_secs: u64,
}

/// 预生成只看最近一年：更早的照片很少翻，先把近期内容做成秒开
fn default_preheat_days() -> u64 {
    365
}

/// 每轮索引后补 200 张：既不长时间占带宽，又能在几轮内把常用区补完
fn default_preheat_per_scan() -> usize {
    200
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            thumb_cache_max_size_mb: 1024,
            thumb_cache_max_age_days: 90,
            thumb_preheat_days: default_preheat_days(),
            thumb_preheat_per_scan: default_preheat_per_scan(),
            ffmpeg_path: String::new(),
            upload_max_size_mb: 0,
            upload_chunk_size_mb: DEFAULT_UPLOAD_CHUNK_SIZE_MB,
            upload_retry_count: DEFAULT_UPLOAD_RETRY_COUNT,
            index_scan_interval_secs: 300,
        }
    }
}

impl MediaConfig {
    /// 换算成字节，供淘汰逻辑使用
    pub fn limit_bytes(&self) -> u64 {
        self.thumb_cache_max_size_mb.saturating_mul(1024 * 1024)
    }

    /// 换算成秒，供闲置过期逻辑使用
    pub fn max_age_secs(&self) -> u64 {
        self.thumb_cache_max_age_days.saturating_mul(24 * 60 * 60)
    }
}

/// `[download]`：aria2 兼容下载引擎（设计文档 3.10，v4.9.26）。
///
/// 任何 aria2 客户端（AriaNg / Aria2 Explorer / motrix…）连
/// `http://<host>:<port>/jsonrpc` + RPC 密钥即用。密钥存在数据库
/// （`settings`，v4.9.36）：自动生成，只在前端下载页可见，刷新也在那里。
///
/// 落盘安全（v4.9.37）：RPC 的 `dir` / `out` 只允许落在「允许的保存目录」内——
/// 那是「挂载点 id + 相对子路径」白名单，存在数据库（`settings.download_roots`）、
/// 可在下载页热改、立即生效；本段的 `roots` 已废弃，只在库里还没有值时当一次性种子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadConfig {
    /// 关掉后 `/jsonrpc` 不注册，引擎不启动
    pub enable: bool,
    /// **已废弃（v4.9.36）**：只在数据库里还没有密钥时当作一次性种子导入，
    /// 之后一律以数据库为准。保留字段只为兼容存量 `config.toml`
    /// （`deny_unknown_fields` 会让删掉字段的旧配置直接解析失败）。
    pub rpc_secret: String,
    /// 每任务最大连接数（1-32，默认 8）
    pub segments: usize,
    /// 全局并发下载上限（默认 5，对齐 aria2 max-concurrent-downloads）
    pub max_concurrent: usize,
    /// **已废弃（v4.9.37）**：下载目录改存 `settings.download_roots`（挂载点子路径，
    /// 前端可改、立即生效）。这里只在库里还没有值时当一次性种子：能映射到挂载点的
    /// 绝对路径导入为子路径，映射不上的 WARN 丢弃。保留字段只为兼容存量
    /// `config.toml`（`deny_unknown_fields` 会让删掉字段的旧配置解析失败）。
    pub roots: Vec<String>,
    /// 启用 BitTorrent（magnet / .torrent / DHT / PEX）。关掉后 RPC 不声明
    /// `BitTorrent` 能力，`addUri` 的 magnet 与 `addTorrent` 直接报错。
    pub enable_bt: bool,
    /// 入站 peer 监听端口下界（0 = 让系统随机分配）
    pub bt_listen_port_min: u16,
    /// 入站 peer 监听端口上界（与下界相同 = 只试这一个端口）
    pub bt_listen_port_max: u16,
    /// 只走 tracker、不跑 DHT（隐私 / 内网环境）
    pub bt_disable_dht: bool,
    /// **已废弃（v4.9.39）**：Tracker 列表改存 `settings.download_trackers`
    /// （下载引擎页可改、立即对新任务生效）。这里只在库里还没有值时当一次性种子。
    /// 保留字段只为兼容存量 `config.toml`（`deny_unknown_fields` 会让删掉字段的
    /// 旧配置解析失败）。
    #[serde(default)]
    pub bt_trackers: Vec<String>,
}

impl DownloadConfig {
    /// 监听端口区间；上下界都是 0 时返回 None（不监听入站，仅出站连接）。
    pub fn bt_port_range(&self) -> Option<std::ops::Range<u16>> {
        let min = self.bt_listen_port_min;
        let max = self.bt_listen_port_max.max(min);
        if min == 0 && max == 0 {
            return None;
        }
        Some(min..max.saturating_add(1))
    }
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            enable: true,
            rpc_secret: String::new(),
            segments: 8,
            max_concurrent: 5,
            roots: Vec::new(),
            enable_bt: true,
            bt_listen_port_min: 6881,
            bt_listen_port_max: 6999,
            bt_disable_dht: false,
            bt_trackers: Vec::new(),
        }
    }
}

/// `[log]`：日志分级与多输出策略（设计文档 3.7）。
///
/// 策略一句话：**默认生产级克制，排障时分级开启，结构化可选**——
/// 控制台默认只出 INFO+，文件默认记 DEBUG，API 访问日志走独立级别闸门，
/// 最详尽的调试信息（源码位置）只有 DEBUG 级别才附带。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogConfig {
    /// 控制台最低级别：debug | info | warn | error | off（默认 info）
    pub console_level: String,
    /// 主文件最低级别（data/logs/asmoday.log，默认 debug）
    pub file_level: String,
    /// HTTP 访问日志独立级别（方法/路径/状态码/耗时，不含请求体；off 关闭；默认 info）
    pub api_level: String,
    /// 输出格式：text（人读，默认）| json（机器解析，每行一个对象）
    pub format: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            console_level: "info".to_string(),
            file_level: "debug".to_string(),
            api_level: "info".to_string(),
            format: "text".to_string(),
        }
    }
}

/// `[shares]`：公开分享直链的防盗链白名单（主机名后缀匹配）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SharesConfig {
    /// 空 = 不校验；非空时带 Referer 的请求其主机必须命中白名单
    pub referer_allowlist: Vec<String>,
}

/// `[server]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// 监听地址（IPv4/IPv6 字面量，或 `auto`）。默认 "127.0.0.1"（只监听回环，v4.9.42）：
    /// 首启不该把一个没设密码的服务暴露到局域网；要局域网访问显式改 "0.0.0.0" / "::"。
    ///
    /// 通配写法 `0.0.0.0` / `::` / `auto` 语义相同：先试 `::` 双栈（`IPV6_V6ONLY=0`，
    /// 一次覆盖 IPv4 与 IPv6），环境给不了 IPv6（Docker 默认 bridge 等）再退 `0.0.0.0`；
    /// 只有「协议族不可用」才降级。`auto` 为历史写法，保留兼容。
    pub host: String,
    pub port: u16,
    pub ssl: SslConfig,
    pub proxy: ProxyConfig,
    /// 批量文件操作上限（设计文档 1.3 第 7 条，可用 `0` 关闭）
    pub limits: LimitsConfig,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: DEFAULT_PORT,
            ssl: SslConfig::default(),
            proxy: ProxyConfig::default(),
            limits: LimitsConfig::default(),
        }
    }
}

/// `[server.limits]`：批量 copy / move / delete 的规模闸门。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    /// 单次操作的顶层条目数上限，0 = 不限
    pub batch_max_items: usize,
    /// 单次复制 / 跨盘移动的总字节上限（MiB），0 = 不限
    pub batch_max_bytes_mb: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            batch_max_items: 100,
            batch_max_bytes_mb: 2048,
        }
    }
}

/// `[server.ssl]`：内置 HTTPS。`enabled` 时用下面两个 PEM 文件直接提供 TLS 监听；
/// 不内置 ACME。证书路径支持相对路径（按程序目录解析）。改动需重启进程才生效。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SslConfig {
    pub enabled: bool,
    pub cert_path: String,
    pub key_path: String,
}

/// `[server.proxy]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub trust_proxy_headers: bool,
    pub trusted_ips: Vec<String>,
    pub base_url: String,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            // 默认不信任转发头：信任的代价是同网段任意主机可伪造来源 IP。
            // 需要反代时用户在配置里显式打开，并自行收紧 trusted_ips。
            trust_proxy_headers: false,
            trusted_ips: vec!["127.0.0.1".to_string(), "::1".to_string()],
            base_url: String::new(),
        }
    }
}

/// `[auth]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    pub local_enabled: bool,
    pub proxy_trust: ProxyTrustConfig,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            local_enabled: true,
            proxy_trust: ProxyTrustConfig::default(),
        }
    }
}

/// `[auth.proxy_trust]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyTrustConfig {
    pub enabled: bool,
    pub user_header: String,
    /// 只有来自这些地址的请求才采信 `user_header`（设计文档 3.1.8）
    /// 留空 = 拒绝启用 proxy_trust（启动时打 ERROR 并强制关闭）
    pub trusted_ips: Vec<String>,
    /// 是否跳过 2FA：默认仍要求 2FA，开启后启动日志必须打 WARN
    pub skip_2fa: bool,
}

impl Default for ProxyTrustConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            user_header: "Remote-User".to_string(),
            trusted_ips: vec!["127.0.0.1".to_string()],
            skip_2fa: false,
        }
    }
}

/// 媒体库跟随软链接的口径（`[system].media_symlink_scope`）。
///
/// 与 [`SystemConfig::follow_symlinks`] 是**两件事**：那个开关管的是「用户点开
/// 一条路径时允许读到哪里」，文件管理沿用它的放宽语义（含远程）；媒体库是主动
/// 遍历，跟随远程会把整棵网络树拖进索引，所以这里单独设一道闸。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MediaSymlinkScope {
    /// 完全忽略软链接（v2026.12.03 之前的行为）
    Off,
    /// 只跟随目标在本机文件系统上的软链接（默认）
    ///
    /// rclone / NFS / SMB / sshfs / WebDAV 这类挂载会被跳过；判定逻辑见
    /// [`crate::core::fs_kind`]。远程目录请直接配成挂载点，而不是靠链接拖进来。
    #[default]
    Local,
}

/// `[system]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SystemConfig {
    pub mounts: Vec<MountConfig>,
    /// 软链接目标逃出挂载点时是否继续跟随（FileBrowser 行为，设计文档 3.2.7）。
    ///
    /// `true`（默认）：挂载点内的软链接可以点进去浏览/读写，寻址始终以链接路径
    /// 为前缀；直接传入挂载点外的绝对路径依旧拒绝，边界只对「链接解析」放行。
    /// `false`：维持旧边界 —— 逃出即按断链处理（列表标灰、接口 403）。
    #[serde(default = "default_true")]
    pub follow_symlinks: bool,
    /// 媒体库是否跟随软链接：`off` 完全忽略，`local`（默认）只跟随目标在本机
    /// 文件系统上的链接。
    ///
    /// 不影响文件管理 —— 那里始终按 `follow_symlinks` 的口径，远程链接照样能点。
    ///
    /// 注意两件事：① 目标在**同一挂载点内**时读取不受影响；目标逃出挂载点时，
    /// 读取仍受 `follow_symlinks` 约束（默认 `true` 才打得开）。② 同一座库里一份
    /// 内容只出现一次：链接目标本来就在媒体根之内时不从链接位置收（真实位置自己
    /// 会被扫到）；目标在库外才按链接位置收录，同一份库外内容经多条链接进来也只
    /// 收一条。
    #[serde(default)]
    pub media_symlink_scope: MediaSymlinkScope,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            mounts: Vec::new(),
            follow_symlinks: true,
            media_symlink_scope: MediaSymlinkScope::Local,
        }
    }
}

/// `[[system.mounts]]`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountConfig {
    /// 展示名。**可省略**：缺省时由路径末段派生（`path_guard::load`），
    /// 只有「末段不足以区分」（如 `D:/Media/电影` 与 `E:/Media/电影`）时才需要手填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: String,
    /// 只读挂载点：后端拦截一切写操作，前端置灰全部变更入口（设计文档 3.2.6）
    #[serde(default)]
    pub readonly: bool,
}

/// `[[services]]`：外部聚合服务卡片 + 内置反代目标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub id: String,
    pub name: String,
    /// 前端内联 SVG 图标名（不联网取图）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// 服务类型，目前仅 `external`（反代透传）。
    #[serde(rename = "type")]
    pub kind: String,
    pub target_url: String,
    #[serde(default = "default_true")]
    pub strip_prefix: bool,
    #[serde(default)]
    pub rewrite_html: bool,
    /// 是否忽略目标站点证书错误（自签名内网服务）。
    #[serde(default)]
    pub insecure_skip_verify: bool,
    /// 反代时注入的请求头，如 { "X-WEBAUTH-USER" = "admin" }
    #[serde(default)]
    pub inject_headers: BTreeMap<String, String>,
}

fn default_true() -> bool {
    true
}

/// 挂载路径的归一化键：分隔符统一 + 去掉尾部斜杠。
///
/// Windows 文件系统大小写不敏感，`C:/Media` 与 `c:/media` 是同一个目录；
/// Unix 上 `/mnt/A` 和 `/mnt/a` 是两个目录，不能一并小写。
fn normalize_mount_path(raw: &str) -> String {
    let unified = raw.trim().replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    let base = if trimmed.is_empty() { "/" } else { trimmed };
    if cfg!(windows) {
        base.to_lowercase()
    } else {
        base.to_string()
    }
}

// ---------------------------------------------------------------------------
// 加载 / 保存 / 校验
// ---------------------------------------------------------------------------

/// 配置路径解析：环境变量优先，否则落到二进制目录下的 config.toml。
/// 运行时根目录：二进制所在目录。
///
/// 配置、数据库、日志、缩略图缓存都默认放这里，避免从工程根启动时把
/// `config.toml` / `data/` 写进仓库。取不到 exe 路径时退回进程 cwd。
pub fn runtime_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .filter(|dir| dir.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn resolve_path() -> PathBuf {
    match std::env::var(ENV_CONFIG_PATH) {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw),
        _ => runtime_dir().join(CONFIG_FILENAME),
    }
}

/// 读取配置；文件不存在时先写入带注释的默认配置，再解析。
///
/// 返回 `(config, created)`，`created` 表示本次是否新建了默认配置文件。
pub async fn load_or_create(path: &Path) -> Result<(Config, bool), String> {
    let mut created = false;

    if !path.exists() {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建配置目录 {} 失败: {e}", parent.display()))?;
        }
        tokio::fs::write(path, DEFAULT_CONFIG_TOML)
            .await
            .map_err(|e| format!("写入默认配置 {} 失败: {e}", path.display()))?;
        created = true;
    }

    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("读取配置 {} 失败: {e}", path.display()))?;

    let config: Config =
        toml::from_str(&raw).map_err(|e| format!("解析配置 {} 失败: {e}", path.display()))?;

    config.validate()?;
    Ok((config, created))
}

// ---------------------------------------------------------------------------
// 保留注释的序列化（红线 10：配置文件是给人看的）
//
// 思路：先把新配置序列化成一份「纯净文档」，再按字段粒度合并进现有文档的
// `toml_edit::DocumentMut` —— 只替换 `Item` 的值，`Key`/`Table` 上挂着的
// 注释（decor）、空行、键序全部原样保留；新增的段追加在末尾。
//
// 中间层为什么也用 toml_edit 而不是 toml::Value：`toml::map::Map` 是
// BTreeMap，过一道就会把 `[[services]]` 里的字段按字母序重排，
// 用户看到的顺序就和自己写的不一样了。
// ---------------------------------------------------------------------------

/// 允许在文档里「整体消失」的路径。
///
/// 只有表数组与纯表能缺席（解析时 `#[serde(default)]` 会补成空），
/// **标量数组不能**：`trusted_ips = []` 与「没有这个键」语义完全不同
/// （后者回到默认白名单，前者是真空白名单）。
const OMITTABLE_PATHS: &[&str] = &[
    "system",
    "system.mounts",
    "services",
    "services.inject_headers",
];

fn is_omittable(path: &str) -> bool {
    OMITTABLE_PATHS.contains(&path)
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

/// 值为空，且该路径允许缺席 → 文档里不该留下 `x = []` / `[x]` 这种噪声。
///
/// 另外还有一类「与默认值相同的标量」：写与不写解析结果完全一样，
/// 留在文档里只会让每次保存都多出一行（`follow_symlinks = true`），
/// 所以同样按可省略处理。**不等于默认值时必须写**，否则用户改的设置会丢。
fn is_omittable_item(path: &str, item: &toml_edit::Item) -> bool {
    if is_default_scalar(path, item) {
        return true;
    }
    if !is_omittable(path) {
        return false;
    }
    is_empty_item(item)
}

/// 该路径的标量值是否正好等于默认值（只有这类才能整条省略）。
fn is_default_scalar(path: &str, item: &toml_edit::Item) -> bool {
    match path {
        // `SystemConfig::default().follow_symlinks == true`
        "system.follow_symlinks" => {
            matches!(item, toml_edit::Item::Value(toml_edit::Value::Boolean(v)) if *v.value())
        }
        // `SystemConfig::default().media_symlink_scope == Local`
        "system.media_symlink_scope" => {
            matches!(item, toml_edit::Item::Value(toml_edit::Value::String(s)) if s.value() == "local")
        }
        _ => false,
    }
}

/// 插入新表前把「可省略的空键 / 默认值键」摘掉。
///
/// 不摘的话第一次保存会留下 `[system]/mounts = []`，第二次保存又把它当空段删掉，
/// 两次结果不一致（不幂等）。
fn prune_omittable(table: &mut toml_edit::Table, prefix: &str) {
    let drop_keys: Vec<String> = table
        .iter()
        .filter(|(key, item)| is_omittable_item(&join_path(prefix, key), item))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in drop_keys {
        table.remove(&key);
    }
}

/// 这个 Item 在「写不写都一样」的意义上是不是空的。
fn is_empty_item(item: &toml_edit::Item) -> bool {
    match item {
        toml_edit::Item::Value(toml_edit::Value::Array(array)) => array.is_empty(),
        toml_edit::Item::ArrayOfTables(tables) => tables.is_empty(),
        toml_edit::Item::Table(table) => table.is_empty(),
        _ => false,
    }
}

/// 表里每一项都「可省略且为空」→ 整张表不必出现在文档里。
fn table_fully_omittable(path: &str, table: &toml_edit::Table) -> bool {
    !table.is_empty()
        && table
            .iter()
            .all(|(key, item)| is_omittable_item(&join_path(path, key), item))
}

/// 把数组摊成单行（`["a", "b"]`）。
///
/// 序列化产物里数组可能是 `[\n    "a",\n]` 的多行形式，直接 clone 会把用户
/// 原本单行的 `trusted_ips = [...]` 撑成好几行——值没变，格式却被改动了。
fn inline_array(array: &mut toml_edit::Array) {
    array.set_trailing_comma(false);
    array.set_trailing("");
    for (index, value) in array.iter_mut().enumerate() {
        value
            .decor_mut()
            .set_prefix(if index == 0 { "" } else { " " });
        value.decor_mut().set_suffix("");
    }
}

/// 递归摊平整份文档里的数组（含表内、表数组内）。
fn inline_all(table: &mut toml_edit::Table) {
    use toml_edit::{Item, Value};
    for (_, item) in table.iter_mut() {
        match item {
            Item::Value(Value::Array(array)) => inline_array(array),
            Item::Table(sub) => inline_all(sub),
            Item::ArrayOfTables(tables) => {
                for entry in tables.iter_mut() {
                    inline_all(entry);
                }
            }
            _ => {}
        }
    }
}

/// 把 `source` 合并进 `target`，返回「target 是否已变空」。
fn merge_table(target: &mut toml_edit::Table, source: &toml_edit::Table, prefix: &str) -> bool {
    use toml_edit::Item;

    // 1) 清掉「新配置里没有的键」与「应缺席的空键」。
    //    Config 是 deny_unknown_fields，所以前者只可能是用户从源码模式删掉的段。
    let drop_keys: Vec<String> = target
        .iter()
        .filter(|(key, _)| {
            let path = join_path(prefix, key);
            match source.get(key) {
                None => true,
                Some(item) => is_omittable_item(&path, item),
            }
        })
        .map(|(key, _)| key.to_string())
        .collect();
    for key in drop_keys {
        target.remove(&key);
    }

    // 2) 逐字段写入：已有表递归下去（保住表内的注释），缺的键补上。
    for (key, source_item) in source.iter() {
        let path = join_path(prefix, key);
        if is_omittable_item(&path, source_item) {
            continue;
        }

        if !target.contains_key(key) {
            // 整张表都是「可省略的空值」（如 `[system]` 下只有一个空 mounts）时
            // 不要写进文档：否则第一次保存留下 `[system]/mounts = []`，
            // 第二次保存又把它当空段删掉，两次结果不一致（不幂等）。
            if let Some(table) = source_item.as_table() {
                if table_fully_omittable(&path, table) {
                    continue;
                }
                let mut pruned = table.clone();
                prune_omittable(&mut pruned, &path);
                target.insert(key, toml_edit::Item::Table(pruned));
                continue;
            }
            target.insert(key, source_item.clone());
            continue;
        }

        // 注意：`get_mut` 的借用必须在下一次借用 `target` 前结束，
        // 所以「写值」与「合并后删空表」分成两步，不要塞进同一个 match 元组。
        match source_item {
            Item::Table(source_sub) => {
                let became_empty = match target.get_mut(key) {
                    Some(Item::Table(sub)) => merge_table(sub, source_sub, &path),
                    Some(slot) => {
                        *slot = source_item.clone();
                        false
                    }
                    None => false,
                };
                if became_empty {
                    target.remove(key);
                }
            }
            Item::ArrayOfTables(source_tables) => {
                if let Some(item) = target.get_mut(key) {
                    merge_table_array(item, source_tables, &path);
                }
            }
            _ => {
                if let Some(slot) = target.get_mut(key) {
                    *slot = source_item.clone();
                }
            }
        }
    }

    // 3) 递归合并后父表空了（例如只剩 `[system]` 而没挂载点），交给调用方删掉整段
    target.is_empty()
}

/// 表数组（`[[system.mounts]]` / `[[services]]`）的就地合并。
///
/// 按索引对齐：已有条目原地改字段（条目上的注释、条目内注释都保留），
/// 多出来的追加，少了的截断 —— 只有「条目数量变少」时才会丢掉被删条目的注释，
/// 那是用户真的删了它，可以接受。
fn merge_table_array(item: &mut toml_edit::Item, source: &toml_edit::ArrayOfTables, path: &str) {
    use toml_edit::Item;

    if !matches!(item, Item::ArrayOfTables(_)) {
        // 目标不是表数组（用户手写成了 `services = []`）→ 直接按新值重建
        *item = Item::ArrayOfTables(source.clone());
        return;
    }
    let Some(tables) = item.as_array_of_tables_mut() else {
        return;
    };
    for (index, entry) in source.iter().enumerate() {
        if index < tables.len() {
            if let Some(table) = tables.get_mut(index) {
                merge_table(table, entry, path);
            }
        } else {
            tables.push(entry.clone());
        }
    }
    while tables.len() > source.len() {
        let last = tables.len() - 1;
        tables.remove(last);
    }
}

/// 把配置渲染成文本，**保留 `existing` 里的注释**。
///
/// `existing` 为 `None`（首次保存）或解析失败时，退到带注释的默认模板 /
/// `to_string_pretty`：保存这个动作本身不该失败。
fn render_preserving_comments(existing: Option<&str>, config: &Config) -> Result<String, String> {
    let plain = || toml::to_string_pretty(config).map_err(|e| format!("序列化配置失败: {e}"));

    let fresh = plain()?;
    let Ok(mut fresh_doc) = fresh.parse::<toml_edit::DocumentMut>() else {
        return plain();
    };
    inline_all(fresh_doc.as_table_mut());
    let Ok(mut doc) = existing
        .unwrap_or(DEFAULT_CONFIG_TOML)
        .parse::<toml_edit::DocumentMut>()
    else {
        // 现有文件被手改坏了（少括号之类）：退回全量重写，至少配置能保存成功
        return plain();
    };

    merge_table(doc.as_table_mut(), fresh_doc.as_table(), "");
    renumber_positions(&mut doc);
    relocate_mount_notes(&mut doc);
    Ok(doc.to_string())
}

/// 旧模板把 `[[system.mounts]]` 的说明写在文件最末尾。
///
/// 配置里一旦真有挂载点，这段说明就悬在最后一个段后面，跟它描述的
/// `[[system.mounts]]` 隔着 shares / terminal / media / log 好几段 ——
/// 用户看到的就是「挂载点段孤零零在前面，说明孤零零在后面」（v4.9.13）。
///
/// 保存时把它搬回挂载点段之前。只认**逐字匹配**的整块：用户把说明改过一个
/// 字，或者本来就没有挂载点段，都原样不动。
fn relocate_mount_notes(doc: &mut toml_edit::DocumentMut) {
    /// 与 `DEFAULT_CONFIG_TOML` 里的 system 段说明保持一致
    const BLOCK: &str = "\
# Mount points. `name` is optional: when omitted it is derived from the last
# path segment. Set it only when two mounts would otherwise look the same.
# Duplicate paths are rejected; nested mounts are allowed and warn on startup.
# [[system.mounts]]
# path = \"D:/Media\"
# readonly = false

# Follow symlinks that point outside a mount point. Traversal stays on the link
# path; writes never follow the final segment.
# [system]
# follow_symlinks = true

# Media library symlink policy: \"off\" ignores symlinks entirely; \"local\" follows
# only those whose target lives on a local filesystem, skipping rclone / NFS /
# SMB / sshfs mounts. Within one library a real file is indexed once: links
# pointing back into the library are skipped (the real location is scanned
# anyway); links to content outside the library are indexed at the link path.
# File manager browsing is unaffected and always follows `follow_symlinks` above.
# media_symlink_scope = \"local\"";

    let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
    if !trailing.contains(BLOCK) {
        return;
    }
    // 没有挂载点段时不搬：这时它本来就在教用户「怎么加」
    let has_mounts = doc
        .as_table()
        .get("system")
        .and_then(toml_edit::Item::as_table)
        .and_then(|system| system.get("mounts"))
        .is_some_and(|item| item.as_array_of_tables().is_some_and(|a| !a.is_empty()));
    if !has_mounts {
        return;
    }

    let rest = trailing.replacen(BLOCK, "", 1);
    doc.set_trailing(rest.trim_end());

    let notes = BLOCK.to_string();
    let Some(mounts) = doc
        .as_table_mut()
        .get_mut("system")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|system| system.get_mut("mounts"))
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|tables| tables.get_mut(0))
    else {
        return;
    };
    // 条目原本可能带自己的行前注释，接在说明块后面，不能覆盖掉
    let own = mounts
        .decor()
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .unwrap_or("")
        .to_string();
    mounts
        .decor_mut()
        .set_prefix(format!("\n{notes}\n\n{}", own.trim_start_matches('\n')));
}

/// 按「最终遍历顺序」重排每一张表在文档里的位置（v4.9.13）。
///
/// `Table::doc_position` 是**解析时按文本顺序**给的序号，`DocumentMut::fmt`
/// 用它做一次稳定排序来决定段落顺序。问题出在 merge：新表是从 `fresh`
/// 文档里 clone 过来的，**连它在 fresh 里的序号一起搬了进来**，于是新表带着
/// 「另一套编号」插进 existing。表现是段落跑到八竿子打不着的地方——
/// `[server.proxy]` 落到 `[auth]` 后面、`[auth.proxy_trust]` 落到 `[terminal]`
/// 后面，同一张父表的子段被拆得七零八落。
///
/// 这里按当前的 items 顺序（= 原文件顺序，新表 append 在父表末尾）重新编号，
/// 让排序依据只剩一个：先出现的先输出。用户手写的段序因此原样保留。
fn renumber_positions(doc: &mut toml_edit::DocumentMut) {
    let mut next = 0usize;
    renumber_table(doc.as_table_mut(), &mut next);
}

fn renumber_table(table: &mut toml_edit::Table, next: &mut usize) {
    if !table.is_dotted() {
        table.set_position(*next);
        *next += 1;
    }
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(sub) => renumber_table(sub, next),
            toml_edit::Item::ArrayOfTables(tables) => {
                for entry in tables.iter_mut() {
                    renumber_table(entry, next);
                }
            }
            _ => {}
        }
    }
}

impl Config {
    /// 原子写入配置文件（先写临时文件再 rename），**保留原有注释与键顺序**。
    ///
    /// 实现要点：不是 `toml::to_string_pretty` 全量重写（那会丢掉用户写的每一行注释，
    /// 破坏红线 10「配置文件可手改、注释可读」），而是把现有文件解析成
    /// `toml_edit::DocumentMut`，只在字段粒度上替换“值”，注释/空行/键序原地不动。
    ///
    /// 内容与现有文件一致时**不写盘**（设计文档 3.5）：既省一次 IO，
    /// 也避免自己触发一次无意义的热重载。
    pub async fn save_to(&self, path: &Path) -> Result<(), String> {
        self.validate()?;

        // 现有文件读不到（首次保存 / 权限问题）就用默认模板当骨架，
        // 这样生成出来的文件同样是带注释的版本，而不是一堆裸键值。
        let existing = tokio::fs::read_to_string(path).await.ok();
        let body = render_preserving_comments(existing.as_deref(), self)?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建配置目录 {} 失败: {e}", parent.display()))?;
        }

        write_if_changed(path, &body)
            .await
            .map_err(|e| format!("写入配置 {} 失败: {e}", path.display()))?;

        Ok(())
    }

    /// 结构与安全校验。任何一条不满足都拒绝落盘。
    pub fn validate(&self) -> Result<(), String> {
        if self.server.port == 0 {
            return Err("server.port 必须在 1-65535 之间".to_string());
        }
        // HTTP listener 先于 BT 会话绑定，两者端口重叠已不再导致自伤型启动失败；
        // 重叠只在 safety_issues 里给 WARN（BT 会自动顺延到范围内下一个空闲端口）。
        let host = self.server.host.trim();
        if !host.eq_ignore_ascii_case("auto") && host.parse::<std::net::IpAddr>().is_err() {
            return Err(format!(
                "server.host 必须是合法 IP 地址（如 127.0.0.1 / 0.0.0.0 / ::）或 auto，当前为 {:?}",
                self.server.host
            ));
        }
        // 内置 HTTPS：开了开关就必须给证书和私钥路径；文件是否存在、能否解析在启动
        // （以及 --check-config）时由 core::tls::acceptor 检查并给出带路径的错误。
        // 反代终结 HTTPS 的部署不需要打开 ssl.enabled（Cookie Secure 判定看
        // trust_proxy_headers + X-Forwarded-Proto）。
        if self.server.ssl.enabled {
            if self.server.ssl.cert_path.trim().is_empty() {
                return Err(
                    "server.ssl.enabled=true 时必须配置 server.ssl.cert_path（PEM 证书链）；\
                     HTTPS 由反向代理终结时请关闭 ssl.enabled 并开启 server.proxy.trust_proxy_headers"
                        .to_string(),
                );
            }
            if self.server.ssl.key_path.trim().is_empty() {
                return Err(
                    "server.ssl.enabled=true 时必须配置 server.ssl.key_path（PEM 私钥）；\
                     HTTPS 由反向代理终结时请关闭 ssl.enabled 并开启 server.proxy.trust_proxy_headers"
                        .to_string(),
                );
            }
        }

        // 红线：不允许把认证整体关掉（配置里没有免密开关，这里再兜一层）
        if !self.auth.local_enabled && !self.auth.proxy_trust.enabled {
            return Err(
                "禁止关闭全部认证：auth.local_enabled 与 auth.proxy_trust.enabled 不能同时为 false"
                    .to_string(),
            );
        }

        if self.auth.proxy_trust.enabled && self.auth.proxy_trust.user_header.trim().is_empty() {
            return Err("auth.proxy_trust.user_header 不能为空".to_string());
        }

        let base_url = self.server.proxy.base_url.trim();
        if !base_url.is_empty() && (!base_url.starts_with('/') || base_url.ends_with('/')) {
            return Err(
                "server.proxy.base_url 必须以 / 开头且不以 / 结尾，例如 \"/asmoday\"".to_string(),
            );
        }
        if !base_url
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'))
        {
            return Err(
                "server.proxy.base_url 只能包含字母、数字、- 和 _（避免注入到 HTML 时出错）"
                    .to_string(),
            );
        }

        // 媒体缓存：0 会让淘汰逻辑「永远删到空」或「缓存永不过期」，都不合理
        if self.media.thumb_cache_max_size_mb < 16 {
            return Err("media.thumb_cache_max_size_mb 不能小于 16（MiB）".to_string());
        }
        if self.media.thumb_cache_max_age_days == 0 {
            return Err("media.thumb_cache_max_age_days 必须大于 0".to_string());
        }
        if self.media.upload_retry_count > MAX_UPLOAD_RETRY_COUNT {
            return Err(format!(
                "media.upload_retry_count 不能大于 {MAX_UPLOAD_RETRY_COUNT}（当前 {}）",
                self.media.upload_retry_count
            ));
        }
        // 这个旋钮最容易被填成「1 秒」：每次都整树 stat，NAS 上等于常驻满载
        if self.media.index_scan_interval_secs != 0 && self.media.index_scan_interval_secs < 30 {
            return Err("media.index_scan_interval_secs 必须为 0 或不小于 30（秒）".to_string());
        }

        // 日志：级别与格式必须是可识别的枚举值（设计文档 3.7）
        for (field, raw) in [
            ("log.console_level", &self.log.console_level),
            ("log.file_level", &self.log.file_level),
            ("log.api_level", &self.log.api_level),
        ] {
            if crate::core::logging::Level::parse(raw).is_none() {
                return Err(format!(
                    "{field} 只能是 debug / info / warn / error / off，当前为 {raw:?}"
                ));
            }
        }
        if !matches!(self.log.format.as_str(), "text" | "json") {
            return Err(format!(
                "log.format 只能是 text 或 json，当前为 {:?}",
                self.log.format
            ));
        }

        // FFmpeg 路径允许留空（走环境变量 / PATH）；填目录也可以——
        // 解压版安装包给出的就是 `...\ffmpeg\bin`，运行时会自动补上可执行文件名。
        // 这里只做「不是空串」之外的宽松校验，真正的可用性由探测接口判断。

        // 挂载点的身份是 path，不是 name：name 可省略（由路径末段派生），
        // 但同一个目录绝不能配两次 —— 否则卡片重复、只读判定取「最后的那个」。
        let mut names = HashSet::new();
        let mut paths = HashSet::new();
        for mount in &self.system.mounts {
            let path = mount.path.trim();
            if path.is_empty() {
                return Err("system.mounts[].path 不能为空".to_string());
            }
            // 显式填了名字才要求唯一；派生名冲突由 load() 自动加后缀区分
            if let Some(name) = mount
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !names.insert(name.to_lowercase())
            {
                return Err(format!("system.mounts[].name 重复: {name}"));
            }
            if !paths.insert(normalize_mount_path(path)) {
                return Err(format!("system.mounts[].path 重复: {path}"));
            }
        }

        let mut ids = HashSet::new();
        for service in &self.services {
            let id = service.id.trim();
            if id.is_empty() {
                return Err("services[].id 不能为空".to_string());
            }
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!("services[{id}].id 只能包含字母、数字、- 和 _"));
            }
            if !ids.insert(id.to_string()) {
                return Err(format!("services[].id 重复: {id}"));
            }
            if service.name.trim().is_empty() {
                return Err(format!("services[{id}].name 不能为空"));
            }
            let target = service.target_url.trim();
            if !(target.starts_with("http://") || target.starts_with("https://")) {
                return Err(format!(
                    "services[{id}].target_url 必须以 http:// 或 https:// 开头"
                ));
            }
            if service.kind != "external" {
                return Err(format!("services[{id}].type 目前仅支持 \"external\""));
            }
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // 危险配置自检（设计文档 3.5 / 3.9 / 4.2）
    //
    // 只打日志 + 在设置页展示警告条，**不阻止启动**；唯一例外是
    // `proxy_trust.enabled=true` 但白名单为空 —— 那等于任何人都能伪造 Header
    // 冒充管理员，必须强制关掉（见 `apply_safety`）。
    // -----------------------------------------------------------------------

    /// 自检结果（`code` 供前端 i18n 翻译，`level` 决定颜色）
    pub fn safety_issues(&self) -> Vec<SafetyIssue> {
        let mut issues = Vec::new();
        let proxy = &self.server.proxy;
        let trust = &self.auth.proxy_trust;

        if trust.enabled && trust.trusted_ips.iter().all(|ip| ip.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "error",
                code: "PROXY_TRUST_NO_TRUSTED_IPS",
            });
        }
        if proxy.trust_proxy_headers && proxy.trusted_ips.iter().all(|ip| ip.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "warn",
                code: "PROXY_HEADERS_NO_TRUSTED_IPS",
            });
        }
        if trust.skip_2fa {
            issues.push(SafetyIssue {
                level: "warn",
                code: "PROXY_TRUST_SKIP_2FA",
            });
        }
        // 全接口监听（0.0.0.0 / :: / auto 三者同义，解析失败已被上面的 validate 拦截）。
        // 不能只 parse IP：`auto` 不是 IP，但运行时与通配地址走同一条绑定路径，
        // 漏判会让设置页 / --check-config 看不到这条 WARN。
        let host = self.server.host.trim();
        let host_unspecified = host.eq_ignore_ascii_case("auto")
            || host
                .parse::<std::net::IpAddr>()
                .map(|ip| ip.is_unspecified())
                .unwrap_or(false);
        if host_unspecified && !self.server.ssl.enabled {
            issues.push(SafetyIssue {
                level: "warn",
                code: "HOST_ALL_INTERFACES_NO_SSL",
            });
        }
        let base = proxy.base_url.trim();
        if !self.server.ssl.enabled && base.starts_with("https://") {
            issues.push(SafetyIssue {
                level: "warn",
                code: "SSL_DISABLED_WITH_HTTPS_BASE",
            });
        }
        if std::env::var("ASMODAY_RESET_PASSWORD").is_ok_and(|value| !value.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "warn",
                code: "RESET_PASSWORD_ENV_PRESENT",
            });
        }
        if self.download.enable
            && self.download.enable_bt
            && let Some(range) = self.download.bt_port_range()
            && range.contains(&self.server.port)
        {
            issues.push(SafetyIssue {
                level: "warn",
                code: "BT_PORT_OVERLAPS_SERVER",
            });
        }
        issues
    }

    /// 把自检里「必须强制修正」的项落到配置上，并逐条打日志。
    ///
    /// 返回自检结果，供设置页展示。
    pub fn apply_safety(&mut self) -> Vec<SafetyIssue> {
        let issues = self.safety_issues();

        if self.auth.proxy_trust.enabled
            && self
                .auth
                .proxy_trust
                .trusted_ips
                .iter()
                .all(|ip| ip.trim().is_empty())
        {
            self.auth.proxy_trust.enabled = false;
        }

        for issue in &issues {
            let message = match issue.code {
                "PROXY_TRUST_NO_TRUSTED_IPS" => {
                    "auth.proxy_trust.enabled ignored: trusted_ips is empty (config refused)"
                }
                "PROXY_HEADERS_NO_TRUSTED_IPS" => {
                    "server.proxy.trust_proxy_headers is on but trusted_ips is empty: all clients share the proxy IP"
                }
                "PROXY_TRUST_SKIP_2FA" => {
                    "auth.proxy_trust.skip_2fa is enabled: 2FA is bypassed for SSO logins"
                }
                "SSL_DISABLED_WITH_HTTPS_BASE" => {
                    "server.ssl.enabled=false but base_url looks like an https URL"
                }
                "HOST_ALL_INTERFACES_NO_SSL" => {
                    "listening on all interfaces (0.0.0.0/::/auto) without SSL. If you plan to expose this to the internet, please use a reverse proxy like Caddy/Nginx with HTTPS."
                }
                "RESET_PASSWORD_ENV_PRESENT" => {
                    "ASMODAY_RESET_PASSWORD is set: it takes effect on every start, remove it after resetting"
                }
                "BT_PORT_OVERLAPS_SERVER" => {
                    "server.port falls inside [download] bt_listen_port_min/max; BT will skip that port"
                }
                other => other,
            };
            if issue.level == "error" {
                crate::log_error!("config safety check: {message}");
            } else {
                crate::log_warn!("config safety check: {message}");
            }
        }
        issues
    }
}

// ---------------------------------------------------------------------------
// 热重载（设计文档 3.5：保存配置后无需重启进程）
// ---------------------------------------------------------------------------

/// 防抖窗口（设计文档 3.5：500ms）。编辑器一次保存常连发多个事件，
/// 等它彻底写完再读，否则会读到半个文件。
const RELOAD_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);
/// 相同热重载日志的最小间隔（设计文档 3.5：防刷屏卡死）
const RELOAD_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// 自写盘抑制计数：>0 时监听器忽略一切事件。
///
/// 防的是「写盘 → 触发监听 → 重载 → 再写盘」的死循环。用计数而不是 bool，
/// 因为它可能被并发持有（可视化表单与源码模式同时保存）。
static SUSPEND_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 持有期间挂起配置监听器；`Drop` 自动恢复——异常返回也不会把监听器永久挂死。
pub struct WatchSuspend;

impl Drop for WatchSuspend {
    fn drop(&mut self) {
        SUSPEND_COUNT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 挂起配置监听器，防止自己的写盘动作被当成外部修改。
pub fn suspend_watch() -> WatchSuspend {
    SUSPEND_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    WatchSuspend
}

fn watch_suspended() -> bool {
    SUSPEND_COUNT.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// 最近一次由本进程写入的配置原文。
///
/// 挂起计数器只能盖住「写盘那一刻」，文件事件往往在 rename 之后几十毫秒才送达，
/// 那时挂起已经解除；这份内容比对就是第二道闸：内容与自己刚写的一致 → 纯回声，直接丢弃。
static SELF_WRITE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 只在内容真的变化时写盘（设计文档 3.5「内容没变坚决不写盘」）。
///
/// 返回 `true` 表示确实写了。调用方不用再自己挂起监听器——这里已经处理。
///
/// 并发保存曾有三个洞（安全审查 2026-11-04），这里一起收口：
/// 1. 两条保存路径共用固定临时名 `config.toml.tmp`，并发 `write` 互相 truncate，
///    交错内容被 rename 固化成损坏的 config.toml —— 而启动对解析失败零容忍，
///    等于一次双击保存让服务再也起不来。现在整段写盘由全局互斥串行化；
/// 2. 写前用真正的解析器自校验一遍：解析不过就拒绝落盘，坏内容到不了磁盘；
/// 3. `sync_all` 后再 rename，掉电最多回到旧配置，不会出现半截文件。
static SAVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn write_if_changed(path: &Path, body: &str) -> std::io::Result<bool> {
    if let Ok(existing) = tokio::fs::read_to_string(path).await
        && existing == body
    {
        return Ok(false);
    }
    let _lock = SAVE_LOCK.lock().await;
    // 拿到锁后再比一次：锁外那次读取看到的可能是别人刚写入的旧内容
    if let Ok(existing) = tokio::fs::read_to_string(path).await
        && existing == body
    {
        return Ok(false);
    }
    if let Err(err) = toml::from_str::<Config>(body) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("拒绝写入不合法的配置（rename 前自校验失败）: {err}"),
        ));
    }
    let _guard = suspend_watch();
    // 临时名带随机后缀：即便将来有人绕过锁并发写，也不会互相 truncate
    let tmp = path.with_extension(format!("toml.{}.tmp", crate::core::auth::random_token()));
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::File::create(&tmp).await?;
    file.write_all(body.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&tmp, path).await?;
    if let Ok(mut slot) = SELF_WRITE.lock() {
        *slot = Some(body.to_string());
    }
    Ok(true)
}

/// 事件是否代表「配置内容真的变了」。
///
/// 只认 `Create` 与 `Modify`（`Metadata` / `Other` 除外）：
/// - `Access`（文件被读取）在文件管理器里浏览一眼就会触发，放进来会让热重载被无意义地反复触发；
/// - `ModifyKind::Metadata`（改权限、改时间戳）同样不算内容变更；
/// - **`ModifyKind::Any` 必须放行**：Windows 的 notify 后端只报 `Modify(Any)`，
///   按文档字面只收 `Modify(Data)` 会让 Windows 上的热重载彻底失效。
fn is_content_change(kind: &notify::EventKind) -> bool {
    use notify::event::{EventKind, ModifyKind};
    match kind {
        EventKind::Create(_) => true,
        EventKind::Modify(inner) => !matches!(inner, ModifyKind::Metadata(_) | ModifyKind::Other),
        // 后端无法归类时的兜底：宁可多重载一次，也不要让 Windows 用户改了配置没反应
        EventKind::Any => true,
        _ => false,
    }
}

/// 后台线程监听 config.toml 变更并热重载内存配置。
///
/// - 监听父目录（编辑器常用「临时文件 + rename」整体替换，监听文件本身会丢事件）；
/// - 500ms 防抖；
/// - 事件种类过滤 + 内容比对 + 自写盘挂起，三重防死循环；
/// - 解析/校验失败时保留旧配置并在日志里说明；
/// - HTTP 端口变更仍需重启进程（listener 不会 rebind）；BT 端口走热重建。
pub fn spawn_watcher(state: crate::AppState, runtime: tokio::runtime::Handle) {
    let target = state.config_path.clone();
    let Some(dir) = target.parent().map(|p| p.to_path_buf()) else {
        return;
    };
    let Some(file_name) = target.file_name().map(|n| n.to_os_string()) else {
        return;
    };

    let spawned = std::thread::Builder::new()
        .name("config-watcher".to_string())
        .spawn(move || {
            use notify::Watcher as _;

            let (tx, rx) = std::sync::mpsc::channel();
            let mut watcher = match notify::recommended_watcher(tx) {
                Ok(watcher) => watcher,
                Err(err) => {
                    crate::log_warn!("config watcher unavailable, hot reload disabled: {err}");
                    return;
                }
            };
            if let Err(err) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
                crate::log_warn!("failed to watch config file, hot reload disabled: {err}");
                return;
            }
            crate::log_info!("watching config file for changes: {}", target.display());

            let mut last_applied: Option<String> = None;
            let mut last_log: Option<std::time::Instant> = None;

            loop {
                let event = match rx.recv() {
                    Ok(event) => event,
                    Err(_) => return,
                };
                let Ok(event) = event else { continue };
                // 自己写盘引发的回声：直接丢掉，绝不重载
                if watch_suspended() {
                    continue;
                }
                if !event.paths.iter().any(|p| p.file_name() == Some(file_name.as_os_str())) {
                    continue;
                }
                // 排障用：不同平台的 notify 后端给出的事件种类并不一致
                //（Windows 常给 `Modify(Any)`，Linux 给 `Modify(Data(Any))`），
                // 打一条 DEBUG 就能看出为什么没触发重载
                crate::log_debug!("config watcher event: {:?}", event.kind);
                if !is_content_change(&event.kind) {
                    continue;
                }
                // 防抖：吞掉防抖窗口内连发的后续事件
                while let Ok(more) = rx.recv_timeout(RELOAD_DEBOUNCE) {
                    if more.is_err() {
                        return;
                    }
                }
                let raw = match std::fs::read_to_string(&target) {
                    Ok(raw) => raw,
                    Err(err) => {
                        crate::log_warn!(
                            "config hot reload skipped (read failed: {err}), keeping previous config"
                        );
                        continue;
                    }
                };
                // 内容没变（自己刚写过、或编辑器只 touch 了 mtime）就不重载
                if last_applied.as_deref() == Some(raw.as_str()) {
                    continue;
                }
                // 自己刚写的内容：事件迟到了而已，记下来别重载
                let echo = SELF_WRITE
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone())
                    .map(|written| written == raw)
                    .unwrap_or(false);
                if echo {
                    last_applied = Some(raw);
                    continue;
                }
                if apply_text(&state, &raw, &runtime) {
                    last_applied = Some(raw);
                    // 日志节流：1 秒内最多一条，避免事件风暴刷屏
                    let due = last_log
                        .map(|t| t.elapsed() >= RELOAD_LOG_INTERVAL)
                        .unwrap_or(true);
                    if due {
                        crate::log_info!("config hot-reloaded from {}", target.display());
                        last_log = Some(std::time::Instant::now());
                    }
                }
            }
        });

    if spawned.is_err() {
        crate::log_warn!("failed to spawn config watcher thread, hot reload disabled");
    }
}

/// 解析并应用一份配置文本。返回 `true` 表示已生效。
fn apply_text(state: &crate::AppState, raw: &str, runtime: &tokio::runtime::Handle) -> bool {
    let config = match toml::from_str::<Config>(raw) {
        Ok(config) => config,
        Err(err) => {
            crate::log_warn!(
                "config hot reload skipped (parse failed: {err}), keeping previous config"
            );
            return false;
        }
    };
    if let Err(err) = config.validate() {
        crate::log_warn!("config validation failed, keeping previous config: {err}");
        return false;
    }

    let previous = state.config.blocking_read().clone();
    let mut config = config;
    apply_side_effects(state, &previous, &mut config);
    let bt_changed = bt_runtime_changed(&previous, &config);
    *state.config.blocking_write() = config.clone();
    // BT 会话重建是异步的，放到 tokio runtime 上执行，不阻塞 watcher 线程
    if bt_changed {
        let state = state.clone();
        runtime.spawn(async move {
            if let Err(err) = apply_bt_runtime(&state, &previous, &config).await {
                crate::log_warn!("BT hot reload failed: {err}");
            }
        });
    }
    true
}

/// 新配置生效时的公共副作用。**任何写入配置的路径都必须调它。**
///
/// 三条路径共用：文件热重载（[`apply_text`]）、设置页 `POST /api/config`、
/// 源码模式 `POST /api/config/raw`。
///
/// v4.9.6 之前这些副作用只写在文件热重载里，于是**从设置页改挂载点什么都不发生**——
/// 内存里的配置换了，但索引不重扫、版本号不动、浏览器也不知道。用户看到的现象是
/// 「更新挂载点目录后没有立即开始索引」，而日志里连一条相关记录都没有。
///
/// `previous` 是生效前的那份配置，用来判断挂载点是否真的变了。
pub fn apply_side_effects(state: &crate::AppState, previous: &Config, next: &mut Config) {
    // 危险配置自检：任何路径都不许绕过启动时的拦截
    let _ = next.apply_safety();
    // 缩略图策略随配置一起生效
    state
        .thumbnails
        .apply_limits(next.media.limit_bytes(), next.media.max_age_secs());
    // 日志分级同样随配置热更新（设计文档 3.7：排障时改配置即生效，无需重启）
    crate::core::logging::apply(&next.log);
    // TLS 监听器与证书在启动时确定（见 core::tls）：运行中改了只能影响 URL 方案与
    // Cookie Secure 判定，真正切换协议要重启进程，这里明确提示。
    if previous.server.ssl != next.server.ssl {
        crate::log_warn!(
            "server.ssl changed: built-in HTTPS listener/certificate changes take effect after a restart"
        );
    }
    if previous.system.mounts != next.system.mounts {
        on_mounts_changed(state);
    }
}

/// BT 运行时参数是否变了（这几项支持热重建，无需重启进程）。
pub fn bt_runtime_changed(previous: &Config, next: &Config) -> bool {
    previous.download.enable != next.download.enable
        || previous.download.enable_bt != next.download.enable_bt
        || previous.download.bt_listen_port_min != next.download.bt_listen_port_min
        || previous.download.bt_listen_port_max != next.download.bt_listen_port_max
        || previous.download.bt_disable_dht != next.download.bt_disable_dht
}

/// 热重建 BT 会话：任何写入 `[download]` 运行时参数的路径都要调它。
pub async fn apply_bt_runtime(
    state: &crate::AppState,
    previous: &Config,
    next: &Config,
) -> Result<Option<u16>, String> {
    if !bt_runtime_changed(previous, next) {
        return Ok(state.downloads.bt_listen_port());
    }
    let enabled = next.download.enable && next.download.enable_bt;
    let port = state
        .downloads
        .restart_bt(
            &state.data_dir,
            next.download.bt_port_range(),
            next.download.bt_disable_dht,
            enabled,
        )
        .await?;
    match port {
        Some(port) => crate::log_info!("bittorrent listening on tcp/{port}"),
        None => crate::log_info!("bittorrent outbound peers only / disabled"),
    }
    Ok(port)
}

/// 挂载点换了是一等事件（v4.9.2）：
/// - 版本号 +1，浏览器轮询到就知道该重拉清单；
/// - 索引新鲜窗口作废，否则新挂载点要等 `FRESH`（600s）过期才被看见；
/// - 叫醒后台索引器，不必干等下一个 `index_scan_interval_secs`（默认 300s）。
fn on_mounts_changed(state: &crate::AppState) {
    state
        .mounts_revision
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    state
        .media_index
        .with_conn(crate::core::media_index::invalidate);
    state.config_changed.notify_one();
    crate::log_info!("mounts changed: invalidated media index and woke the indexer");
}

// ---------------------------------------------------------------------------
// 测试：注释保留（红线 10）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn comment_lines(text: &str) -> usize {
        text.lines()
            .filter(|line| line.trim_start().starts_with('#'))
            .count()
    }

    /// 文档里是否真有这一行表头（注释掉的示例不算）
    fn has_headers(text: &str, header: &str) -> bool {
        text.lines().any(|line| line.trim() == header)
    }

    fn parsed(text: &str) -> Config {
        toml::from_str(text).expect("渲染结果必须能被自己解析")
    }

    fn rendered(cfg: &Config) -> String {
        render_preserving_comments(Some(DEFAULT_CONFIG_TOML), cfg).unwrap()
    }

    #[test]
    fn rendering_keeps_every_template_comment() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.port = 5000;
        config.server.host = "127.0.0.1".to_string();

        let text = rendered(&config);
        assert!(
            comment_lines(&text) >= comment_lines(DEFAULT_CONFIG_TOML),
            "注释行数不能减少：{} < {}",
            comment_lines(&text),
            comment_lines(DEFAULT_CONFIG_TOML)
        );
        // 关键注释文案必须还在（不能是“只剩几个 #”）
        for needle in [
            "# Asmoday configuration",
            "# Listen address",
            "# Thumbnail cache ceiling",
            "# Mount points.",
            "# External services",
        ] {
            assert!(text.contains(needle), "注释丢失：{needle}\n---\n{text}");
        }
        assert!(text.contains("port = 5000"), "值没写进去：\n{text}");
        // 数组要摊成单行：序列化产物是多行格式，直接搬会把用户原有的一行撑开
        assert!(
            text.contains(r#"trusted_ips = ["127.0.0.1", "::1"]"#),
            "数组被拆成多行了：\n{text}"
        );
        assert_eq!(parsed(&text), config);
    }

    #[test]
    fn ssl_enabled_requires_cert_and_key_paths() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        assert!(config.validate().is_ok());
        config.server.ssl.enabled = true;
        assert!(config.validate().is_err());
        config.server.ssl.cert_path = "cert.pem".to_string();
        assert!(config.validate().is_err());
        config.server.ssl.key_path = "key.pem".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn user_added_comments_and_keys_survive() {
        let source = r#"# 我自己的备注：这台机器给客厅用
[server]
# 端口别用 4242，和 NAS 冲突
port = 4242

[media]
thumb_cache_max_size_mb = 512
"#;
        let mut config = parsed(source);
        config.server.port = 8080;
        config.media.thumb_cache_max_size_mb = 2048;

        let text = render_preserving_comments(Some(source), &config).unwrap();
        assert!(text.contains("# 我自己的备注：这台机器给客厅用"), "{text}");
        assert!(text.contains("# 端口别用 4242，和 NAS 冲突"), "{text}");
        assert!(text.contains("port = 8080"), "{text}");
        assert!(text.contains("thumb_cache_max_size_mb = 2048"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    /// 新插入的段必须紧跟在父段之后（v4.9.13）。
    ///
    /// 回归用例来自实测：一份手写的精简配置（缺 ssl / proxy / limits /
    /// proxy_trust 等段）保存一次后，`[server.proxy]` 跑到 `[auth]` 后面、
    /// `[auth.proxy_trust]` 跑到 `[terminal]` 后面 —— 根因是 clone 进来的新表
    /// 带着 **fresh 文档** 的 `doc_position`，和 existing 的编号混在一起排序。
    #[test]
    fn new_tables_land_next_to_their_parent() {
        let source = r#"[server]
host = "0.0.0.0"
port = 4242

[auth]
local_enabled = true

[[system.mounts]]
path = 'Z:\'
readonly = false

[shares]
referer_allowlist = []

[terminal]
shell = ""
args = []
idle_kill_seconds = 180
max_sessions = 10
"#;
        let config = parsed(source);
        let text = render_preserving_comments(Some(source), &config).unwrap();
        let pos = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("渲染结果里缺少 {needle}:\n{text}"))
        };

        // 同一父表的子段必须连续
        assert!(pos("[server]") < pos("[server.ssl]"), "{text}");
        assert!(pos("[server.ssl]") < pos("[server.proxy]"), "{text}");
        assert!(pos("[server.proxy]") < pos("[server.limits]"), "{text}");
        assert!(pos("[server.limits]") < pos("[auth]"), "{text}");
        assert!(pos("[auth]") < pos("[auth.proxy_trust]"), "{text}");
        // 原有段序保持：mounts 在 auth 之后、shares 之前
        assert!(
            pos("[auth.proxy_trust]") < pos("[[system.mounts]]"),
            "{text}"
        );
        assert!(pos("[[system.mounts]]") < pos("[shares]"), "{text}");
        assert!(pos("[shares]") < pos("[terminal]"), "{text}");
        assert!(pos("[terminal]") < pos("[media]"), "{text}");
        assert!(pos("[media]") < pos("[log]"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    /// 旧文件里悬在末尾的挂载点说明，保存时要搬回挂载点段之前（v4.9.13）。
    #[test]
    fn legacy_mount_notes_move_next_to_the_mounts() {
        let source = r#"[server]
host = "127.0.0.1"
port = 4242

[auth]
local_enabled = true

[[system.mounts]]
path = 'Z:\'
readonly = false

[shares]
referer_allowlist = []

[terminal]
shell = ""
args = []
idle_kill_seconds = 180
max_sessions = 10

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
"#;
        let config = parsed(source);
        let text = render_preserving_comments(Some(source), &config).unwrap();

        // 只留一份，且就在真段之前
        assert_eq!(text.matches("# Mount points.").count(), 1, "{text}");
        let notes = text.find("# Mount points.").unwrap();
        let section = text.find("[[system.mounts]]\npath").unwrap();
        assert!(notes < section, "{text}");
        let gap = &text[notes..section];
        assert!(
            gap.contains("# follow_symlinks = true"),
            "说明块要完整，不能只剩标题:\n{text}"
        );
        assert!(gap.ends_with("\n\n"), "说明与段之间要有空行:\n{text}");

        // 文件末尾不再挂着一份
        assert!(
            !text.trim_end().ends_with("# follow_symlinks = true"),
            "{text}"
        );
        // 幂等
        let again = render_preserving_comments(Some(&text), &config).unwrap();
        assert_eq!(again, text);
    }

    ///
    /// 判断依据是 `DocumentMut` 的 `doc_position` —— 它来自文本顺序。模板把
    /// `system` / `services` 放在文件末尾时，`[[system.mounts]]` 的说明块就和
    /// 实际段落隔着 media/log 好几段，用户看到的注释跟它描述的东西完全脱节。
    #[test]
    fn template_orders_sections_like_the_struct() {
        /// 按出现顺序收集表头（含注释掉的形式），重复的只留第一次
        fn headers(text: &str) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for line in text.lines() {
                let line = line.trim_start_matches('#').trim_start();
                let name = line
                    .strip_prefix("[[")
                    .and_then(|rest| rest.split("]]").next())
                    .or_else(|| {
                        line.strip_prefix('[')
                            .and_then(|rest| rest.split(']').next())
                    });
                if let Some(name) = name
                    && !name.is_empty()
                    && !out.iter().any(|seen| seen == name)
                {
                    out.push(name.to_string());
                }
            }
            out
        }

        let order = headers(DEFAULT_CONFIG_TOML);
        let first = |section: &str| {
            order
                .iter()
                .position(|name| name == section || name.starts_with(&format!("{section}.")))
                .unwrap_or_else(|| panic!("模板里找不到 [{section}]: {order:?}"))
        };

        // 与 `pub struct Config` 的字段顺序逐一对应
        let expected = [
            "server", "auth", "system", "services", "shares", "media", "download", "log",
            "terminal",
        ];
        let positions: Vec<usize> = expected.iter().map(|s| first(s)).collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "模板段序与结构体不一致：{order:?}"
        );
    }

    #[test]
    fn duplicate_mount_paths_are_rejected_but_names_are_optional() {
        let mount = |name: Option<&str>, path: &str| MountConfig {
            name: name.map(str::to_string),
            path: path.to_string(),
            readonly: false,
        };

        // 同一目录配两次（尾斜杠 / 分隔符差异）必须拒绝
        let mut config = Config::default();
        config.system.mounts.push(mount(None, "/mnt/nas"));
        config.system.mounts.push(mount(None, "/mnt/nas/"));
        let err = config.validate().unwrap_err();
        assert!(err.contains("path 重复"), "{err}");

        // 同名目录不同来源 → 允许，派生名在 load() 里补序号
        let mut ok = Config::default();
        ok.system.mounts.push(mount(None, "/mnt/a/电影"));
        ok.system.mounts.push(mount(None, "/mnt/b/电影"));
        assert!(ok.validate().is_ok());

        // 显式重名仍然报错：用户手填的名字重复，UI 无法区分
        let mut dup = Config::default();
        dup.system.mounts.push(mount(Some("电影"), "/mnt/a"));
        dup.system.mounts.push(mount(Some("电影"), "/mnt/b"));
        assert!(dup.validate().unwrap_err().contains("name 重复"));

        // 空白 name 视为未填
        let mut blank = Config::default();
        blank.system.mounts.push(mount(Some("   "), "/mnt/a"));
        assert!(blank.validate().is_ok());
    }

    #[test]
    fn server_port_overlapping_bt_range_is_warned_not_rejected() {
        // HTTP 先绑定，端口重叠不再拒绝启动，只出安全告警
        let mut overlap = Config::default();
        overlap.server.port = 6881;
        assert!(overlap.validate().is_ok());
        assert!(
            overlap
                .safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // 上边界同样包含在范围内
        let mut upper = Config::default();
        upper.server.port = 6999;
        assert!(
            upper
                .safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // 紧邻范围之外不放告警
        let mut ok = Config::default();
        ok.server.port = 7000;
        assert!(
            !ok.safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // BT 入站关闭（0..0）不告警
        let mut off = Config::default();
        off.download.bt_listen_port_min = 0;
        off.download.bt_listen_port_max = 0;
        assert!(
            !off.safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );
    }

    #[test]
    fn all_interfaces_without_ssl_is_warned_for_every_wildcard() {
        // 0.0.0.0 / :: / auto 运行时走同一条通配绑定路径，安全自检必须一致告警
        for host in ["0.0.0.0", "::", "auto", "AUTO"] {
            let mut config = Config::default();
            config.server.host = host.to_string();
            config.server.ssl.enabled = false;
            assert!(
                config
                    .safety_issues()
                    .iter()
                    .any(|issue| issue.code == "HOST_ALL_INTERFACES_NO_SSL"),
                "host={host:?} 应告警"
            );
        }
        // 只绑回环 / 具体网卡地址不告警
        for host in ["127.0.0.1", "::1", "192.168.1.20"] {
            let mut config = Config::default();
            config.server.host = host.to_string();
            config.server.ssl.enabled = false;
            assert!(
                !config
                    .safety_issues()
                    .iter()
                    .any(|issue| issue.code == "HOST_ALL_INTERFACES_NO_SSL"),
                "host={host:?} 不应告警"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn mount_paths_are_case_insensitive_on_windows() {
        let mut config = Config::default();
        config.system.mounts.push(MountConfig {
            name: None,
            path: "D:/Media".to_string(),
            readonly: false,
        });
        config.system.mounts.push(MountConfig {
            name: None,
            path: "d:/media".to_string(),
            readonly: false,
        });
        assert!(config.validate().unwrap_err().contains("path 重复"));
    }

    #[test]
    fn mounts_and_services_are_added_then_removed_cleanly() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.system.mounts.push(MountConfig {
            name: Some("Local Storage".to_string()),
            path: "/mnt/nas".to_string(),
            readonly: true,
        });
        config.services.push(ServiceConfig {
            id: "grafana".to_string(),
            name: "监控面板".to_string(),
            icon: Some("chart".to_string()),
            kind: "external".to_string(),
            target_url: "http://192.168.1.50:3000".to_string(),
            strip_prefix: true,
            rewrite_html: false,
            insecure_skip_verify: false,
            inject_headers: BTreeMap::from([("X-WEBAUTH-USER".to_string(), "admin".to_string())]),
        });

        let text = rendered(&config);
        // 只认真正的表头行：模板里的 `# [[system.mounts]]` 是注释示例，contains 会误判
        assert!(has_headers(&text, "[[system.mounts]]"), "{text}");
        assert!(has_headers(&text, "[[services]]"), "{text}");
        assert!(has_headers(&text, "[services.inject_headers]"), "{text}");
        assert!(text.contains("# Mount points."), "模板注释不能丢：\n{text}");
        assert_eq!(parsed(&text), config);

        // 删干净之后，文档里不该留下空段或空数组
        let mut emptied = config.clone();
        emptied.system.mounts.clear();
        emptied.services.clear();
        let text = render_preserving_comments(Some(&text), &emptied).unwrap();
        assert!(!has_headers(&text, "[[system.mounts]]"), "{text}");
        assert!(!has_headers(&text, "[[services]]"), "{text}");
        assert!(!has_headers(&text, "[services.inject_headers]"), "{text}");
        assert!(
            !has_headers(&text, "[system]"),
            "空的 [system] 段应当移除：\n{text}"
        );
        assert_eq!(parsed(&text), emptied);
    }

    #[test]
    fn empty_scalar_array_is_not_dropped() {
        // trust_proxy_headers 为 true 但白名单清空 = 所有人都被当成代理，
        // 这个「空」是用户的真实意图，绝不能因为“空就省略”而被默认值顶掉。
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.proxy.trusted_ips.clear();
        config.auth.proxy_trust.trusted_ips.clear();

        let text = rendered(&config);
        assert!(text.contains("trusted_ips = []"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    #[test]
    fn follow_symlinks_only_written_when_not_default() {
        // 只看「真正的键行」，不能拿 contains 判：模板里本来就有示例注释
        fn key_lines(text: &str) -> Vec<&str> {
            text.lines()
                .map(str::trim)
                .filter(|line| line.starts_with("follow_symlinks"))
                .collect()
        }

        // 默认 true：不该在文档里留噪（否则每次保存都凭空多一行）
        let config = parsed(DEFAULT_CONFIG_TOML);
        assert!(config.system.follow_symlinks, "默认必须是 true");
        let text = rendered(&config);
        assert!(key_lines(&text).is_empty(), "{text}");

        // 改成 false 必须落到文件里，且能读回来
        let mut strict = parsed(DEFAULT_CONFIG_TOML);
        strict.system.follow_symlinks = false;
        let text = rendered(&strict);
        assert_eq!(key_lines(&text), vec!["follow_symlinks = false"]);
        assert_eq!(parsed(&text), strict);

        // 再改回 true：这一行应当消失，且两次渲染逐字一致
        strict.system.follow_symlinks = true;
        let back = render_preserving_comments(Some(&text), &strict).unwrap();
        assert!(key_lines(&back).is_empty(), "{back}");
        let again = render_preserving_comments(Some(&back), &strict).unwrap();
        assert_eq!(back, again, "保存必须幂等");
    }

    #[test]
    fn rendering_is_idempotent() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.log.format = "json".to_string();
        config.shares.referer_allowlist = vec!["example.com".to_string()];

        let first = rendered(&config);
        let second = render_preserving_comments(Some(&first), &config).unwrap();
        assert_eq!(first, second, "同样的配置渲染两次必须一字不差");
    }

    #[test]
    fn broken_template_falls_back_to_plain_serialization() {
        // 现有文件被手改坏了（例如少个方括号）：保存动作本身不能失败
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.port = 9000;
        let text = render_preserving_comments(Some("[server\nport = 1"), &config).unwrap();
        assert_eq!(parsed(&text), config);
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asmoday-config-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn save_to_keeps_comments_on_disk() {
        let dir = scratch("comments");
        let path = dir.join(CONFIG_FILENAME);
        std::fs::write(
            &path,
            "# 主机上的手写备注：别删这一行\n[server]\n# 端口备注\nport = 4242\n",
        )
        .unwrap();

        let (mut config, created) = load_or_create(&path).await.unwrap();
        assert!(!created);
        config.server.port = 4321;
        config.media.thumb_cache_max_size_mb = 256;
        config.save_to(&path).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# 主机上的手写备注：别删这一行"), "{text}");
        assert!(text.contains("# 端口备注"), "{text}");
        assert!(text.contains("port = 4321"), "{text}");
        assert_eq!(parsed(&text), config);

        // 内容没变就不写盘（避免自触发一次热重载）
        let stable = std::fs::read_to_string(&path).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        config.save_to(&path).await.unwrap();
        let again = std::fs::read_to_string(&path).unwrap();
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(stable, again, "第二次保存不应该改变内容");
        assert_eq!(before, after, "内容未变化的保存不应落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_to_creates_annotated_config_from_scratch() {
        let dir = scratch("fresh");
        let path = dir.join("nested").join(CONFIG_FILENAME);
        let mut config = Config::default();
        config.server.port = 4243;
        config.save_to(&path).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Asmoday configuration (TOML)"), "{text}");
        assert!(text.contains("port = 4243"), "{text}");
        assert_eq!(parsed(&text), config);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dangerous_proxy_defaults_are_off() {
        // 默认不信任转发头：信任的代价是同网段任意主机可伪造来源 IP，
        // 绕过按 IP 的防爆破与访问日志（设计文档 3.1.5 / 5）。
        let config = Config::default();
        assert!(!config.server.proxy.trust_proxy_headers);
        assert_eq!(
            config.server.proxy.trusted_ips,
            vec!["127.0.0.1".to_string(), "::1".to_string()]
        );
    }

    #[test]
    fn limits_accept_zero_and_round_trip() {
        let text = r#"
[server]
port = 4242

[server.limits]
batch_max_items = 0
batch_max_bytes_mb = 0
"#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.server.limits.batch_max_items, 0);
        assert_eq!(config.server.limits.batch_max_bytes_mb, 0);

        let rendered = parsed(&rendered(&config));
        assert_eq!(rendered.server.limits, config.server.limits);
    }

    #[test]
    fn limits_have_conservative_defaults() {
        let limits = LimitsConfig::default();
        assert_eq!(limits.batch_max_items, 100);
        assert_eq!(limits.batch_max_bytes_mb, 2048);
    }
}
