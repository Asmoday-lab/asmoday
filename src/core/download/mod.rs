//! aria2 兼容下载引擎（v4.9.26，设计文档 3.10；BT v4.9.27，设计文档 3.11）。
//!
//! 目标：asmoday 自身成为下载服务端，`/jsonrpc` 暴露 aria2 兼容协议，
//! AriaNg / Aria2 Explorer / 任意 aria2 客户端填地址 + 密钥即用。
//!
//! 本模块管**引擎**（任务队列 + 调度 + 状态机），协议层在 `api::aria2_rpc`，
//! 两种传输后端：
//!
//! - HTTP(S) 多连接分段下载（`Range` 并发 + `.aria2` 控制文件续传）
//! - BitTorrent（magnet / .torrent / DHT / PEX，走 `core::bt` 的 librqbit 会话）
//!
//! 队列语义对齐 aria2：active / waiting(含 paused) / stopped 族。
//! 仍然不做 Metalink / FTP / SFTP —— `getVersion.enabledFeatures` 里不声明，
//! 客户端会自动隐藏对应入口，不会出现「假支持」。
//!
//! 落盘安全：所有任务目录必须落在 `download.roots` 白名单内（前缀校验，
//! Windows 大小写不敏感），RPC 传进来的 `dir` 不合法直接拒绝。

mod engine;
mod manager;

use super::bt::{BtEngine, TorrentHandle, TorrentSource};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// 状态与数据结构
// ---------------------------------------------------------------------------

/// 传输类型。BT 的进度语义与 HTTP 完全不同（校验字节 vs 写入字节），
/// 所有进度/速度/文件清单的分支都看这个字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Http,
    Torrent,
}

/// 任务状态（aria2 语义：waiting 含排队；paused 是显式暂停，出现在 waiting 清单里）

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Waiting,
    Paused,
    Error,
    Complete,
    Removed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Active => "active",
            Status::Waiting => "waiting",
            Status::Paused => "paused",
            Status::Error => "error",
            Status::Complete => "complete",
            Status::Removed => "removed",
        }
    }
}

/// 任务创建时的选项（aria2 options 的子集，未知键在协议层吞掉）
#[derive(Debug, Clone, Default)]
pub struct TaskOptions {
    pub dir: PathBuf,
    pub out: Option<String>,
    pub user_agent: Option<String>,
    /// `referer` 选项（Aria2 Explorer 单独发这个键，而不是塞进 `header`）
    pub referer: Option<String>,
    /// 请求头（"Name: value"），逐段请求都带
    pub headers: Vec<(String, String)>,
    /// changeOption 进来的其他键（getOption 原样回显，引擎不消费）
    pub extra: Vec<(String, String)>,
}

/// `aria2.addUri` 里引擎真正消费的参数（其余键由协议层吞掉）。
///
/// 收成一个结构体而不是七个位置参数：`dir` / `out` / `user-agent` / `referer`
/// 全是 `Option<String>`，位置传参只要错一格就是「把 UA 当成保存名」这类事故。
#[derive(Debug, Clone, Default)]
pub struct UriOptions {
    pub dir: Option<String>,
    pub out: Option<String>,
    pub user_agent: Option<String>,
    /// aria2 的 `--referer`；与 `header` 里的 `Referer:` 等价，后者优先
    pub referer: Option<String>,
    pub headers: Vec<(String, String)>,
    /// `max-connection-per-server` / `split` 的覆盖值（最终仍按全局上限收敛）
    pub segments: Option<usize>,
    /// aria2 的文件名策略开关（`allow-overwrite` / `auto-file-renaming`），
    /// 以字符串原样带进 `TaskOptions::extra`：`getOption` 能回显，引擎再按 bool 解析。
    pub extra: Vec<(String, String)>,
}

/// `header` 选项解析：**字符串数组**（aria2 RPC 原生形态，Aria2 Explorer 就发这个）
/// 与**换行分隔的单串**（AriaNg 设置里那格的写法）都收，返回 `None` 表示键不存在。
///
/// 按第一个 `:` 切分，值里的冒号原样保留 —— `Cookie: a=b; c=d`、`Referer: https://x/y:8080`
/// 都是这种形状。没有冒号的行直接丢掉（aria2 也只是忽略）。
pub(crate) fn parse_header_option(value: &serde_json::Value) -> Option<Vec<(String, String)>> {
    let lines: Vec<&str> = match value {
        serde_json::Value::String(text) => text.split('\n').collect(),
        serde_json::Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => return None,
    };
    Some(
        lines
            .into_iter()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                let name = name.trim();
                if name.is_empty() {
                    return None;
                }
                Some((name.to_string(), value.trim().to_string()))
            })
            .collect(),
    )
}

