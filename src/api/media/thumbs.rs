//! 缩略图 / 封面 / 存储概览接口。

use super::*;

pub(super) fn placeholder() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        PLACEHOLDER_SVG,
    )
        .into_response()
}

pub(super) fn fs_error(err: FsError) -> Response {
    crate::api::error::fs_error(&err)
}

/// 允许根集合：走 `mounts_for` 的 10 秒缓存（v4.9.22）。
///
/// 以前每请求 `fs::load_roots` 都会对每个挂载点做 `canonicalize` + `is_dir`；
/// 缩略图一页 120 个请求、播放器一次播放几十个 Range 请求，全都在 async worker
/// 上同步付这个代价 —— 一个离线 SMB 挂载点就能让整个站点打不开。
pub(super) async fn roots_for(state: &AppState) -> crate::core::fs::RootSet {
    let set = crate::api::files::mounts_for(state).await;
    let follow_symlinks = state.config.read().await.system.follow_symlinks;
    fs::root_set_from_mounts(&set, follow_symlinks)
}

/// 路径所属挂载点的 id（收藏 / 播放历史的分区键，设计文档 4.1）。
///
/// 找不到归属时回空串 —— 那代表「进程 cwd 兜底」的隐式根，也是老库迁移过来的
/// 记录的取值，两者必须一致，否则同一个路径会分裂成两条记录。
pub(super) async fn mount_of(state: &AppState, display: &str) -> String {
    crate::api::files::mounts_for(state)
        .await
        .find_by_path_text(display)
        .map(|mount| mount.info.id.clone())
        .unwrap_or_default()
}

pub(super) async fn resolve_default(
    state: &AppState,
    requested: Option<&str>,
) -> Result<PathBuf, FsError> {
    let roots = roots_for(state).await;
    match requested.map(str::trim).filter(|p| !p.is_empty()) {
        Some(raw) => fs::resolve_existing(raw, &roots.allowed, roots.follow_symlinks),
        None => {
            let Some(root) = roots.default_root() else {
                return Err(FsError::NotFound("没有可用的挂载点".to_string()));
            };
            let path = root.path.clone();
            fs::resolve_existing(&path, &roots.allowed, roots.follow_symlinks)
        }
    }
}

/// GET /api/files/storage?path=…
///
/// 返回当前目录所在文件系统的 total / used / available（字节）。
/// 口径与 FileBrowser 一致：used = total - available。
pub async fn storage(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<StorageQuery>,
) -> Response {
    let path = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        Err(err) => return fs_error(fs::map_io_error(&err, "读取目录信息失败")),
    };
    let dir = if meta.is_dir() {
        path
    } else {
        path.parent().map(Path::to_path_buf).unwrap_or(path)
    };
    let usage = tokio::task::spawn_blocking(move || crate::core::disk_usage::usage(&dir))
        .await
        .ok()
        .and_then(Result::ok);
    match usage {
        Some(usage) => Json(json!({
            "total": usage.total,
            "used": usage.used,
            "available": usage.available,
        }))
        .into_response(),
        None => fs_error(FsError::Io("无法读取磁盘容量".to_string())),
    }
}

