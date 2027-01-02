//! 配置热重载、原子写盘与副作用应用（设计文档 3.5）。

use super::*;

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