/// 回显用：`header` 选项在 getOption / tellStatus 里仍是 `"Name: value"` 数组
pub(crate) fn header_lines(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect()
}

/// 把任务的 UA / referer / 自定义头装配成 `HeaderMap`。
///
/// 为什么不让调用方直接 `request.header(name, value)`：`RequestBuilder::header`
/// 遇到非法名字（`"Bad Header"`、中文、控制字符）会 **panic**，而那发生在任务协程里，
/// 表现为「任务凭空消失」——插件传什么头不由我们决定，必须逐条校验后丢掉坏的。
/// 同名头后写的覆盖先写的（UA 与 `header` 里的 `User-Agent` 撞车时以 `header` 为准，
/// 与 aria2 一致：显式 `--header` 优先于 `--user-agent`）。
pub(crate) fn task_header_map(
    user_agent: Option<&str>,
    referer: Option<&str>,
    headers: &[(String, String)],
) -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    let mut map = HeaderMap::new();
    let put = |map: &mut HeaderMap, name: HeaderName, value: &str| {
        match HeaderValue::from_str(value) {
            Ok(parsed) => {
                map.insert(name, parsed);
            }
            Err(_) => crate::log_warn!("dropped unusable header value for {}", name.as_str()),
        };
    };
    if let Some(ua) = user_agent {
        put(&mut map, reqwest::header::USER_AGENT, ua);
    }
    if let Some(referer) = referer {
        put(&mut map, reqwest::header::REFERER, referer);
    }
    for (name, value) in headers {
        match HeaderName::from_bytes(name.as_bytes()) {
            Ok(parsed) => put(&mut map, parsed, value),
            Err(_) => crate::log_warn!("dropped invalid header name: {name:?}"),
        }
    }
    map
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentState {
    pub start: u64,
    /// 段尾（闭区间）；`u64::MAX` = 无长度/不支持 Range 的单流下载
    pub end: u64,
    /// 本段已写入字节数
    pub done: u64,
}

/// 单个任务的可变状态。协议层 `tellStatus` 的字段来源。
pub struct TaskState {
    pub gid: String,
    pub kind: TaskKind,
    pub uris: Vec<String>,
    pub status: Status,
    pub dir: PathBuf,
    pub out_name: String,
    pub total: u64,
    /// 各段进度；completed = sum(done)。BT 任务恒为空。
    pub segments: Vec<SegmentState>,
    pub connections: usize,
    pub error_code: u32,
    pub error_message: String,
    pub options: TaskOptions,
    /// 目标文件名是否已定稿：`Content-Disposition` 取名与同名自动改名只在首次开跑时
    /// 做一次。暂停恢复会重跑 `download_task`，不做这个门闩就会每恢复一次多加一个 `.N`。
    pub name_resolved: bool,
    /// 速度采样：上次快照（时刻 + 字节），查询时算增量
    speed_sample: (Instant, u64),
    pub speed: u64,
    pub etag: Option<String>,
    /// BT：种子句柄（换任务/暂停/删除都要用）。`None` = HTTP 任务。
    pub bt: Option<TorrentHandle>,
    /// BT：已校验的字节数（与 segments 互斥，只能从 stats 读）
    pub bt_completed: u64,
    pub upload_length: u64,
    pub upload_speed: u64,
    pub info_hash: String,
    pub piece_length: u64,
    pub num_pieces: u64,
    pub seeder: bool,
    /// BT 文件清单（相对路径 + 长度 + 已完成），`tellStatus.files` 的来源
    pub bt_files: Vec<BtFileEntry>,
    /// `tellStatus.bittorrent` 子对象（info.name / announceList / comment）
    pub bittorrent: Option<Value>,
}

/// BT 种子里单个文件的进度
#[derive(Debug, Clone)]
pub struct BtFileEntry {
    /// 相对种子根的文件路径
    pub relative: PathBuf,
    pub length: u64,
    pub completed: u64,
    pub selected: bool,
}

impl TaskState {
    pub fn completed(&self) -> u64 {
        match self.kind {
            TaskKind::Torrent => self.bt_completed,
            TaskKind::Http => self.segments.iter().map(|s| s.done).sum(),
        }
    }

    pub fn target_path(&self) -> PathBuf {
        self.dir.join(&self.out_name)
    }