/// GET /api/files/thumb?path=…&w=320&v=<指纹>
///
/// `v` 是前端带回来的内容指纹（媒体的 `modified`）。**对上了才给长缓存**：URL 一变
/// 内容必变，浏览器可以 `immutable` 一年不再回头问；对不上（老书签、内容刚改）
/// 退回 `no-cache` + ETag 304。这条是「改了缩略图规则但浏览器还抱着旧图」的解药——
/// 光改服务端缓存键没用，URL 不变浏览器永远不会重新请求。
pub async fn thumb(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<ThumbQuery>,
    headers: HeaderMap,
) -> Response {
    // 排障用（v4.9.7）：网盘上「卡」到底是路径解析、metadata 还是真生成，
    // 一条日志就能分开 —— 否则只能靠猜。
    let started = std::time::Instant::now();
    let path = match resolve_default(&state, Some(&query.path)).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let resolve_ms = started.elapsed().as_millis();

    // .asmoday-part 临时文件不可预览（设计文档 3.2.6.4，v3.4.0）：直接回占位图
    if crate::core::path_guard::is_part_path(&path) {
        return placeholder();
    }

    // 缩略图缓存目录里的文件不参与缩略图生成：直接回占位图，既不读源图，
    // 也不写新缓存。否则缓存产物会被当成普通图片再缩略图一遍，写回同一目录，
    // 下一轮又成为新的「图片」，按宽度倍数指数增殖。
    if state.thumbnails.is_cache_path(&path) {
        return placeholder();
    }

    // 一次异步 metadata 拿全（v4.9.7）。以前这里 `path.is_dir()` 一次、
    // `effective_width` 里再 open 源图读图头一次、`fingerprint` 又一次、
    // `mtime_secs` 又一次、`get()` 内部还要重复一遍 —— 每个缩略图请求碰 6 次源文件。
    // SMB 上单次 100~400ms，一页 120 张就是几十秒，这就是三个库一起「卡」的根因。
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        // 文件没了 / 无权限：和以前一样给占位图，不要 500
        Err(_) => return placeholder(),
    };
    if meta.is_dir() {
        return placeholder();
    }
    let meta_ms = started.elapsed().as_millis();
    let source_len = meta.len();
    let source_mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = fs::extension_of_name(&name);
    let (kind, _) = fs::classify_name(&name, &ext, false);

    let width = query.w.unwrap_or(if kind == "video" { 480 } else { 320 });
    // 图片的实体宽度 = min(请求宽度, 源图长边)：小图不放大，所以不同档位请求
    // 拿到的是同一份字节，ETag 也必须跟着落在同一个宽度上（否则同一实体两个 ETag）。
    let effective = if kind == "image" {
        // 宽高缓存（`media_dims`）里通常已经有这张图 —— 列表接口铺时间线时就写进去了。
        // 命中就完全不碰源文件；miss 才读一次图头，且放阻塞线程池，不占 runtime。
        //
        // 查询本身也必须进阻塞池（v4.9.22）：`MediaIndex` 用的是 std Mutex，
        // 而 browse 会在持锁期间做整页网盘 IO（几秒到几十秒）。缩略图一页 120 个
        // 请求，直接在 worker 上抢这把锁，几个核就全被钉死，整个站点失去响应。
        let cache_key = path.to_string_lossy().to_string();
        let index = state.media_index.clone();
        let probe_key = cache_key.clone();
        let cached = tokio::task::spawn_blocking(move || {
            index
                .with_conn(|conn| {
                    Ok(crate::core::media_index::dims_get_many(
                        conn,
                        &[(probe_key.as_str(), source_mtime, source_len)],
                    ))
                })
                .and_then(|map| map.get(&probe_key).copied())
        })
        .await
        .ok()
        .flatten()
        .filter(|(w, h)| *w > 0 && *h > 0);
        match cached {
            Some((w, h)) => width.clamp(64, 1024).min(w.max(h)),
            None => {
                let probe = path.clone();
                tokio::task::spawn_blocking(move || Thumbnailer::effective_width(&probe, width))
                    .await
                    .unwrap_or(width)
            }
        }
    } else {
        width
    };

    // 内容指纹 → ETag。前端 url 里的 `v` 是源文件的 mtime，**与当前 mtime 一致**说明
    // 这条链接代表的就是这一版字节，可以放心长缓存；不一致（老链接、文件刚改）就每次
    // 回源校验，命中只花一次 304。
    let fingerprint = Thumbnailer::fingerprint_from(source_len, source_mtime);
    let etag = format!("\"{fingerprint}-{effective}\"");
    let mtime = source_mtime;
    let versioned = query
        .v
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|value| value == mtime);
    let cache_control = if versioned {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag))
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control.to_string()),
            ],
            Body::empty(),
        )
            .into_response();
    }

    // 一次解析复用：图片缩略图用它编码 WebP，视频封面用它截首帧。
    // 规则见 `core::media_tools`：填了路径就用填的，否则从 PATH 自动探测。
    let ffmpeg_bin = {
        let config = state.config.read().await;
        let tools = crate::core::media_tools::resolve(&config.media);
        tools.ffmpeg.filter(|bin| bin.is_file())
    };

    let (outcome, fresh) = match kind {
        "image" => {
            let key = crate::core::thumbnail::ThumbKey {
                width: effective,
                fingerprint: fingerprint.clone(),
                fresh_write: crate::core::thumbnail::is_fresh_write_parts(source_len, source_mtime),
            };
            state
                .thumbnails
                .get_prepared(&path, key, ffmpeg_bin.as_deref())
                .await
        }
        "video" => {
            // 影视库封面：外部 FFmpeg 截首帧；不可用或失败一律回占位图。
            let outcome = if ffmpeg_bin.is_none() {
                ThumbOutcome::Placeholder
            } else {
                // 指纹与「正在写盘」都用上面那份 metadata，不再重复 stat
                state
                    .thumbnails
                    .video_poster_prepared(
                        &path,
                        ffmpeg_bin.as_deref(),
                        width,
                        Thumbnailer::poster_fingerprint_from(source_len, source_mtime),
                        crate::core::thumbnail::is_fresh_write_parts(source_len, source_mtime),
                    )
                    .await
            };
            (outcome, None)
        }
        // 音频/其它：没有可截的帧，统一占位（设计文档 8.3）
        _ => (ThumbOutcome::Placeholder, None),
    };

    // 200ms 以上就值得看一眼：本地盘正常是几毫秒，出现在这里基本就是网盘 IO
    let total_ms = started.elapsed().as_millis();
    if total_ms >= 200 {
        crate::log_warn!(
            "slow thumbnail {}ms (path resolve {} / metadata {} / read {}) {}",
            total_ms,
            resolve_ms,
            meta_ms - resolve_ms,
            total_ms - meta_ms,
            path.display()
        );
    }

    // 新鲜 ThumbHash 入库（v2.8.2：SQLite，不再落 .th 旁路文件）
    //
    // 也放阻塞池（v4.9.22）：写库要新开连接，busy 时最长等 5 秒；一页 120 张
    // 缩略图就是 120 次，直接在 worker 上做会和「整页都在等」叠加成卡顿。
    if let Some(fresh) = fresh {
        let auth = Arc::clone(&state.auth);
        tokio::task::spawn_blocking(move || auth.thumb_hash_set(&fresh.key, &fresh.value));
    }

    match outcome {
        ThumbOutcome::Ready(rendered) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, rendered.mime.to_string()),
                (header::CACHE_CONTROL, cache_control.to_string()),
                (header::ETAG, etag),
            ],
            Body::from(rendered.bytes),
        )
            .into_response(),
        // 拥塞 / 文件仍在写入：503 让 `<img>` 报错，前端调度器按退避重试；
        // 回 200 占位图会让浏览器认为「已加载」，那块灰再也不动。
        ThumbOutcome::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::RETRY_AFTER, "1".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            Body::empty(),
        )
            .into_response(),
        ThumbOutcome::Placeholder => placeholder(),
    }
}

