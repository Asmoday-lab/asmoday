//! 下载页的 REST 接口（v4.9.31，设计文档 3.10）。
//!
//! 为什么在 `/jsonrpc` 之外再开一层：RPC 用 `token:<secret>` 鉴权、不走 Cookie
//! 会话，密钥不能塞进浏览器；而下载引擎是**一级功能**（与文件管理、媒体库同级），
//! 页面必须能用登录态直接读写任务。于是：
//!
//! - `/jsonrpc` 保持 aria2 契约不变，供 AriaNg 等外部客户端；
//! - `/api/downloads*` 是同一份 `DownloadManager` 的会话内视图，字段沿用
//!   aria2 的 `task_json`（少一套序列化），额外补 `name` / `kind` 给列表用。
//!
//! 引擎级配置（开关 / 分段数 / 端口）**不在**这里改：它们由 `[download]` 决定，
//! 且是启动时快照，改了必须重启 —— 页面只读回显，改动走 `/api/config` +
//! 「重启生效」提示（见 `engine` 的 `restart_required`）。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::AdminUser;
use crate::AppState;
use crate::core::bt::TorrentSource;
use crate::core::download::RpcError;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    crate::api::error::detail(status, message)
}

/// JSON-RPC fault → HTTP。未找到 GID 归 404，其余归 400（都是参数/状态类问题）。
fn rpc_error(err: RpcError) -> Response {
    let status = if err.message.contains("Cannot get download information") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    error(status, err.message)
}

fn disabled() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "下载引擎未启用（config.toml 的 [download].enable = false）",
    )
}