    /// 控制文件路径（aria2 惯例：目标文件名 + ".aria2"）
    pub fn control_path(&self) -> PathBuf {
        let mut name = self.out_name.clone();
        name.push_str(".aria2");
        self.dir.join(name)
    }

    /// 速度刷新：距上次采样 ≥ 500ms 才重算，避免客户端高频轮询时数字抖成锯齿。
    /// BT 任务的数字全部来自 librqbit（它自己维护滑动窗口），这里只做搬运。
    fn refresh_speed(&mut self) {
        if let Some(handle) = self.bt.clone() {
            self.apply_bt_stats(&handle);
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.speed_sample.0);
        if dt < Duration::from_millis(500) {
            return;
        }
        let completed = self.completed();
        self.speed = if self.status == Status::Active {
            ((completed.saturating_sub(self.speed_sample.1)) as f64 / dt.as_secs_f64()) as u64
        } else {
            0
        };
        self.speed_sample = (now, completed);
    }

    /// 把 librqbit 的统计搬进任务状态。
    ///
    /// 注意 `stats().state` 不等于我们的任务状态：用户刚点暂停时 stats 可能还是
    /// `Live`，所以 `Paused` / `Removed` 由上层控制，这里只在 live/error/完成之间推断。
    fn apply_bt_stats(&mut self, handle: &TorrentHandle) {
        use librqbit::TorrentStatsState;

        let stats = handle.stats();
        self.total = stats.total_bytes.max(self.total);
        self.bt_completed = stats.progress_bytes;
        self.upload_length = stats.uploaded_bytes;
        self.seeder = stats.finished;
        if let Some(live) = &stats.live {
            self.speed = (live.download_speed.mbps * 1024.0 * 1024.0) as u64;
            self.upload_speed = (live.upload_speed.mbps * 1024.0 * 1024.0) as u64;
            self.connections = live.snapshot.peer_stats.live;
        }
        // 文件清单（metadata 解析完成前是空的，客户端会先显示 0/0）
        if let Some(metadata) = handle.metadata.load_full() {
            let selected = handle.only_files();
            if self.bt_files.len() != metadata.file_infos.len() {
                self.num_pieces = metadata.info.pieces.as_ref().len() as u64 / 20;
                self.piece_length = metadata.info.piece_length as u64;
                self.bt_files = metadata
                    .file_infos
                    .iter()
                    .enumerate()
                    .map(|(index, info)| BtFileEntry {
                        relative: info.relative_filename.clone(),
                        length: info.len,
                        completed: stats.file_progress.get(index).copied().unwrap_or(0),
                        selected: selected
                            .as_ref()
                            .map(|list| list.contains(&index))
                            .unwrap_or(true),
                    })
                    .collect();
                if let Some(name) = &metadata.name {
                    self.out_name = name.clone();
                }
            } else {
                for (entry, done) in self.bt_files.iter_mut().zip(&stats.file_progress) {
                    entry.completed = *done;
                }
            }
            let trackers: Vec<Value> = handle
                .shared()
                .trackers
                .iter()
                .map(|url| json!([url.as_str()]))
                .collect();
            self.bittorrent = Some(json!({
                "announceList": trackers,
                "comment": "",
                "creationDate": 0,
                "mode": if metadata.file_infos.len() > 1 { "multi" } else { "single" },
                "info": {"name": metadata.name.clone().unwrap_or_else(|| self.out_name.clone())},
            }));
        }
        match stats.state {
            TorrentStatsState::Error => {
                if self.status == Status::Active {
                    self.status = Status::Error;
                    self.error_code = 1;
                    self.error_message = stats
                        .error
                        .clone()
                        .unwrap_or_else(|| "bittorrent engine error".to_string());
                }
            }
            _ if stats.finished && self.status == Status::Active => {
                self.status = Status::Complete;
            }
            _ => {}
        }
    }
}

/// 任务句柄：状态 + 取消令牌（unpause 时整体换新）
pub struct TaskHandle {
    pub state: Mutex<TaskState>,
    cancel: std::sync::Mutex<CancellationToken>,
    /// 「删除任务并连带删文件」：worker 收尾时不要再落 `.aria2` 控制文件。
    /// cancel_current() 会让 HTTP worker 走 Cancelled 分支写控制文件供续传，
    /// 若此时文件已删掉，控制文件就成了删不掉的残骸（v4.9.66）。
    purge_files: AtomicBool,
}

