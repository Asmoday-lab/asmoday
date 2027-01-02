//! DownloadManager 的队列、调度、增删改查与持久化实现。

use super::engine::*;
use super::*;

impl DownloadManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        http: reqwest::Client,
        secret: String,
        roots: Vec<DownloadRoot>,
        segments: usize,
        max_concurrent: usize,
        enabled: bool,
        bt: Option<Arc<BtEngine>>,
    ) -> Self {
        let (events, _) = broadcast::channel(256);
        let max_concurrent_count = max_concurrent.clamp(1, 32);
        Self {
            http,
            secret: Arc::new(RwLock::new(secret)),
            roots: Arc::new(RwLock::new(roots)),
            trackers: Arc::new(RwLock::new(Vec::new())),
            segments: segments.clamp(1, 32),
            enabled,
            max_concurrent: Arc::new(Semaphore::new(max_concurrent_count)),
            max_concurrent_count,
            tasks: Mutex::new(TaskMap::default()),
            events,
            bt: Arc::new(RwLock::new(bt)),
            bt_error: Arc::new(RwLock::new(None)),
        }
    }

    pub(super) fn bt_handle(&self) -> Option<Arc<BtEngine>> {
        self.bt.read().ok().and_then(|slot| slot.clone())
    }

    pub fn set_bt_error(&self, error: Option<String>) {
        if let Ok(mut slot) = self.bt_error.write() {
            *slot = error;
        }
    }

    pub fn bt_error(&self) -> Option<String> {
        self.bt_error.read().ok().and_then(|slot| slot.clone())
    }

    /// 按新配置重建 BT 会话（端口 / enable_bt / DHT 改动热生效，无需重启进程）。
    ///
    /// 有未结束的 BT 任务时拒绝：旧 Session 一丢，任务持有的 `ManagedTorrent`
    /// 句柄就全失效了，不如明确要求先清空任务再切换端口。
    pub async fn restart_bt(
        &self,
        data_dir: &Path,
        ports: Option<std::ops::Range<u16>>,
        disable_dht: bool,
        enabled: bool,
    ) -> Result<Option<u16>, String> {
        {
            let map = self.tasks.lock().await;
            let active_bt = map.tasks.values().any(|handle| {
                handle
                    .state
                    .try_lock()
                    .is_ok_and(|state| state.kind == TaskKind::Torrent && state.bt.is_some())
            });
            if active_bt {
                let err = "有正在运行或做种的 BT 任务，请先移除这些任务再切换端口".to_string();
                self.set_bt_error(Some(err.clone()));
                return Err(err);
            }
        }
        // 先卸旧会话，避免新会话绑同一个端口时被自己占住
        if let Ok(mut slot) = self.bt.write() {
            *slot = None;
        }
        if !enabled {
            self.set_bt_error(None);
            return Ok(None);
        }
        match BtEngine::start(data_dir.to_path_buf(), data_dir, ports, disable_dht).await {
            Ok(engine) => {
                let port = engine.listen_port();
                if let Ok(mut slot) = self.bt.write() {
                    *slot = Some(engine);
                }
                self.set_bt_error(None);
                Ok(port)
            }
            Err(err) => {
                self.set_bt_error(Some(err.clone()));
                Err(err)
            }
        }
    }

    /// BT 后端是否可用（配置开关 + 会话是否起来）
    pub fn bt_enabled(&self) -> bool {
        self.enabled && self.bt_handle().is_some()
    }

    /// 入站 peer 监听端口（未监听时为 None），启动日志用
    pub fn bt_listen_port(&self) -> Option<u16> {
        self.bt_handle().and_then(|bt| bt.listen_port())
    }

    /// 订阅任务事件（WS 通知通道）
    pub fn subscribe(&self) -> broadcast::Receiver<(String, Event)> {
        self.events.subscribe()
    }

    /// RPC 密钥校验（`token:<secret>` 全串比较）
    ///
    /// 常量时间比较：密钥是长期有效的共享凭据，RPC 每秒能打几千次，
    /// `==` 的逐字节提前返回理论上可被统计出前缀。长度不等直接驳回即可
    /// —— 固定 20 位随机串，长度本身不是秘密。
    pub fn secret_matches(&self, token: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(given) = token.strip_prefix("token:") else {
            return false;
        };
        let Ok(secret) = self.secret.read() else {
            return false;
        };
        constant_time_eq(given.as_bytes(), secret.as_bytes())
    }

    /// 引擎是否启用（disabled 时协议层直接 404）
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// RPC 密钥（`/api/downloads/engine` 回显 + 页面复制用）
    pub fn secret(&self) -> String {
        self.secret
            .read()
            .map(|secret| secret.clone())
            .unwrap_or_default()
    }

    /// 运行中替换 RPC 密钥（前端「刷新密钥」；调用方负责先写库）。
    ///
    /// 旧密钥立即失效：`/jsonrpc` 下一次请求就是 401，不需要重启进程。
    pub fn replace_secret(&self, next: String) {
        if let Ok(mut guard) = self.secret.write() {
            *guard = next;
        }
    }

    /// 允许落盘的根白名单（挂载点子路径）。返回快照，调用方不要长期持有。
    pub fn roots(&self) -> Vec<DownloadRoot> {
        self.roots
            .read()
            .map(|roots| roots.clone())
            .unwrap_or_default()
    }

    /// 运行中替换落盘目录（页面保存后调用；调用方负责先写库）。
    ///
    /// 已存在的任务不受影响（它们已经记了自己的 `dir`），新任务按新白名单校验。
    pub fn replace_roots(&self, next: Vec<DownloadRoot>) {
        if let Ok(mut guard) = self.roots.write() {
            *guard = next;
        }
    }

    /// 当前 BT Tracker 列表（追加到新任务 announce 列表的那份）。
    pub fn trackers(&self) -> Vec<String> {
        self.trackers
            .read()
            .map(|trackers| trackers.clone())
            .unwrap_or_default()
    }

    /// 运行中替换 Tracker 列表（页面 / RPC 保存后调用；调用方负责先写库）。
    ///
    /// 只影响之后添加的任务：librqbit 在 `add_torrent` 时就把 tracker 轮询流
    /// 建好了，运行中的种子没有增删入口（aria2 的 `bt-tracker` 也只作用于
    /// 新种子）。
    pub fn replace_trackers(&self, next: Vec<String>) {
        if let Ok(mut guard) = self.trackers.write() {
            *guard = next;
        }
    }

    /// 默认落盘目录：白名单里第一个在线条目
    pub(super) fn default_root_path(&self) -> Option<PathBuf> {
        self.roots()
            .into_iter()
            .find(|root| root.online)
            .map(|root| root.path)
    }

    /// 全局并发上限（创建时快照，改配置需重启）
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent_count
    }

    // -- 目录白名单 ---------------------------------------------------------

    /// 请求目录是否在白名单内；返回（尽量 canonical 的）路径。
    ///
    /// 白名单来源是「挂载点 + 子路径」（v4.9.37），已经过 `resolve_roots` 的
    /// 只读 / 越界校验；这里只做前缀匹配。Windows 大小写不敏感（与挂载点校验
    /// 同口径）；网络路径 canonicalize 可能失败（离线 SMB），失败时按字面量对比。
    pub(super) fn resolve_dir(&self, requested: Option<&str>) -> Result<PathBuf, RpcError> {
        // 掉线挂载点不参与校验：文件根本写不进去，早拒绝比写到一半失败好
        let roots: Vec<DownloadRoot> = self
            .roots()
            .into_iter()
            .filter(|root| root.online)
            .collect();
        if roots.is_empty() {
            return Err(RpcError::new(
                2,
                "no download directory configured; pick a mount point in the downloads page",
            ));
        }
        let raw = match requested {
            Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir.trim()),
            _ => roots[0].path.clone(),
        };
        // 目录不存在时 canonicalize 会失败，随后 normalize 不折叠 `..`，
        // 纯字符串前缀比较会把 `<root>/../evil` 误判成在根内，create_dir_all
        // 就在挂载点外建目录并落盘。显式拒绝 ParentDir，从源头掐断逃逸。
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(RpcError::new(2, "dir must not contain '..' path segments"));
        }
        // 懒创建后目录常常还不存在：按最近的已存在祖先 canonicalize 再拼回剩余段，
        // 中间某级是软链接时也能拿到真实位置，避免 create_dir_all 建到根外。
        let canon = canonical_or_nearest(&raw);
        for root in &roots {
            let root_canon =
                std::fs::canonicalize(&root.path).unwrap_or_else(|_| normalize(&root.path));
            if path_contains(&root_canon, &canon) {
                return Ok(canon);
            }
        }
        // 报错时把允许的根一并列出：插件里配的「下载位置」不在挂载点内是最常见的
        // 一类失败，只说「不在允许范围内」用户无从下手
        let allowed: Vec<String> = roots.iter().map(|root| display_path(&root.path)).collect();
        Err(RpcError::new(
            2,
            format!(
                "dir is not within allowed download roots: {} (allowed: {})",
                canon.display(),
                allowed.join(", ")
            ),
        ))
    }

    // -- 任务生命周期 -------------------------------------------------------

    /// addUri：创建任务并排队。返回 GID。
    ///
    /// `magnet:` 开头（或 40 位 info hash 裸串）走 BitTorrent 分支，
    /// 与 aria2 的 addUri 行为一致 —— 客户端不需要区分调用哪个方法。
    pub async fn add_uri(
        self: &Arc<Self>,
        uris: Vec<String>,
        options: UriOptions,
    ) -> Result<String, RpcError> {
        let UriOptions {
            dir,
            out,
            user_agent,
            referer,
            headers,
            segments: segments_override,
            extra,
        } = options;
        let uri = uris
            .first()
            .cloned()
            .ok_or_else(|| RpcError::new(2, "uris is required"))?;
        if is_torrent_uri(&uri) {
            return self
                .add_torrent(TorrentSource::Magnet(uri), dir, out, None, false)
                .await;
        }
        if !(uri.starts_with("http://") || uri.starts_with("https://")) {
            return Err(RpcError::new(2, "uris must contain an http(s) URL"));
        }
        let dir = self.resolve_dir(dir.as_deref())?;
        // aria2 会替用户建目录；启动时不再批量预建，改为任务要落盘前按需创建
        // （目录可能被用户在文件管理里删掉，下一次任务自动补回来）
        std::fs::create_dir_all(&dir).map_err(|err| {
            RpcError::new(2, format!("cannot create dir {}: {err}", dir.display()))
        })?;

        // `out` 是用户显式指定的名字：aria2 里它优先于 URL 与 Content-Disposition，
        // 且只有它被写进 `getOption` 的回显。自动推导的名字只放 out_name。
        let out_given = out.is_some();
        let filename = match out {
            Some(name) if is_safe_filename(&name) => name,
            Some(name) => {
                return Err(RpcError::new(2, format!("invalid out filename: {name}")));
            }
            None => filename_from_url(&uri),
        };

        // aria2 `RequestGroupMan::isSameFileBeingDownloaded`：已有任务占着同一个
        // 目标路径时，新建任务立刻换名。光靠落盘前检查不够——两个任务同时排队
        // 时文件都还没建，谁都看不见谁。`try_lock` 拿不到就跳过（那些任务正忙，
        // 落盘前的磁盘检查会兜住）。
        let filename = {
            let map = self.tasks.lock().await;
            let taken = |candidate: &str| {
                let target = dir.join(candidate);
                map.tasks.values().any(|other| {
                    other.state.try_lock().is_ok_and(|state| {
                        // 与 aria2 `isSameFileBeingDownloaded` 一致：只看还没定局的
                        // 任务。complete / error / removed 仍留在 map 里供 tellStopped
                        // 查询，把它们算进来会让每次重复下载都凭空多一个 .N。
                        matches!(
                            state.status,
                            Status::Active | Status::Waiting | Status::Paused
                        ) && state.target_path() == target
                    })
                })
            };
            if taken(&filename) {
                (1..10000)
                    .map(|index| renamed_candidate(&filename, index))
                    .find(|candidate| !taken(candidate))
                    .unwrap_or_else(|| filename.clone())
            } else {
                filename
            }
        };

        let options = TaskOptions {
            dir,
            out: out_given.then(|| filename.clone()),
            user_agent,
            referer,
            headers,
            extra,
        };
        let segments = segments_override
            .unwrap_or(self.segments)
            .clamp(1, self.segments.max(1));

        let gid = new_gid();
        let handle = Arc::new(TaskHandle {
            state: Mutex::new(TaskState {
                gid: gid.clone(),
                kind: TaskKind::Http,
                uris: uris.clone(),
                status: Status::Waiting,
                dir: options.dir.clone(),
                out_name: filename,
                total: 0,
                segments: Vec::new(),
                connections: 0,
                error_code: 0,
                error_message: String::new(),
                options,
                name_resolved: false,
                speed_sample: (Instant::now(), 0),
                speed: 0,
                etag: None,
                bt: None,
                bt_completed: 0,
                upload_length: 0,
                upload_speed: 0,
                info_hash: String::new(),
                piece_length: 0,
                num_pieces: 0,
                seeder: false,
                bt_files: Vec::new(),
                bittorrent: None,
            }),
            cancel: std::sync::Mutex::new(CancellationToken::new()),
            purge_files: AtomicBool::new(false),
        });

        {
            let mut map = self.tasks.lock().await;
            map.order.push(gid.clone());
            map.tasks.insert(gid.clone(), handle.clone());
        }

        let engine = EngineHandle {
            http: self.http.clone(),
            max_concurrent: self.max_concurrent.clone(),
            events: self.events.clone(),
            segments,
        };
        let manager = self.clone();
        tokio::spawn(run_task(engine, manager, handle));
        Ok(gid)
    }

    /// addTorrent / addUri(magnet)：创建 BT 任务并排队。返回 GID。
    ///
    /// `only_files` 是 aria2 的 `select-file` 语义（1 基索引），这里已经换成 0 基。
    pub async fn add_torrent(
        self: &Arc<Self>,
        source: TorrentSource,
        dir: Option<String>,
        out: Option<String>,
        only_files: Option<Vec<usize>>,
        paused: bool,
    ) -> Result<String, RpcError> {
        let bt = self
            .bt_handle()
            .ok_or_else(|| RpcError::new(2, "bittorrent is disabled on this server"))?;
        let dir = self.resolve_dir(dir.as_deref())?;
        // aria2 会替用户建目录；librqbit 的 output_folder 要求已存在。
        // 与 HTTP 任务一样按需创建（启动时不再预建保存根）
        std::fs::create_dir_all(&dir).map_err(|err| {
            RpcError::new(2, format!("cannot create dir {}: {err}", dir.display()))
        })?;
        if let Some(name) = &out
            && !is_safe_filename(name)
        {
            return Err(RpcError::new(2, format!("invalid out filename: {name}")));
        }
        // 加会话前先拿到 info hash / 种子名：非法字节在这里就拒绝，
        // magnet 也能立刻有 infoHash（不必等元信息解析）
        let preview = source.preview().map_err(|err| RpcError::new(2, err))?;

        let uris = match &source {
            TorrentSource::Magnet(uri) => vec![uri.clone()],
            TorrentSource::Bytes(_) => Vec::new(),
        };
        let out_name = out
            .clone()
            .or(preview.name)
            .unwrap_or_else(|| format!("torrent-{}", new_gid()));
        let options = TaskOptions {
            dir: dir.clone(),
            out: out.clone(),
            user_agent: None,
            referer: None,
            headers: Vec::new(),
            extra: Vec::new(),
        };

        let gid = new_gid();
        let handle = Arc::new(TaskHandle {
            state: Mutex::new(TaskState {
                gid: gid.clone(),
                kind: TaskKind::Torrent,
                uris,
                // 元信息还没到也算 active：aria2 对 magnet 同样立刻进 active
                status: if paused {
                    Status::Paused
                } else {
                    Status::Active
                },
                dir,
                out_name,
                total: 0,
                segments: Vec::new(),
                connections: 0,
                error_code: 0,
                error_message: String::new(),
                options,
                // BT 落盘名由种子元数据决定，不参与 HTTP 的 CD / 同名改名
                name_resolved: true,
                speed_sample: (Instant::now(), 0),
                speed: 0,
                etag: None,
                bt: None,
                bt_completed: 0,
                upload_length: 0,
                upload_speed: 0,
                info_hash: preview.info_hash,
                piece_length: 0,
                num_pieces: 0,
                seeder: false,
                bt_files: Vec::new(),
                bittorrent: None,
            }),
            cancel: std::sync::Mutex::new(CancellationToken::new()),
            purge_files: AtomicBool::new(false),
        });

        {
            let mut map = self.tasks.lock().await;
            map.order.push(gid.clone());
            map.tasks.insert(gid.clone(), handle.clone());
        }
        if paused {
            self.mark_stopped(&gid).await;
        }

        let manager = self.clone();
        let events = self.events.clone();
        let permit = self.max_concurrent.clone();
        tokio::spawn(run_bt_task(
            manager, bt, events, permit, handle, source, only_files, paused,
        ));
        Ok(gid)
    }

    pub(super) async fn get(&self, gid: &str) -> Option<Arc<TaskHandle>> {
        self.tasks.lock().await.tasks.get(gid).cloned()
    }

    /// 暂停：active → 落控制文件；waiting → 直接翻状态
    pub async fn pause(&self, gid: &str) -> Result<String, RpcError> {
        let handle = self.get(gid).await.ok_or_else(|| unknown_gid(gid))?;
        let (is_bt, bt_torrent) = {
            let mut state = handle.state.lock().await;
            if !matches!(state.status, Status::Active | Status::Waiting) {
                return Err(RpcError::new(
                    2,
                    format!(
                        "cannot pause a download in status {}",
                        state.status.as_str()
                    ),
                ));
            }
            state.status = Status::Paused;
            state.connections = 0;
            state.refresh_speed();
            state.speed = 0;
            state.upload_speed = 0;
            (state.kind == TaskKind::Torrent, state.bt.clone())
        };
        match (is_bt, bt_torrent) {
            // BT：交给 librqbit 暂停（它会停掉 peer 连接但保留校验状态），
            // 监控协程不退出 —— 用户随时可能 unpause。
            (true, Some(torrent)) => {
                if let Some(bt) = self.bt_handle() {
                    let _ = bt.pause(&torrent).await;
                }
            }
            // 还在解析元信息：状态已落成 paused，协程拿到句柄后会补一刀
            (true, None) => {}
            (false, _) => handle.cancel_current(),
        }
        self.events.send((gid.to_string(), Event::Pause)).ok();
        // 不进 stopped 清单（v4.9.31）：aria2 里 paused 属于 waiting 族，
        // `tellStopped` 只收 complete / error / removed。旧实现顺手 mark_stopped，
        // 结果同一个任务既在 tellWaiting 又在 tellStopped —— AriaNg 的
        // 「已停止」页会冒出一条还在队列里的任务。
        Ok(gid.to_string())
    }

    /// 恢复：paused → 重新排队执行（换新取消令牌）
    pub async fn unpause(self: &Arc<Self>, gid: &str) -> Result<String, RpcError> {
        let handle = self.get(gid).await.ok_or_else(|| unknown_gid(gid))?;
        let (segments, is_bt, bt_torrent) = {
            let mut state = handle.state.lock().await;
            if state.status != Status::Paused {
                return Err(RpcError::new(
                    2,
                    format!(
                        "cannot unpause a download in status {}",
                        state.status.as_str()
                    ),
                ));
            }
            state.status = Status::Waiting;
            state.error_code = 0;
            state.error_message.clear();
            (
                self.segments,
                state.kind == TaskKind::Torrent,
                state.bt.clone(),
            )
        };
        if is_bt {
            if let Some(torrent) = bt_torrent
                && let Some(bt) = self.bt_handle()
            {
                bt.unpause(&torrent)
                    .await
                    .map_err(|err| RpcError::new(2, format!("cannot resume torrent: {err}")))?;
            }
            // 句柄还没就绪（元信息解析中）也直接回 active：协程看到非 paused
            // 就不会补暂停，元信息到了自然开跑。
            handle.state.lock().await.status = Status::Active;
            return Ok(gid.to_string());
        }
        handle.reset_token();
        let engine = EngineHandle {
            http: self.http.clone(),
            max_concurrent: self.max_concurrent.clone(),
            events: self.events.clone(),
            segments,
        };
        let manager = self.clone();
        tokio::spawn(run_task(engine, manager, handle));
        Ok(gid.to_string())
    }

    /// forceRemove：取消执行并移除（不删已下载文件，对齐 aria2）
    pub async fn remove(&self, gid: &str) -> Result<String, RpcError> {
        let handle = self.get(gid).await.ok_or_else(|| unknown_gid(gid))?;
        let (is_bt, was_running, bt_torrent) = {
            let mut state = handle.state.lock().await;
            let running = matches!(state.status, Status::Active | Status::Waiting);
            state.status = Status::Removed;
            state.speed = 0;
            state.upload_speed = 0;
            state.connections = 0;
            (state.kind == TaskKind::Torrent, running, state.bt.clone())
        };
        if is_bt {
            // 句柄可能还没就绪（元信息解析中）：协程返回时会看到 Removed 自行清理
            if let Some(torrent) = bt_torrent
                && let Some(bt) = self.bt_handle()
            {
                bt.remove(&torrent).await;
            }
        } else if was_running {
            handle.cancel_current();
        }
        self.events.send((gid.to_string(), Event::Stop)).ok();
        self.mark_stopped(gid).await;
        Ok(gid.to_string())
    }

    /// 清空全部已停止任务。返回删除的 GID 列表。
    pub async fn purge(&self) -> Vec<String> {
        let (purged, handles) = {
            let mut map = self.tasks.lock().await;
            let purged = map.stopped.clone();
            let mut handles = Vec::new();
            for gid in &purged {
                if let Some(handle) = map.tasks.remove(gid) {
                    handles.push(handle);
                }
            }
            let live: Vec<String> = map.tasks.keys().cloned().collect();
            map.order.retain(|g| live.contains(g));
            map.stopped.clear();
            (purged, handles)
        };
        // 锁外释放 BT 会话：已完成的任务仍在做种，不清掉会一直传数据
        for handle in handles {
            let bt_handle = handle.state.lock().await.bt.clone();
            if let (Some(torrent), Some(engine)) = (bt_handle, self.bt_handle()) {
                engine.remove(&torrent).await;
            }
        }
        purged
    }

    /// removeDownloadResult：只许删已停止的任务
    pub async fn remove_result(&self, gid: &str) -> Result<String, RpcError> {
        let handle = {
            let mut map = self.tasks.lock().await;
            if let Some(handle) = map.tasks.get(gid) {
                let status = handle.state.lock().await.status;
                if matches!(status, Status::Active | Status::Waiting | Status::Paused) {
                    return Err(RpcError::new(
                        2,
                        format!(
                            "GID {gid} cannot be removed now (status {})",
                            status.as_str()
                        ),
                    ));
                }
            }
            let handle = map.tasks.remove(gid).ok_or_else(|| unknown_gid(gid))?;
            map.order.retain(|g| g != gid);
            map.stopped.retain(|g| g != gid);
            handle
        };
        let bt_handle = handle.state.lock().await.bt.clone();
        if let (Some(torrent), Some(engine)) = (bt_handle, self.bt_handle()) {
            engine.remove(&torrent).await;
        }
        Ok(gid.to_string())
    }

    /// 页面「移除任务」：运行中停掉（沿用 `remove` 的 stopped 记录语义），
    /// 已停止的直接清记录；`delete_files` 时连带删除已下载文件，对齐
    /// Aria2 Explorer 的「删除任务并删除文件」（v4.9.66）。
    ///
    /// 删除范围只认引擎自己记下的输出路径，并且这些路径必须**仍在当前允许的
    /// 保存目录白名单内**。用户后来把根目录移出白名单、某个文件被换成指向库外
    /// 的软链接，都宁可留着不删 —— 一次误删用户资料的代价远高于留个残留文件。
    pub async fn remove_task(
        &self,
        gid: &str,
        delete_files: bool,
    ) -> Result<RemoveOutcome, RpcError> {
        let status = self
            .status_with_keys(gid, Some(&["status".to_string()]))
            .await
            .and_then(|task| {
                task.get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });

        // 文件清单必须在移除前取：remove_result 之后 handle 已从表里消失
        let files = if delete_files {
            self.output_files(gid).await
        } else {
            Vec::new()
        };
        if let Some(handle) = self.get(gid).await
            && delete_files
        {
            // cancel_current() 会让 HTTP worker 走 Cancelled 分支写 .aria2，
            // 先立标记，避免删完文件又被收尾逻辑重建一个孤零零的控制文件
            handle.mark_purge_files();
        }

        let removed = match status.as_deref() {
            Some("complete") | Some("error") | Some("removed") => self.remove_result(gid).await?,
            _ => self.remove(gid).await?,
        };
        let (deleted_files, failed_files) = self.delete_output_files(&files).await;
        Ok(RemoveOutcome {
            gid: removed,
            deleted_files,
            failed_files,
        })
    }

    /// 任务写出来的文件：HTTP = 目标文件 + `.aria2` 控制文件；BT = 种子文件清单。
    pub(super) async fn output_files(&self, gid: &str) -> Vec<PathBuf> {
        let Some(handle) = self.get(gid).await else {
            return Vec::new();
        };
        let state = handle.state.lock().await;
        match state.kind {
            TaskKind::Torrent if !state.bt_files.is_empty() => state
                .bt_files
                .iter()
                .map(|file| state.dir.join(&file.relative))
                .collect(),
            TaskKind::Torrent => vec![state.target_path()],
            TaskKind::Http => vec![state.target_path(), state.control_path()],
        }
    }

    /// 只删「当前白名单内的普通文件」：父目录 canonical 后仍须在某个在线根下，
    /// 且目标本身不能是软链接 / 目录（不跟随、不递归）。
    pub(super) async fn delete_output_files(&self, files: &[PathBuf]) -> (usize, Vec<String>) {
        if files.is_empty() {
            return (0, Vec::new());
        }
        let roots: Vec<PathBuf> = self
            .roots()
            .into_iter()
            .filter(|root| root.online)
            .map(|root| std::fs::canonicalize(&root.path).unwrap_or_else(|_| normalize(&root.path)))
            .collect();
        let mut deleted = 0;
        let mut failed = Vec::new();
        for file in files {
            // 不存在 / 已经删过 = 正常；软链接、目录一律不碰
            let Ok(meta) = tokio::fs::symlink_metadata(file).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some((parent, name)) = file.parent().zip(file.file_name()) else {
                continue;
            };
            let parent_canon = std::fs::canonicalize(parent).unwrap_or_else(|_| normalize(parent));
            if !roots.iter().any(|root| path_contains(root, &parent_canon)) {
                failed.push(display_path(file));
                continue;
            }
            let target = parent_canon.join(name);
            match tokio::fs::remove_file(&target).await {
                Ok(()) => deleted += 1,
                Err(_) => failed.push(display_path(&target)),
            }
        }
        (deleted, failed)
    }

    pub(super) async fn mark_stopped(&self, gid: &str) {
        let mut map = self.tasks.lock().await;
        map.stopped.retain(|g| g != gid);
        map.stopped.insert(0, gid.to_string());
        // 防止失控增长：截掉 1000 名开外的历史
        map.stopped.truncate(1000);
    }

    // -- 查询 ---------------------------------------------------------------

    /// 任务快照（可按 keys 过滤字段，aria2 tellStatus 语义）
    pub async fn status_with_keys(
        &self,
        gid: &str,
        keys: Option<&[String]>,
    ) -> Option<serde_json::Value> {
        let handle = self.get(gid).await?;
        let mut state = handle.state.lock().await;
        state.refresh_speed();
        Some(task_json(&state, keys))
    }

    pub async fn tell_active(&self) -> Vec<serde_json::Value> {
        self.list_by(|status| status == Status::Active).await
    }

    pub async fn tell_waiting(&self) -> Vec<serde_json::Value> {
        self.list_by(|status| matches!(status, Status::Waiting | Status::Paused))
            .await
    }

    pub async fn tell_stopped(&self) -> Vec<serde_json::Value> {
        let map = self.tasks.lock().await;
        let mut out = Vec::new();
        for gid in &map.stopped {
            if let Some(handle) = map.tasks.get(gid) {
                let mut state = handle.state.lock().await;
                state.refresh_speed();
                out.push(task_json(&state, None));
            }
        }
        out
    }

    /// tellWaiting / tellStopped 的 offset+num 窗口
    pub async fn window(
        &self,
        list: WindowList,
        offset: i64,
        num: usize,
    ) -> Vec<serde_json::Value> {
        let full = match list {
            WindowList::Waiting => self.tell_waiting().await,
            WindowList::Stopped => self.tell_stopped().await,
        };
        window_slice(full, list, offset, num)
    }

    pub(super) async fn list_by(&self, pred: impl Fn(Status) -> bool) -> Vec<serde_json::Value> {
        let map = self.tasks.lock().await;
        let mut out = Vec::new();
        for gid in &map.order {
            let Some(handle) = map.tasks.get(gid) else {
                continue;
            };
            let mut state = handle.state.lock().await;
            if pred(state.status) {
                state.refresh_speed();
                out.push(task_json(&state, None));
            }
        }
        out
    }

    /// 全局统计（getGlobalStat）。
    ///
    /// 单次遍历：旧实现为了拿三个计数，把 active / waiting / stopped 三份清单
    /// 各序列化一遍，而 AriaNg 这类客户端每秒轮询一次。上传速度按**所有**任务
    /// 求和——BT 下载完成后仍在做种，那时状态是 stopped，只统计 active 会让
    /// 「做种上传」永远显示 0（v4.9.31）。
    pub async fn global_stat(&self) -> serde_json::Value {
        let map = self.tasks.lock().await;
        let (mut active, mut waiting, mut stopped) = (0usize, 0usize, 0usize);
        let (mut down, mut up) = (0u64, 0u64);
        for gid in &map.order {
            let Some(handle) = map.tasks.get(gid) else {
                continue;
            };
            let mut state = handle.state.lock().await;
            match state.status {
                Status::Active => {
                    state.refresh_speed();
                    active += 1;
                    down += state.speed;
                    up += state.upload_speed;
                }
                Status::Waiting | Status::Paused => waiting += 1,
                Status::Complete | Status::Error | Status::Removed => {
                    // 做种的 BT 任务在这里：速度只有 stats 会给
                    state.refresh_speed();
                    stopped += 1;
                    up += state.upload_speed;
                }
            }
        }
        serde_json::json!({
            "downloadSpeed": down,
            "uploadSpeed": up,
            "numActive": active,
            "numWaiting": waiting,
            "numStopped": stopped,
            "numStoppedTotal": stopped,
        })
    }

    /// 任务选项回显（aria2.getOption）
    ///
    /// `header` 按 aria2 的形态回成字符串数组 —— AriaNg / Aria2 Explorer 的任务详情
    /// 直接把这些值填回表单，回成单个字符串它们就显示成一整块。
    pub async fn option_of(&self, gid: &str) -> Option<serde_json::Value> {
        let handle = self.get(gid).await?;
        let state = handle.state.lock().await;
        let mut options = serde_json::Map::new();
        options.insert("dir".into(), display_path(&state.dir).into());
        if let Some(out) = &state.options.out {
            options.insert("out".into(), out.clone().into());
        }
        if let Some(ua) = &state.options.user_agent {
            options.insert("user-agent".into(), ua.clone().into());
        }
        if let Some(referer) = &state.options.referer {
            options.insert("referer".into(), referer.clone().into());
        }
        if !state.options.headers.is_empty() {
            options.insert("header".into(), header_lines(&state.options.headers).into());
        }
        for (key, value) in &state.options.extra {
            options.insert(key.clone(), value.clone().into());
        }
        Some(Value::Object(options))
    }

    /// 修改选项（aria2.changeOption）。
    ///
    /// `dir` 必须仍过白名单；`dir` / `out` 只对未开跑（waiting/paused）的任务生效。
    /// `header` / `referer` / `user-agent` **立刻替换**，运行中的任务在下一次重试或
    /// 分段续传时用上新值（每段请求都从任务状态现取，不缓存）。
    /// 其余键原样存进 extra（getOption 回显），引擎不消费。
    pub async fn change_option(&self, gid: &str, options: &serde_json::Value) -> Option<()> {
        let handle = self.get(gid).await?;
        let mut state = handle.state.lock().await;
        if let Some(dir) = options.get("dir").and_then(Value::as_str) {
            let resolved = self.resolve_dir(Some(dir)).ok()?;
            if state.status != Status::Active {
                state.dir = resolved;
            }
        }
        if let Some(out) = options.get("out").and_then(Value::as_str)
            && is_safe_filename(out)
            && state.status != Status::Active
        {
            state.out_name = out.to_string();
            // 标成「用户给的名字」后，首响应的 Content-Disposition 不再覆盖它
            state.options.out = Some(out.to_string());
        }
        if let Some(ua) = options.get("user-agent").and_then(Value::as_str) {
            state.options.user_agent = Some(ua.to_string());
        }
        if let Some(referer) = options.get("referer").and_then(Value::as_str) {
            state.options.referer = Some(referer.to_string());
        }
        // 空数组视为「清空所有自定义头」，与 aria2 一致
        if let Some(value) = options.get("header") {
            state.options.headers = parse_header_option(value).unwrap_or_default();
        }
        if let Some(map) = options.as_object() {
            for (key, value) in map {
                if matches!(
                    key.as_str(),
                    "dir" | "out" | "user-agent" | "referer" | "header"
                ) {
                    continue;
                }
                // aria2 的选项值既可能是字符串也可能是 JSON bool/number；文件名策略
                // 开关按字符串读，统一存文本，getOption 也能原样回显
                let text = match value {
                    Value::String(text) => Some(text.clone()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                };
                if let Some(text) = text {
                    state.options.extra.retain(|(existing, _)| existing != key);
                    state.options.extra.push((key.clone(), text));
                }
            }
        }
        Some(())
    }

    /// 全局选项回显（aria2.getGlobalOption）：只声明真实生效的键
    pub fn global_options(&self) -> serde_json::Value {
        let dir = self
            .default_root_path()
            .map(|path| display_path(&path))
            .unwrap_or_default();
        let mut options = json!({
            "dir": dir,
            "max-concurrent-downloads": format!("{}", self.max_concurrent_count),
            "split": format!("{}", self.segments),
            "user-agent": "aria2/1.37.0",
        });
        if self.bt_handle().is_some()
            && let Some(map) = options.as_object_mut()
        {
            map.insert("enable-dht".into(), json!("true"));
            map.insert("bt-max-peers".into(), json!("55"));
            // 与 aria2 同形：逗号分隔的 announce 列表；空列表时给空串
            map.insert("bt-tracker".into(), json!(self.trackers().join(",")));
        }
        options
    }
}