/// 给 aria2 形状的任务补两个列表用的字段。
///
/// `name`：BT 取 `bittorrent.info.name`（种子名），HTTP 取落盘文件名的最后一段。
/// 元信息还没解析出来的 magnet 会是空串 —— 前端按 GID 兜底显示，不要编名字。
fn decorate(mut task: Value) -> Value {
    let name = task
        .pointer("/bittorrent/info/name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| {
            task.pointer("/files/0/path")
                .and_then(Value::as_str)
                .and_then(|path| path.rsplit(['/', '\\']).next())
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let kind = if task.get("bittorrent").is_some() {
        "bt"
    } else {
        "http"
    };
    if let Some(map) = task.as_object_mut() {
        map.insert("name".into(), name.into());
        map.insert("kind".into(), kind.into());
    }
    task
}

/// GET /api/downloads：任务快照 + 全局统计（页面每秒轮询这一个接口）
pub async fn snapshot(State(state): State<AppState>, _admin: AdminUser) -> Response {
    let manager = &state.downloads;
    if !manager.enabled() {
        return Json(json!({ "enabled": false, "bt": false, "tasks": null })).into_response();
    }
    let decorate_all =
        |list: Vec<Value>| -> Vec<Value> { list.into_iter().map(decorate).collect() };
    Json(json!({
        "enabled": true,
        "bt": manager.bt_enabled(),
        "global": manager.global_stat().await,
        "tasks": {
            "active": decorate_all(manager.tell_active().await),
            "waiting": decorate_all(manager.tell_waiting().await),
            "stopped": decorate_all(manager.tell_stopped().await),
        },
    }))
    .into_response()
}

/// GET /api/downloads/engine：引擎参数 + RPC 接入信息
///
/// `roots` 是「挂载点 + 子路径」的解析结果（v4.9.37）：`label` 给页面显示
/// （`电影 / downloads`），`path` 只留给新建下载对话框当 `dir` 的默认值，
/// 界面上不渲染完整绝对路径。`rpc_secret` 只在这条管理端点返回：页面要把它
/// 显示给用户去填 AriaNg（可显隐、可复制）。密钥存放在 `settings`（v4.9.36），
/// **唯一写入点**是下面的 `rotate_secret` —— 前端刷新，没有手填入口。
pub async fn engine(State(state): State<AppState>, _admin: AdminUser) -> Response {
    let manager = &state.downloads;
    let roots: Vec<Value> = manager
        .roots()
        .iter()
        .map(|root| {
            json!({
                "mount_id": root.mount_id,
                "mount_name": root.mount_name,
                "rel": root.rel,
                "label": root.label(),
                "path": root.path.display().to_string(),
                "online": root.online,
            })
        })
        .collect();
    let tracker_manual: Vec<String> = state
        .tracker_state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .manual
        .clone();
    Json(json!({
        "enabled": manager.enabled(),
        "bt": manager.bt_enabled(),
        "bt_port": manager.bt_listen_port(),
        "segments": manager.segments,
        "max_concurrent": manager.max_concurrent(),
        "roots": roots,
        // 追加到新任务 announce 列表的 Tracker（aria2 bt-tracker 语义，v4.9.39）
        "trackers": manager.trackers(),
        // 手动列表（文本框编辑的那份）与订阅源状态；生效列表见上面的 trackers
        "tracker_manual": tracker_manual,
        "tracker_sync": tracker_sync_json(&state),
        "rpc_path": "/jsonrpc",
        // 以下各项是启动时快照，改配置必须重启（页面据此打「重启生效」标记）。
        // `roots` 不在其中：它走 POST /api/downloads/roots 热替换（v4.9.37）。
        "restart_required": ["enable", "segments", "max_concurrent", "enable_bt",
                             "bt_listen_port_min", "bt_listen_port_max", "bt_disable_dht"],
        "rpc_secret": if manager.enabled() {
            manager.secret()
        } else {
            String::new()
        },
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RootsRequest {
    pub roots: Vec<crate::core::download::RootSpec>,
}

/// POST /api/downloads/roots：改「允许的保存目录」（v4.9.37）
///
/// 只接受「挂载点 id + 相对子路径」：下载目录必须落在文件管理的挂载点内，
/// 否则下完的文件在 asmoday 里看不见。写库 + 换内存，**立即生效**，不重启。
/// 目录不存在时自动创建（`downloads` 这类子路径不必先手动建）。启动时不再
/// 预建默认下载目录：新建只在用户保存这里或任务实际落盘前按需进行。
pub async fn set_roots(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(body): Json<RootsRequest>,
) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    if body.roots.is_empty() {
        return error(StatusCode::BAD_REQUEST, "至少保留一个保存目录");
    }
    let mounts = super::files::mounts_for(&state).await;
    let (roots, warnings) = crate::core::download::resolve_roots(&mounts, &body.roots);
    if roots.is_empty() {
        let detail = if warnings.is_empty() {
            "没有可用的挂载点目录".to_string()
        } else {
            warnings.join("；")
        };
        return error(StatusCode::BAD_REQUEST, detail);
    }
    // 只给在线条目建目录：掉线挂载点保持原样，插回设备后自动可用
    for root in roots.iter().filter(|root| root.online) {
        if let Err(err) = tokio::fs::create_dir_all(&root.path).await {
            return error(
                StatusCode::BAD_REQUEST,
                format!("创建目录 {} 失败：{err}", root.path.display()),
            );
        }
    }
    let specs: Vec<_> = roots.iter().map(|root| root.spec()).collect();
    let encoded = match serde_json::to_string(&specs) {
        Ok(encoded) => encoded,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    // 先落库再换内存：写失败就整体失败，避免「这次生效、重启回旧值」
    if let Err(err) = state
        .auth
        .put_setting(crate::core::download::ROOTS_SETTING, &encoded)
    {
        return error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    state.downloads.replace_roots(roots.clone());
    crate::log_info!(
        "download roots updated ({} entries, effective immediately)",
        roots.len()
    );
    Json(json!({ "status": "ok", "roots": roots, "warnings": warnings })).into_response()
}

/// POST /api/downloads/secret：刷新 RPC 密钥（v4.9.36）
///
/// 立即生效、无需重启：先写 `settings`（重启后仍是新值），再换内存里的
/// 当前值。旧 `token:<secret>` 下一次请求就是 401，已配置的 AriaNg 需要重填。
/// 只影响 `/jsonrpc` 的外部客户端——页面的 `/api/downloads*` 走 Cookie 会话，
/// 不依赖这个密钥。旧 `<data>/download_rpc_secret` 文件不再读取也不再写入。
pub async fn rotate_secret(State(state): State<AppState>, _admin: AdminUser) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    let secret = crate::core::auth::random_password();
    // 先落库：写失败就整个失败，避免「内存换了但重启回到旧值」这种半状态
    if let Err(err) = state
        .auth
        .put_setting(crate::core::download::RPC_SECRET_SETTING, &secret)
    {
        return error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    state.downloads.replace_secret(secret.clone());
    crate::log_info!("download RPC secret rotated (old token invalidated)");
    Json(json!({ "status": "ok", "rpc_secret": secret })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct TrackersRequest {
    /// 允许混写分隔符（换行 / 逗号 / 空格），前端是一行一个
    pub trackers: Vec<String>,
}

/// 把一组 Tracker 原文保存为手动列表：写库 + 更新内存状态 + 重算生效列表。
///
/// 页面「保存 Tracker」与 aria2 RPC 的 `bt-tracker` 共用这一条路径；订阅缓存
/// 不在这里改，生效列表由 `merge_effective` 重新合并。
pub(crate) fn save_manual_trackers(
    state: &AppState,
    raw: &[String],
) -> Result<crate::core::download::TrackersUpdate, String> {
    let update = crate::core::download::normalize_trackers(raw);
    let encoded = serde_json::to_string(&update.trackers)
        .map_err(|err| format!("encode trackers failed: {err}"))?;
    state
        .auth
        .put_setting(crate::core::download::TRACKERS_SETTING, &encoded)?;
    {
        let mut guard = state
            .tracker_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.manual = update.trackers.clone();
        let effective = crate::core::tracker_sync::merge_effective(&guard.manual, &guard.subs);
        // 在持有状态写锁时替换生效列表：避免并发保存/更新按相反顺序落库，
        // 把较新的列表覆盖成旧的（替换只拿管理器自己的锁，不会反向等状态锁）。
        state.downloads.replace_trackers(effective);
    }
    Ok(update)
}

/// 引擎接口与订阅操作共用的状态视图（源列表、自动更新开关、计数）。
fn tracker_sync_json(state: &AppState) -> Value {
    let (sources, custom_url, auto_update, interval_hours, last_check, manual_count) = {
        let guard = state
            .tracker_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let subs = &guard.subs;
        let mut sources: Vec<Value> = crate::core::tracker_sync::TRACKER_SOURCES
            .iter()
            .map(|preset| {
                let cache = subs.caches.get(preset.id);
                json!({
                    "id": preset.id,
                    "name": preset.name,
                    "enabled": subs.is_enabled(preset.id),
                    "count": cache.map(|item| item.entries.len()).unwrap_or(0),
                    "fetched_at": cache.and_then(|item| item.fetched_at),
                    "error": cache.and_then(|item| item.error.as_deref()),
                })
            })
            .collect();
        let custom_cache = subs.caches.get(crate::core::tracker_sync::CUSTOM_SOURCE_ID);
        sources.push(json!({
            "id": crate::core::tracker_sync::CUSTOM_SOURCE_ID,
            "name": crate::core::tracker_sync::CUSTOM_SOURCE_NAME,
            "enabled": subs.custom_enabled(),
            "count": custom_cache.map(|item| item.entries.len()).unwrap_or(0),
            "fetched_at": custom_cache.and_then(|item| item.fetched_at),
            "error": custom_cache.and_then(|item| item.error.as_deref()),
        }));
        (
            sources,
            subs.custom_url.clone(),
            subs.auto_update,
            subs.interval_hours,
            subs.last_check,
            guard.manual.len(),
        )
    };
    json!({
        "sources": sources,
        "custom_url": custom_url,
        "auto_update": auto_update,
        "interval_hours": interval_hours,
        "last_check": last_check,
        "manual_count": manual_count,
        "effective_count": state.downloads.trackers().len(),
    })
}

/// 源 id → 展示名（错误提示里不直接露内部 id）。
fn source_name(id: &str) -> &'static str {
    if id == crate::core::tracker_sync::CUSTOM_SOURCE_ID {
        return crate::core::tracker_sync::CUSTOM_SOURCE_NAME;
    }
    crate::core::tracker_sync::TRACKER_SOURCES
        .iter()
        .find(|preset| preset.id == id)
        .map(|preset| preset.name)
        .unwrap_or("未知源")
}

/// POST /api/downloads/trackers：改手动 Tracker 列表（v4.9.39 起；之后与订阅合并）。
///
/// 手动列表与启用的订阅源缓存去重合并后成为生效列表，追加到每个**新**任务的
/// announce 列表；运行中的任务不追溯——librqbit 在加种子时就把 tracker 轮询流
/// 建好了，没有运行时增删接口（aria2 的 `bt-tracker` 也只作用于之后添加的种子）。
pub async fn set_trackers(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(body): Json<TrackersRequest>,
) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    if !state.downloads.bt_enabled() {
        return error(
            StatusCode::BAD_REQUEST,
            "BitTorrent 未启用（config.toml 的 [download].enable_bt = false）",
        );
    }
    let update = match save_manual_trackers(&state, &body.trackers) {
        Ok(update) => update,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let effective = state.downloads.trackers();
    crate::log_info!(
        "download trackers updated ({} manual entries, {} effective, applies to new torrents)",
        update.trackers.len(),
        effective.len()
    );
    Json(json!({
        "status": "ok",
        "trackers": effective,
        "tracker_manual": update.trackers,
        "tracker_sync": tracker_sync_json(&state),
        "rejected": update.rejected,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct TrackerSyncRequest {
    /// 勾选的源 id（内置源 + `custom`，未知 id 返回 400）
    #[serde(default)]
    pub enabled: Vec<String>,
    #[serde(default)]
    pub auto_update: bool,
    /// 省略时保留原值；允许 1~720 小时
    #[serde(default)]
    pub interval_hours: Option<u32>,
    /// 自定义订阅地址（单 URL）；省略时保留原值，空串表示清除
    #[serde(default)]
    pub custom_url: Option<String>,
}

/// POST /api/downloads/tracker-sync：保存 Tracker 订阅源开关、自动更新与间隔。
///
/// 只改配置并重算生效列表（有缓存就立刻参与合并），**不会触发联网**；
/// 要抓取走 `/api/downloads/tracker-sync/update` 或后台自动更新任务。
pub async fn set_tracker_sync(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(body): Json<TrackerSyncRequest>,
) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    if !state.downloads.bt_enabled() {
        return error(
            StatusCode::BAD_REQUEST,
            "BitTorrent 未启用（config.toml 的 [download].enable_bt = false）",
        );
    }
    for id in &body.enabled {
        let is_builtin = crate::core::tracker_sync::TRACKER_SOURCES
            .iter()
            .any(|preset| preset.id == id);
        if !is_builtin && id != crate::core::tracker_sync::CUSTOM_SOURCE_ID {
            return error(StatusCode::BAD_REQUEST, format!("未知的 Tracker 源：{id}"));
        }
    }
    if let Some(hours) = body.interval_hours {
        let range = crate::core::tracker_sync::MIN_INTERVAL_HOURS
            ..=crate::core::tracker_sync::MAX_INTERVAL_HOURS;
        if !range.contains(&hours) {
            return error(
                StatusCode::BAD_REQUEST,
                format!(
                    "自动更新间隔必须在 {}~{} 小时之间",
                    crate::core::tracker_sync::MIN_INTERVAL_HOURS,
                    crate::core::tracker_sync::MAX_INTERVAL_HOURS
                ),
            );
        }
    }
    let requested_custom_url = match body.custom_url.as_deref() {
        Some(raw) => match crate::core::tracker_sync::normalize_custom_url(raw) {
            Ok(url) => Some(url),
            Err(err) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("自定义订阅地址无效：{err}"),
                );
            }
        },
        None => None,
    };
    let _guard = state.tracker_sync_lock.lock().await;
    let (mut next, manual, has_missing_cache) = {
        let guard = state
            .tracker_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next = guard.subs.clone();
        if let Some(url) = requested_custom_url
            && url != next.custom_url
        {
            // 换了地址：旧缓存属于旧地址，不能继续参与合并
            next.caches
                .remove(crate::core::tracker_sync::CUSTOM_SOURCE_ID);
            next.custom_url = url;
        }
        let custom_requested = body
            .enabled
            .iter()
            .any(|id| id == crate::core::tracker_sync::CUSTOM_SOURCE_ID);
        if custom_requested && next.custom_url.is_empty() {
            return error(StatusCode::BAD_REQUEST, "请先填写自定义订阅地址");
        }
        let mut new_enabled: Vec<String> = crate::core::tracker_sync::TRACKER_SOURCES
            .iter()
            .filter(|preset| body.enabled.iter().any(|id| id == preset.id))
            .map(|preset| preset.id.to_string())
            .collect();
        if custom_requested {
            new_enabled.push(crate::core::tracker_sync::CUSTOM_SOURCE_ID.to_string());
        }
        next.enabled = new_enabled;
        next.auto_update = body.auto_update;
        if let Some(hours) = body.interval_hours {
            next.interval_hours = hours;
        }
        let mut has_missing_cache = false;
        for id in &next.enabled {
            let cache = next.caches.get(id);
            let fetched = cache.and_then(|item| item.fetched_at);
            if fetched.is_none() {
                has_missing_cache = true;
                break;
            }
        }
        (next, guard.manual.clone(), has_missing_cache)
    };
    if has_missing_cache && next.auto_update {
        // 已启用的源里还有从没成功过的：清掉到期时间，让自动更新下一轮就抓一次
        next.last_check = None;
    }
    let next = next.sanitize();
    let encoded = match next.to_json() {
        Ok(encoded) => encoded,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    if let Err(err) = state
        .auth
        .put_setting(crate::core::tracker_sync::SYNC_SETTING, &encoded)
    {
        return error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    let enabled_count = next.enabled.len();
    let auto_update = next.auto_update;
    let interval_hours = next.interval_hours;
    let effective = {
        let mut guard = state
            .tracker_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.subs = next;
        let effective = crate::core::tracker_sync::merge_effective(&guard.manual, &guard.subs);
        state.downloads.replace_trackers(effective.clone());
        effective
    };
    crate::log_info!(
        "tracker sync settings updated ({} source(s) enabled, auto_update={}, interval={}h)",
        enabled_count,
        auto_update,
        interval_hours
    );
    Json(json!({
        "status": "ok",
        "trackers": effective,
        "tracker_manual": manual,
        "tracker_sync": tracker_sync_json(&state),
    }))
    .into_response()
}

/// 立即更新时单个源的失败原因。
#[derive(Debug, Clone)]
pub struct TrackerSourceFailure {
    pub id: String,
    pub message: String,
}

/// 一次 Tracker 订阅更新（手动或自动）的结果；自动检查未到期时两条列表都为空。
#[derive(Debug, Clone)]
pub struct TrackerUpdateOutcome {
    pub updated: Vec<String>,
    pub failed: Vec<TrackerSourceFailure>,
}

/// 抓取所有已启用的 Tracker 源并写回缓存；`only_if_due` 供后台自动更新使用。
///
/// 串行执行（`tracker_sync_lock`）：同一时刻只跑一次抓取，避免手动「立即更新」
/// 与后台任务撞车、互相覆盖写入。抓取结束后按最新手动列表重算生效列表；
/// 单源失败保留上次成功缓存并记下错误，全部失败也不清空已有列表。
pub(crate) async fn run_tracker_update(
    state: &AppState,
    only_if_due: bool,
) -> Result<TrackerUpdateOutcome, String> {
    let _guard = state.tracker_sync_lock.lock().await;
    let current = state
        .tracker_state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .subs
        .clone();
    let enabled = current.enabled_presets();
    let custom_enabled = current.custom_enabled();
    if enabled.is_empty() && !custom_enabled {
        if only_if_due {
            // 自动检查与用户在锁外刚取消勾选之间可能夹着一次变更：安静跳过
            return Ok(TrackerUpdateOutcome {
                updated: Vec::new(),
                failed: Vec::new(),
            });
        }
        return Err("请先勾选至少一个 Tracker 源".to_string());
    }
    let now = crate::core::tracker_sync::now_unix();
    if only_if_due && (!current.auto_update || !current.is_due(now)) {
        return Ok(TrackerUpdateOutcome {
            updated: Vec::new(),
            failed: Vec::new(),
        });
    }
    let fetcher = crate::core::tracker_sync::TrackerFetcher::new()?;
    let mut next = current;
    let mut updated = Vec::new();
    let mut failed = Vec::new();
    for preset in enabled {
        match fetcher.fetch(preset).await {
            Ok(entries) => {
                let cache = next.caches.entry(preset.id.to_string()).or_default();
                cache.entries = entries;
                cache.fetched_at = Some(now);
                cache.error = None;
                updated.push(preset.id.to_string());
            }
            Err(message) => {
                let cache = next.caches.entry(preset.id.to_string()).or_default();
                cache.error = Some(message.clone());
                failed.push(TrackerSourceFailure {
                    id: preset.id.to_string(),
                    message,
                });
            }
        }
    }
    if custom_enabled {
        let custom_id = crate::core::tracker_sync::CUSTOM_SOURCE_ID;
        let custom_url = next.custom_url.clone();
        match fetcher.fetch_url(&custom_url).await {
            Ok(entries) => {
                let cache = next.caches.entry(custom_id.to_string()).or_default();
                cache.entries = entries;
                cache.fetched_at = Some(now);
                cache.error = None;
                updated.push(custom_id.to_string());
            }
            Err(message) => {
                let cache = next.caches.entry(custom_id.to_string()).or_default();
                cache.error = Some(message.clone());
                failed.push(TrackerSourceFailure {
                    id: custom_id.to_string(),
                    message,
                });
            }
        }
    }
    next.last_check = Some(now);
    let encoded = next.to_json()?;
    state
        .auth
        .put_setting(crate::core::tracker_sync::SYNC_SETTING, &encoded)?;
    let effective_len = {
        let mut guard = state
            .tracker_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.subs = next;
        let effective = crate::core::tracker_sync::merge_effective(&guard.manual, &guard.subs);
        let len = effective.len();
        state.downloads.replace_trackers(effective);
        len
    };
    for failure in &failed {
        crate::log_warn!(
            "tracker sync failed for {}: {}",
            failure.id,
            failure.message
        );
    }
    crate::log_info!(
        "tracker sync finished: {} updated, {} failed, {} effective tracker(s)",
        updated.len(),
        failed.len(),
        effective_len
    );
    Ok(TrackerUpdateOutcome { updated, failed })
}

/// POST /api/downloads/tracker-sync/update：立即抓取所有已启用的订阅源。
pub async fn update_tracker_sync(State(state): State<AppState>, _admin: AdminUser) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    if !state.downloads.bt_enabled() {
        return error(
            StatusCode::BAD_REQUEST,
            "BitTorrent 未启用（config.toml 的 [download].enable_bt = false）",
        );
    }
    let outcome = match run_tracker_update(&state, false).await {
        Ok(outcome) => outcome,
        Err(err) => return error(StatusCode::BAD_REQUEST, err),
    };
    if outcome.updated.is_empty() && !outcome.failed.is_empty() {
        let detail = outcome
            .failed
            .iter()
            .map(|failure| format!("{}：{}", source_name(&failure.id), failure.message))
            .collect::<Vec<_>>()
            .join("；");
        return error(
            StatusCode::BAD_GATEWAY,
            format!("Tracker 源更新失败：{detail}"),
        );
    }
    let manual = state
        .tracker_state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .manual
        .clone();
    let failed: Vec<Value> = outcome
        .failed
        .iter()
        .map(|failure| json!({ "id": failure.id, "message": failure.message }))
        .collect();
    Json(json!({
        "status": "ok",
        "updated": outcome.updated,
        "failed": failed,
        "trackers": state.downloads.trackers(),
        "tracker_manual": manual,
        "tracker_sync": tracker_sync_json(&state),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AddUri {
    pub uri: String,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub out: Option<String>,
}

/// POST /api/downloads：按 URI 添加（magnet / 40 位 info hash 自动走 BT）
pub async fn add(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(body): Json<AddUri>,
) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    let uri = body.uri.trim().to_string();
    if uri.is_empty() {
        return error(StatusCode::BAD_REQUEST, "uri 不能为空");
    }
    // 其余字段保持 None：请求头 / referer / 分段覆盖只在 RPC 层开放，
    // 页面没有对应输入，凭空给默认值会把客户端的语义悄悄改掉。
    match state
        .downloads
        .add_uri(
            vec![uri],
            crate::core::download::UriOptions {
                dir: body.dir,
                out: body.out,
                ..Default::default()
            },
        )
        .await
    {
        Ok(gid) => Json(json!({ "gid": gid })).into_response(),
        Err(err) => rpc_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct AddTorrent {
    /// `.torrent` 文件的 base64（前端 FileReader 转，避免 multipart 解析）
    pub torrent: String,
    #[serde(default)]
    pub dir: Option<String>,
}

/// POST /api/downloads/torrents：按种子文件添加
pub async fn add_torrent(
    State(state): State<AppState>,
    _admin: AdminUser,
    Json(body): Json<AddTorrent>,
) -> Response {
    if !state.downloads.enabled() {
        return disabled();
    }
    if !state.downloads.bt_enabled() {
        return error(
            StatusCode::BAD_REQUEST,
            "BitTorrent 未启用（config.toml 的 [download].enable_bt = false）",
        );
    }
    let encoded = body.torrent.trim();
    if encoded.is_empty() {
        return error(StatusCode::BAD_REQUEST, "torrent 不能为空");
    }
    let bytes = match data_encoding::BASE64.decode(encoded.as_bytes()) {
        Ok(bytes) => bytes,
        Err(err) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("种子不是合法 base64：{err}"),
            );
        }
    };
    match state
        .downloads
        .add_torrent(TorrentSource::Bytes(bytes), body.dir, None, None, false)
        .await
    {
        Ok(gid) => Json(json!({ "gid": gid })).into_response(),
        Err(err) => rpc_error(err),
    }
}

/// POST /api/downloads/{gid}/pause
pub async fn pause(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(gid): Path<String>,
) -> Response {
    match state.downloads.pause(&gid).await {
        Ok(gid) => Json(json!({ "gid": gid })).into_response(),
        Err(err) => rpc_error(err),
    }
}

/// POST /api/downloads/{gid}/unpause
pub async fn unpause(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(gid): Path<String>,
) -> Response {
    match state.downloads.unpause(&gid).await {
        Ok(gid) => Json(json!({ "gid": gid })).into_response(),
        Err(err) => rpc_error(err),
    }
}

/// DELETE /api/downloads/{gid}?delete_files=1
///
/// 先按状态停任务/清记录（口径见 `DownloadManager::remove_task`），
/// `delete_files=1` 时再删任务写出来的文件；只删仍在保存目录白名单内的普通文件。
#[derive(Debug, Default, Deserialize)]
pub struct RemoveQuery {
    #[serde(default, deserialize_with = "crate::api::boolish")]
    pub delete_files: Option<bool>,
}

pub async fn remove(
    State(state): State<AppState>,
    _admin: AdminUser,
    Path(gid): Path<String>,
    Query(query): Query<RemoveQuery>,
) -> Response {
    match state
        .downloads
        .remove_task(&gid, query.delete_files.unwrap_or(false))
        .await
    {
        Ok(outcome) => Json(json!({
            "gid": outcome.gid,
            "deletedFiles": outcome.deleted_files,
            "failedFiles": outcome.failed_files,
        }))
        .into_response(),
        Err(err) => rpc_error(err),
    }
}

/// DELETE /api/downloads/stopped：清空已停止（aria2 的 purgeDownloadResult）
pub async fn purge(State(state): State<AppState>, _admin: AdminUser) -> Response {
    let removed = state.downloads.purge().await;
    Json(json!({ "removed": removed.len() })).into_response()
}

#[cfg(test)]
mod tests {
    use super::decorate;

    /// BT：名字取种子名，类型标成 bt（列表据此画图标与标记）
    #[test]
    fn decorate_prefers_torrent_name() {
        let task = serde_json::json!({
            "gid": "a1",
            "status": "active",
            "bittorrent": { "info": { "name": "ubuntu-24.04.iso" } },
            "files": [{ "index": 1, "path": "D://dl//ubuntu-24.04.iso" }],
        });
        let out = decorate(task);
        assert_eq!(out["name"], "ubuntu-24.04.iso");
        assert_eq!(out["kind"], "bt");
    }

    /// HTTP：没有 bittorrent 键，名字取落盘路径的最后一段；
    /// Windows 路径可能带反斜杠，两种分隔符都要认
    #[test]
    fn decorate_uses_basename_for_http() {
        for path in ["/data/downloads/movie.mkv", "D://downloads//movie.mkv"] {
            let task = serde_json::json!({
                "gid": "h1",
                "status": "active",
                "files": [{ "index": 1, "path": path }],
            });
            let out = decorate(task);
            assert_eq!(out["name"], "movie.mkv", "path={path}");
            assert_eq!(out["kind"], "http");
        }
    }

    /// magnet 还没解析出元信息：名字留空（前端按 GID 兜底），不要编一个假名字
    #[test]
    fn decorate_leaves_name_empty_when_unknown() {
        let task = serde_json::json!({
            "gid": "b2",
            "status": "active",
            "bittorrent": { "info": { "name": "" } },
            "files": [{ "index": 1, "path": "" }],
        });
        let out = decorate(task);
        assert_eq!(out["name"], "");
        assert_eq!(out["kind"], "bt");
    }
}