impl TaskHandle {
    fn current_token(&self) -> CancellationToken {
        let guard = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
    fn cancel_current(&self) {
        let guard = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancel();
    }
    fn reset_token(&self) {
        let mut guard = self.cancel.lock().unwrap_or_else(|e| e.into_inner());
        *guard = CancellationToken::new();
    }
    fn mark_purge_files(&self) {
        self.purge_files.store(true, Ordering::Relaxed);
    }
    fn purging_files(&self) -> bool {
        self.purge_files.load(Ordering::Relaxed)
    }
}

/// 任务事件（WS 通知的来源）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Start,
    Pause,
    Stop,
    Complete,
    Error,
    /// BT 种子完成（aria2.onBtDownloadComplete）：与 Complete 一起发
    BtComplete,
}

impl Event {
    pub fn method(self) -> &'static str {
        match self {
            Event::Start => "aria2.onDownloadStart",
            Event::Pause => "aria2.onDownloadPause",
            Event::Stop => "aria2.onDownloadStop",
            Event::Complete => "aria2.onDownloadComplete",
            Event::Error => "aria2.onDownloadError",
            Event::BtComplete => "aria2.onBtDownloadComplete",
        }
    }
}

#[derive(Default)]
struct TaskMap {
    /// 插入顺序（tellWaiting / tellStopped 的 offset 语义依赖它）
    order: Vec<String>,
    tasks: HashMap<String, Arc<TaskHandle>>,
    /// 进入 stopped 族（error/complete/removed）的 GID，最新在前
    stopped: Vec<String>,
}

/// 实例设置里下载 RPC 密钥的键名（`settings.key`，v4.9.36）。
pub const RPC_SECRET_SETTING: &str = "download_rpc_secret";

/// 实例设置里「允许的保存目录」的键名（JSON 数组，v4.9.37）。
pub const ROOTS_SETTING: &str = "download_roots";

/// 实例设置里 BT **手动** Tracker 列表的键名（JSON 字符串数组，v4.9.39）。
///
/// 订阅源开关与缓存另存 `download_tracker_sync`（见 `core::tracker_sync`），
/// 两者去重合并后的生效列表才追加到每个新任务的 announce 列表里。语义对齐
/// aria2 的 `bt-tracker`：不替换种子自带的那份；运行中的任务不会被追溯修改 ——
/// librqbit 8.1.1 只在 `add_torrent` 时构造 tracker 轮询流，没有运行时增删接口
/// （aria2 的全局选项同样是给「之后添加的种子」用的）。
pub const TRACKERS_SETTING: &str = "download_trackers";

/// Tracker 列表的上限：防止一次粘贴几万行把 UI 和种子添加拖死。
/// qBittorrent 默认列表约 30 条，公开列表（ngosang）也就 100 条上下。
pub const MAX_TRACKERS: usize = 200;

/// Tracker 归一化结果：留下合法的，报出丢弃的（附原因）。
pub struct TrackersUpdate {
    pub trackers: Vec<String>,
    pub rejected: Vec<String>,
}

/// 归一化 Tracker 列表：去空白、去重、按 scheme 白名单过滤。
///
/// 只放行 BT tracker 真正会用的协议（http / https / udp / ws / wss）。
/// 不做「聪明纠正」——`udp://` 写错成 `udp//` 的用户需要看见错误，而不是被
/// 悄悄改成另一个地址去 announce。
pub fn normalize_trackers(raw: &[String]) -> TrackersUpdate {
    let mut trackers: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for entry in raw {
        // 允许一行粘贴多个（空格 / 逗号分隔，与 aria2 的 bt-tracker 同形）
        for candidate in entry.split(['\n', '\r', ',', ' ', '\t']) {
            let url = candidate.trim();
            if url.is_empty() {
                continue;
            }
            let lower = url.to_ascii_lowercase();
            let scheme_ok = ["http://", "https://", "udp://", "ws://", "wss://"]
                .iter()
                .any(|scheme| lower.starts_with(scheme));
            // announce 地址必须比 scheme 长，「udp://」这种空主机名没有意义
            if !scheme_ok || lower.len() < 10 {
                rejected.push(url.to_string());
                continue;
            }
            if trackers.iter().any(|kept| kept == url) {
                continue;
            }
            if trackers.len() >= MAX_TRACKERS {
                rejected.push(format!("{url}（超过 {MAX_TRACKERS} 条上限）"));
                continue;
            }
            trackers.push(url.to_string());
        }
    }
    TrackersUpdate { trackers, rejected }
}

