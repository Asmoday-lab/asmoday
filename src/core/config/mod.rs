//! 配置系统：TOML 强类型解析、默认配置生成、校验与落盘。
//!
//! 红线约束：
//! - 格式固定为 TOML，不提供 YAML 入口；
//! - 不存在“关闭认证”的配置开关，且禁止把本地登录与代理信任同时关掉。
//!
//! 按职责分在子模块：template（默认模板）/ validate（校验与自检）/
//! preserve（保留注释的序列化）/ watch（热重载与原子写盘）/ tests。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

mod preserve;
mod template;
#[cfg(test)]
mod tests;
mod validate;
mod watch;

pub use self::template::DEFAULT_CONFIG_TOML;
pub use self::watch::{apply_bt_runtime, apply_side_effects, spawn_watcher, write_if_changed};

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
