//! 播放进度、历史、收藏与缓存统计接口。

use super::thumbs::*;
use super::*;

/// POST /api/media/progress：记录/刷新播放进度
pub async fn progress(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
    Json(body): Json<ProgressBody>,
) -> Response {
    let roots = roots_for(&state).await;
    let target = match fs::resolve_existing(&body.path, &roots.allowed, roots.follow_symlinks) {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let display = fs::normalize_display(&target);
    let mount_id = mount_of(&state, &display).await;

    // 写库放阻塞池（v4.9.22）：播放中每几秒一次，而 `auth_connection` 要新开
    // 连接，busy 时最长等 5 秒（busy_timeout）—— 占着 runtime worker 不划算。
    let progress = body.progress.max(0);
    let state_for_write = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = state_for_write.auth_connection()?;
        conn.execute(
            "INSERT INTO play_history (mount_id, file_path, last_played_at, progress)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(mount_id, file_path)
             DO UPDATE SET last_played_at = ?3, progress = ?4",
            rusqlite::params![mount_id, display, crate::core::auth::now_secs(), progress],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "status": "ok" })).into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("写入播放进度失败：{err}"))),
        Err(_) => fs_error(FsError::Io("写入播放进度失败：任务异常结束".to_string())),
    }
}

/// GET /api/media/history：播放历史（最近 200 条）
pub async fn history(State(state): State<AppState>, _user: crate::api::auth::AuthUser) -> Response {
    let conn = match state.auth_connection() {
        Ok(conn) => conn,
        Err(err) => return fs_error(FsError::Io(err)),
    };
    let mut statement = match conn.prepare(
        "SELECT mount_id, file_path, last_played_at, progress FROM play_history
         ORDER BY last_played_at DESC LIMIT 200",
    ) {
        Ok(statement) => statement,
        Err(err) => return fs_error(FsError::Io(format!("查询播放历史失败：{err}"))),
    };
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "mount_id": row.get::<_, String>(0)?,
            "path": row.get::<_, String>(1)?,
            "last_played_at": row.get::<_, Option<i64>>(2)?,
            "progress": row.get::<_, Option<i64>>(3)?,
        }))
    });
    match rows {
        Ok(iter) => Json(json!({ "items": iter.filter_map(Result::ok).collect::<Vec<_>>() }))
            .into_response(),
        Err(err) => fs_error(FsError::Io(format!("查询播放历史失败：{err}"))),
    }
}

/// POST /api/media/favorite：收藏 / 取消收藏
pub async fn favorite(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
    Json(body): Json<FavoriteBody>,
) -> Response {
    let roots = roots_for(&state).await;
    let target = match fs::resolve_existing(&body.path, &roots.allowed, roots.follow_symlinks) {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let display = fs::normalize_display(&target);
    let mount_id = mount_of(&state, &display).await;

    // 与 progress 同理：写库新开连接，放阻塞池（v4.9.22）
    let favorite = body.favorite;
    let state_for_write = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = state_for_write.auth_connection()?;
        if favorite {
            conn.execute(
                "INSERT OR IGNORE INTO favorites (mount_id, file_path, created_at)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![mount_id, display, crate::core::auth::now_secs()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        } else {
            conn.execute(
                "DELETE FROM favorites WHERE mount_id = ?1 AND file_path = ?2",
                rusqlite::params![mount_id, display],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "status": "ok", "favorite": favorite })).into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("更新收藏失败：{err}"))),
        Err(_) => fs_error(FsError::Io("更新收藏失败：任务异常结束".to_string())),
    }
}

/// GET /api/media/favorites：收藏清单
pub async fn favorites(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
) -> Response {
    let conn = match state.auth_connection() {
        Ok(conn) => conn,
        Err(err) => return fs_error(FsError::Io(err)),
    };
    let mut statement = match conn
        .prepare("SELECT mount_id, file_path, created_at FROM favorites ORDER BY created_at DESC")
    {
        Ok(statement) => statement,
        Err(err) => return fs_error(FsError::Io(format!("查询收藏失败：{err}"))),
    };
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "mount_id": row.get::<_, String>(0)?,
            "path": row.get::<_, String>(1)?,
            "created_at": row.get::<_, Option<i64>>(2)?,
        }))
    });
    match rows {
        Ok(iter) => Json(json!({ "items": iter.filter_map(Result::ok).collect::<Vec<_>>() }))
            .into_response(),
        Err(err) => fs_error(FsError::Io(format!("查询收藏失败：{err}"))),
    }
}

// ---------------------------------------------------------------------------
// 缩略图缓存管理（设计文档 3.4：设置页「清理媒体缓存」+ 容量可视化）
// ---------------------------------------------------------------------------

/// GET /api/media/cache：缓存占用与当前策略
pub async fn cache_stats(State(state): State<AppState>) -> Response {
    let dir = state.thumbnails.cache_dir().to_path_buf();
    // 新版缓存是 `<sha1[..2]>/<sha1>/<width>-<codec>`，必须递归统计
    let (files, bytes) =
        tokio::task::spawn_blocking(move || crate::core::thumbnail::cache_usage(&dir))
            .await
            .unwrap_or((0, 0));

    let config = state.config.read().await;
    Json(json!({
        "files": files,
        "bytes": bytes,
        "limit_mb": config.media.thumb_cache_max_size_mb,
        "max_age_days": config.media.thumb_cache_max_age_days,
        // 不回显缓存目录的物理路径（安全审查 2026-11-02）：UI 用不到，
        // 泄露服务器目录结构没有收益
    }))
    .into_response()
}

/// POST /api/media/cache/clear：清空缩略图缓存（源文件不受影响）
pub async fn clear_cache(State(state): State<AppState>) -> Response {
    // 最具破坏性的清理入口（remove_dir_all 整个缓存树），同样要抢互斥位
    let Some(_job) = state.thumb_jobs.try_claim() else {
        return Json(json!({ "status": "already_running" })).into_response();
    };
    let thumbnails = Arc::clone(&state.thumbnails);
    let result = tokio::task::spawn_blocking(move || thumbnails.clear()).await;
    // 缓存图都删了，ThumbHash 色值也没意义了，一并清表（下次生成会重建）
    state.auth.thumb_hashes_clear();
    // 封面是「源文件还在就永远有效」的内存缓存，清理动作语义上就该一起清
    state.covers.clear();
    match result {
        Ok(Ok((files, bytes))) => {
            Json(json!({ "status": "ok", "files": files, "bytes": bytes })).into_response()
        }
        Ok(Err(err)) => fs_error(FsError::Io(format!("清理缓存失败：{err}"))),
        Err(err) => fs_error(FsError::Io(format!("清理任务失败：{err}"))),
    }
}