/// 把 Tracker 追加到 magnet 链接上（缺什么补什么）。
///
/// 为什么必须改 URI：librqbit 8.1.1 的 `AddTorrentOptions::trackers` **只对
/// `.torrent` 字节生效**，magnet 分支只读链接里的 `tr=`（见其 `add_torrent`）。
/// 40 位裸 info hash 先补成完整 magnet 再追加。
pub fn magnet_with_trackers(uri: &str, trackers: &[String]) -> String {
    if trackers.is_empty() {
        return uri.to_string();
    }
    let mut base = uri.trim().to_string();
    if base.len() == 40 && !base.contains(':') {
        base = format!("magnet:?xt=urn:btih:{base}");
    }
    // 已经有的一律不加：同一个 tracker 重复 announce 会被服务端当成滥用
    let existing = librqbit::Magnet::parse(&base)
        .map(|magnet| magnet.trackers)
        .unwrap_or_default();
    let mut out = base;
    for tracker in trackers {
        if existing.iter().any(|have| have == tracker) {
            continue;
        }
        out.push_str(if out.contains('?') { "&tr=" } else { "?tr=" });
        out.push_str(&percent_encode(tracker));
    }
    out
}

/// 只转义会破坏查询串的字符（RFC 3986 unreserved 之外）。
///
/// 不引 `percent-encoding`：这里只有一个用途，多一个依赖不值得。
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 落盘目录配置的持久化形态：挂载点稳定 id + 相对子路径。
///
/// 为什么存 id 而不是绝对路径：挂载点路径是可改的（换盘、改配置），`m0`
/// 这类 id 在热重载后仍指向同一个位置；相对路径让「同一个配置」在换盘后继续
/// 有效。绝对路径只存在于运行期（`DownloadRoot::path`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSpec {
    /// 挂载点 id（`m0` / `m1`…，见 `path_guard::MountPoint::id`）
    pub mount_id: String,
    /// 相对挂载点根的路径，空 = 挂载点根；分隔符统一为 `/`
    #[serde(default)]
    pub rel: String,
}

/// 运行期的落盘目录：配置 + 解析结果（供页面回显、RPC 白名单校验）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DownloadRoot {
    pub mount_id: String,
    /// 挂载点展示名（页面显示 `名字 / 子路径`，不显示绝对路径）
    pub mount_name: String,
    pub rel: String,
    /// 解析出来的绝对路径（只用于落盘与 RPC `dir` 默认值）
    pub path: PathBuf,
    /// 挂载点当前是否在线（掉盘 / 网络共享断开时为 false，白名单不认它）
    pub online: bool,
}

impl DownloadRoot {
    /// 持久化形态（丢掉运行期解析出来的绝对路径）
    pub fn spec(&self) -> RootSpec {
        RootSpec {
            mount_id: self.mount_id.clone(),
            rel: self.rel.clone(),
        }
    }

    /// 页面展示文本：`挂载点名 / 子路径`，根目录只显示名字
    pub fn label(&self) -> String {
        if self.rel.is_empty() {
            self.mount_name.clone()
        } else {
            format!("{} / {}", self.mount_name, self.rel)
        }
    }
}

/// 规范化用户填的子路径：允许 `a/b`、`/a/b`（前导斜杠视作挂载点根），
/// 拒绝盘符、`..`、`~` 与空段。返回统一用 `/` 的相对路径。
pub fn normalize_rel(raw: &str) -> Result<String, String> {
    let text = raw.trim().replace('\\', "/");
    if text.is_empty() {
        return Ok(String::new());
    }
    // 盘符（`C:`）与 UNC（`//server/share`）都是绝对路径，不属于「挂载点内」
    if text.starts_with("//") || text.contains(':') {
        return Err("子路径必须是相对路径，不能带盘符或网络前缀".into());
    }
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err("子路径不能包含 `..`".into()),
            "~" => return Err("子路径不能使用 `~`".into()),
            other => parts.push(other),
        }
    }
    Ok(parts.join("/"))
}