/// GET /api/media/cover?path=…：音频内嵌封面（设计文档 3.4 音乐库）。
///
/// 直接吐原图字节，不做二次编码；没有封面回 404，前端按 `cover` 标记本来就不会请求。
pub async fn cover(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<CoverQuery>,
) -> Response {
    let path = match resolve_default(&state, Some(&query.path)).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };

    // 缓存键带文件指纹：标签一改 mtime 就变，不会读到旧封面
    let meta = tokio::fs::metadata(&path).await.ok();
    let mtime = meta
        .as_ref()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs())
        .unwrap_or(0);
    let size = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
    let key = crate::core::cover_cache::key(path.to_string_lossy().to_string(), mtime, size);

    if let Some(hit) = state.covers.lookup(&key) {
        return cover_response(hit);
    }

    // 一屏十几行封面同时打 SMB 会把共享拖到十秒级，过闸再读（v4.9.21）。
    //
    // 等闸必须限时（v4.9.22）：许可只 4 个，共享盘一旦有 4 个读卡住，
    // 之后所有封面请求都会无限期挂起（连浏览器都在等）。
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        state.covers.acquire(),
    )
    .await
    {
        Ok(permit) => permit,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (header::RETRY_AFTER, "1".to_string()),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                Body::empty(),
            )
                .into_response();
        }
    };
    // 等闸期间别人可能已经填好了
    if let Some(hit) = state.covers.lookup(&key) {
        return cover_response(hit);
    }
    // 读盘同样限时：坏文件 / 离线共享上 read_cover 没有自己的超时
    let read = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || crate::core::audio_tags::read_cover(&path)),
    )
    .await
    {
        Ok(read) => read,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (header::RETRY_AFTER, "2".to_string()),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                Body::empty(),
            )
                .into_response();
        }
    };
    drop(permit);

    let cover = match read {
        Ok(Some(cover)) => Some(Arc::new(cover)),
        _ => None,
    };
    state.covers.store(key, cover.clone());
    cover_response(cover)
}

/// 封面响应：正式结果与负缓存走同一出口，头信息只写一处
pub(super) fn cover_response(cover: Option<Arc<crate::core::audio_tags::Cover>>) -> Response {
    match cover {
        Some(cover) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, cover.mime.clone()),
                (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            ],
            Body::from(cover.data.clone()),
        )
            .into_response(),
        None => crate::api::error::api_error(
            StatusCode::NOT_FOUND,
            "COVER_NOT_FOUND",
            "this track has no embedded cover",
        ),
    }
}