/// 把「挂载点 id + 子路径」解析成可落盘的目录。
///
/// 返回（解析成功的根，逐条问题说明）。找不到的挂载点、只读挂载点、非法子路径
/// 都只跳过并给出原因 —— 一个坏条目不应当让整份配置失效，用户还能在页面上改。
pub fn resolve_roots(
    mounts: &crate::core::path_guard::MountSet,
    specs: &[RootSpec],
) -> (Vec<DownloadRoot>, Vec<String>) {
    let mut roots = Vec::new();
    let mut warnings = Vec::new();
    for spec in specs {
        let Some(entry) = mounts
            .mounts
            .iter()
            .find(|mount| mount.info.id == spec.mount_id)
        else {
            warnings.push(format!("挂载点 {} 不存在（可能已被移除）", spec.mount_id));
            continue;
        };
        if entry.info.readonly {
            warnings.push(format!("挂载点 {} 是只读的", entry.info.name));
            continue;
        }
        let rel = match normalize_rel(&spec.rel) {
            Ok(rel) => rel,
            Err(err) => {
                warnings.push(format!("{}：{err}", entry.info.name));
                continue;
            }
        };
        let Some(root) = entry.root.as_ref() else {
            // 掉线挂载点保留条目：用户能在设置里看到它，插回硬盘即恢复，
            // 不必重新填一遍
            roots.push(DownloadRoot {
                mount_id: entry.info.id.clone(),
                mount_name: entry.info.name.clone(),
                rel,
                path: PathBuf::from(&entry.info.path),
                online: false,
            });
            continue;
        };
        let path = if rel.is_empty() {
            root.clone()
        } else {
            root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
        };
        // 剥掉 Windows canonicalize 的 `\\?\` 前缀：这个路径会作为 RPC `dir`
        // 回给客户端、也会在页面上当默认值，verbatim 形式对第三方客户端不友好
        let path = PathBuf::from(crate::core::fs::normalize_display(&path));
        roots.push(DownloadRoot {
            mount_id: entry.info.id.clone(),
            mount_name: entry.info.name.clone(),
            rel,
            path,
            online: true,
        });
    }
    (roots, warnings)
}

/// 没有配置时给一个动态默认：优先程序目录下的 `downloads`，否则退回第一个
/// 在线、可写的挂载点下的 `downloads`。
///
/// 「程序目录优先」只在二进制所在目录确实落在某个在线可写挂载点内时成立，
/// 这样它既能被文件管理看到、也能写成合法的挂载点子路径；装到只读目录或
/// 挂载点之外（`/usr/bin`、容器只读层等）时自动回退。下载始终落在子目录，
/// 不与二进制、`config.toml`、`data/` 混放。
///
/// 只作为运行时默认（库里没值时的解析结果），不写库；每次启动按当前挂载点
/// 重新计算。用户只有真正点了「保存目录」才会把它落库。
pub fn default_root_spec(mounts: &crate::core::path_guard::MountSet) -> Option<RootSpec> {
    program_dir_root_spec(mounts).or_else(|| first_writable_root_spec(mounts))
}

/// 二进制所在目录位于某个在线可写挂载点内时，返回 `<程序目录>/downloads`
/// 对应的挂载点子路径；否则返回 `None` 交给调用方回退。
fn program_dir_root_spec(mounts: &crate::core::path_guard::MountSet) -> Option<RootSpec> {
    let exe_dir = std::fs::canonicalize(crate::core::config::runtime_dir()).ok()?;
    let mount = mounts.mount_of(&exe_dir)?;
    if mount.info.readonly {
        return None;
    }
    let root = mount.root.as_ref()?;
    let rel_dir = rel_under(
        &crate::core::fs::normalize_display(root),
        &crate::core::fs::normalize_display(&exe_dir),
    )?;
    let rel = normalize_rel(&rel_dir).ok()?;
    let rel = if rel.is_empty() {
        "downloads".to_string()
    } else {
        format!("{rel}/downloads")
    };
    Some(RootSpec {
        mount_id: mount.info.id.clone(),
        rel,
    })
}

/// 最后一个兜底：第一个在线、可写的挂载点下的 `downloads`。
fn first_writable_root_spec(mounts: &crate::core::path_guard::MountSet) -> Option<RootSpec> {
    mounts
        .mounts
        .iter()
        .find(|mount| mount.root.is_some() && !mount.info.readonly)
        .map(|mount| RootSpec {
            mount_id: mount.info.id.clone(),
            rel: "downloads".to_string(),
        })
}

/// `path` 相对 `base` 的剩余部分（纯文本比较，Windows 大小写不敏感）。
///
/// 只用于把旧配置里的绝对路径映射成挂载点子路径；真正的归属校验仍走
/// `path_guard` 的 canonicalize 口径。
fn rel_under(base: &str, path: &str) -> Option<String> {
    let base = base.replace('\\', "/");
    let base = base.trim_end_matches('/');
    let path = path.replace('\\', "/");
    let path = path.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    if path.eq_ignore_ascii_case(base) {
        return Some(String::new());
    }
    if path.get(..base.len())?.eq_ignore_ascii_case(base)
        && path.as_bytes().get(base.len()) == Some(&b'/')
    {
        return path.get(base.len() + 1..).map(str::to_string);
    }
    None
}

/// 旧配置 `[download].roots`（绝对路径）→ 挂载点子路径（一次性种子）。
///
/// 映射不上的条目直接丢弃并给原因：v4.9.37 起下载目录必须在挂载点内，
/// 否则下完的文件在文件管理里根本看不见。
pub fn seed_root_specs(
    configured: &[String],
    mounts: &crate::core::path_guard::MountSet,
) -> (Vec<RootSpec>, Vec<String>) {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    for raw in configured {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Some(entry) = mounts.find_by_path_text(raw) else {
            warnings.push(format!("{raw} 不属于任何挂载点，已忽略"));
            continue;
        };
        let rel = match rel_under(&entry.info.path, raw) {
            Some(rel) => match normalize_rel(&rel) {
                Ok(rel) => rel,
                Err(err) => {
                    warnings.push(format!("{raw}：{err}"));
                    continue;
                }
            },
            None => {
                warnings.push(format!("{raw} 无法转换为挂载点内路径，已忽略"));
                continue;
            }
        };
        specs.push(RootSpec {
            mount_id: entry.info.id.clone(),
            rel,
        });
    }
    (specs, warnings)
}

/// `remove_task` 的结果：任务一定被移除，文件删除是尽力而为，失败不回滚任务。
#[derive(Debug, Default)]
pub struct RemoveOutcome {
    pub gid: String,
    /// 真正删掉的文件数（HTTP 任务的 `.aria2` 控制文件也算一个）
    pub deleted_files: usize,
    /// 删不掉 / 不敢删的路径，交给前端提示
    pub failed_files: Vec<String>,
}

/// 下载引擎。AppState 以 `Arc<DownloadManager>` 持有。
pub struct DownloadManager {
    http: reqwest::Client,
    /// RPC 密钥（`token:<secret>` 鉴权）。可在运行中替换：前端「刷新密钥」写库
    /// 之后直接换内存值，旧密钥下一个请求即失效，不需要重启（v4.9.36）。
    secret: Arc<RwLock<String>>,
    /// 允许落盘的根白名单（挂载点子路径，v4.9.37）。运行中可整体替换：
    /// 页面保存目录后写库 + 换内存，下一个任务即生效，不需要重启。
    roots: Arc<RwLock<Vec<DownloadRoot>>>,
    /// BT Tracker 生效列表（手动 + 已启用订阅源缓存合并；见 `core::tracker_sync`）。
    /// 语义同 aria2 的 `bt-tracker`：追加到每个**新**任务的 announce 列表；
    /// 运行中可整体替换，下一个任务即生效。
    trackers: Arc<RwLock<Vec<String>>>,
    /// 每任务最大连接数
    pub segments: usize,
    /// `[download].enable=false` 时为 false：RPC handler 直接 404，无协议暴露面
    enabled: bool,
    /// 全局并发任务上限（aria2 max-concurrent-downloads）
    max_concurrent: Arc<Semaphore>,
    max_concurrent_count: usize,
    tasks: Mutex<TaskMap>,
    events: broadcast::Sender<(String, Event)>,
    /// BitTorrent 后端；放进 RwLock 是为了 port 变更时原地重建会话，
    /// 不必重启整个进程。`[download].enable_bt=false` 时为 None。
    bt: Arc<RwLock<Option<Arc<BtEngine>>>>,
    /// 最近一次 BT 会话启动/重建失败原因（页面展示，避免静默降级）
    bt_error: Arc<RwLock<Option<String>>>,
}

/// 协议层错误（JSON-RPC fault）
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn unknown_gid(gid: &str) -> RpcError {
    RpcError::new(2, format!("Cannot get download information: GID {gid}"))
}

/// 常量时间字节比较（`secret_matches` 用；长度不等直接驳回）。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

/// aria2 的 offset / num 窗口语义（纯函数，便于断言）。
///
/// 正 offset：`[offset, offset + num)`，**正序**返回。
/// 负 offset：`-1` 指队尾最后一个，`-2` 指倒数第二个，依此类推，并且
/// **倒序**返回（aria2 手册的例子：A,B,C 时 `tellWaiting(-1, 2)` → `["C","B"]`）。
/// AriaNg 拉「已完成 / 已停止」页用的正是 `-1, 1000` —— 只收无符号 offset 时
/// 这个请求会直接报错，页面就空了（v4.9.58）。
///
/// `tellWaiting()` 的顺序就是队列顺序；`tellStopped()` 内部是**最新在前**，
/// 而 aria2 的 offset 以「最早停止的」为 0，所以先反转成最早在前。
fn window_slice(
    mut full: Vec<serde_json::Value>,
    list: WindowList,
    offset: i64,
    num: usize,
) -> Vec<serde_json::Value> {
    if matches!(list, WindowList::Stopped) {
        full.reverse();
    }
    if offset < 0 {
        let back = offset.unsigned_abs() as usize;
        if back == 0 || back > full.len() {
            return Vec::new();
        }
        let start = full.len() - back;
        let take = if num == 0 { usize::MAX } else { num };
        return full[..=start].iter().rev().take(take).cloned().collect();
    }
    let offset = offset as usize;
    if offset >= full.len() {
        return Vec::new();
    }
    full.drain(..offset);
    if num == 0 {
        return full;
    }
    full.truncate(num);
    full
}

/// tellWaiting / tellStopped 的选择
#[derive(Debug, Clone, Copy)]
pub enum WindowList {
    Waiting,
    Stopped,
}

/// 驱动协程的窄依赖（避免 DownloadManager 自环）
#[derive(Clone)]
struct EngineHandle {
    http: reqwest::Client,
    max_concurrent: Arc<Semaphore>,
    events: broadcast::Sender<(String, Event)>,
    segments: usize,
}

enum FailKind {
    Cancelled,
    Failed(u32, String),
}

type TaskOutcome = Result<(), FailKind>;

/// 探测拿到的那几项：总长 / 是否支持 Range / ETag
struct RemoteInfo {
    total: Option<u64>,
    accept_ranges: bool,
    etag: Option<String>,
}

/// 重定向跳数上限（aria2 默认 5，浏览器 20，这里取中间偏宽的值）
const MAX_REDIRECTS: usize = 10;

/// 只在本次任务链里生效的 Cookie 容器。
///
/// 站点在 302 跳转页上种 Cookie、到 CDN 那一跳才校验，是防盗链的常见形态
/// （短链 → 对象存储尤其多）。原版 aria2 有 CookieStorage 会照做，而 reqwest
/// 的自动跟随只会删掉敏感头、不会吸收 `Set-Cookie`。这里按任务维度收一遍，
/// 重定向的下一跳与后续分段请求都带上，不落盘、不跨任务共享。
#[derive(Clone, Default)]
struct TaskCookies(Vec<(String, String)>);

impl TaskCookies {
    fn absorb(&mut self, headers: &reqwest::header::HeaderMap) {
        for raw in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(text) = raw.to_str() else { continue };
            let Some(pair) = text.split(';').next() else {
                continue;
            };
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim().to_owned(), value.trim().to_owned());
            if name.is_empty() {
                continue;
            }
            self.0.retain(|(existing, _)| existing != &name);
            self.0.push((name, value));
        }
    }

    /// 插件显式传来的 Cookie 优先，站点后种的只补齐缺的那几项。
    fn apply(&self, headers: &mut reqwest::header::HeaderMap) {
        if self.0.is_empty() {
            return;
        }
        let mut cookie = headers
            .get(reqwest::header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        for (name, value) in &self.0 {
            let prefix = format!("{name}=");
            if cookie
                .split(';')
                .any(|part| part.trim_start().starts_with(&prefix))
            {
                continue;
            }
            if !cookie.is_empty() {
                cookie.push_str("; ");
            }
            cookie.push_str(&format!("{name}={value}"));
        }
        if let Ok(parsed) = reqwest::header::HeaderValue::from_str(&cookie) {
            headers.insert(reqwest::header::COOKIE, parsed);
        }
    }
}

/// 拒绝响应归成「能自救 / 不能自救」两类，别把一整页 HTML 甩给用户。
struct RejectDetail {
    /// 命中已知反爬形态时，用诊断结论替换 401/403 那句泛泛的猜测
    reason: Option<String>,
    /// 其它站点：剥掉标签后的原文摘录
    excerpt: Option<String>,
}

/// 小于这个尺寸就别分段了：多连接握手比单流更贵，还多挨几次 WAF 检查。
const MIN_SPLIT_BYTES: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// 控制文件（断点续传）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedControl {
    #[allow(dead_code)]
    gid: String,
    #[allow(dead_code)]
    url: String,
    total: u64,
    etag: Option<String>,
    segments: Vec<SegmentState>,
}

#[cfg(test)]
mod tests;
