//! 媒体浏览与相册聚合：游标分页、条目构建、排序与索引查询。

use super::index::*;
use super::thumbs::*;
use super::*;

pub(super) fn encode_cursor(key: &str, display: &str) -> String {
    let cursor = MediaCursor {
        k: key.to_string(),
        m: None,
        p: display.to_string(),
    };
    let json = serde_json::to_vec(&cursor).unwrap_or_default();
    data_encoding::BASE64URL_NOPAD.encode(&json)
}

pub(super) fn decode_cursor(raw: &str) -> Option<MediaCursor> {
    let bytes = data_encoding::BASE64URL_NOPAD
        .decode(raw.trim().as_bytes())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 把游标规整成 `(主键, 路径)`；主键形态与排序维度不匹配就当没传（回第一页）。
///
/// 宁可重来一页，也不要把一个解析不出的键塞进 SQL —— 那会悄悄返回空页，
/// 用户看到的是「翻页翻丢了」，比回到第一页难排查得多。
pub(super) fn cursor_key(
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
) -> Option<(String, String)> {
    let cur = cursor?;
    let key = cur.key()?;
    match sort.key {
        media_index::SortKey::Name => {
            if key.is_empty() {
                return None;
            }
        }
        _ => {
            key.parse::<i64>().ok()?;
        }
    }
    Some((key, cur.p.clone()))
}

/// 游标之后的起始下标（`raw` 必须已按同一 `sort` 排好）
///
/// `partition_point` 要的是「**落在游标之前（含游标自身）**」这个单调前缀，
/// 不是「在游标之后」—— 降序时主键大的在前，判断方向也跟着反过来。
pub(super) fn page_start(
    raw: &[RawMedia],
    sort: media_index::Sort,
    key: Option<&(String, String)>,
) -> usize {
    let Some((cursor_key, cursor_path)) = key else {
        return 0;
    };
    raw.partition_point(|item| {
        let order = compare_media_key(item, sort.key, cursor_key);
        match order {
            Ordering::Greater if sort.is_desc() => true,
            Ordering::Less if !sort.is_desc() => true,
            Ordering::Equal => item.display.as_str() <= cursor_path.as_str(),
            _ => false,
        }
    })
}

pub(super) fn compare_media_key(
    item: &RawMedia,
    key: media_index::SortKey,
    cursor_key: &str,
) -> Ordering {
    match key {
        media_index::SortKey::Name => media_index::natural_key(&item.name)
            .as_str()
            .cmp(cursor_key),
        media_index::SortKey::Size => item.size.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
        _ => item.mtime.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
    }
}

/// 一条记录在某个维度上的游标主键（索引路径与内存路径必须生成同一种形态）
pub(super) fn sort_cursor_key(item: &RawMedia, key: media_index::SortKey) -> String {
    match key {
        media_index::SortKey::Name => media_index::natural_key(&item.name),
        media_index::SortKey::Size => item.size.to_string(),
        _ => item.mtime.to_string(),
    }
}

/// 内存回退路径的整表排序（索引不可用时才会用到）
pub(super) fn sort_media(raw: &mut [RawMedia], sort: media_index::Sort) {
    raw.sort_by(|a, b| {
        let by_key = match sort.key {
            media_index::SortKey::Name => {
                media_index::natural_key(&a.name).cmp(&media_index::natural_key(&b.name))
            }
            media_index::SortKey::Size => a.size.cmp(&b.size),
            _ => a.mtime.cmp(&b.mtime),
        };
        let by_key = if sort.is_desc() {
            by_key.reverse()
        } else {
            by_key
        };
        by_key.then_with(|| a.display.cmp(&b.display))
    });
}

/// GET /api/media/browse?path=…&kind=image&depth=2
pub async fn browse(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<BrowseQuery>,
) -> Response {
    let root = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    if !root.is_dir() {
        return fs_error(FsError::BadRequest("目标不是目录".to_string()));
    }

    let wanted: Vec<&'static str> = match query.kind.as_deref() {
        Some("image") => vec!["image"],
        Some("video") => vec!["video"],
        Some("audio") => vec!["audio"],
        Some("media") | None => vec!["image", "video", "audio"],
        Some(other) => {
            return fs_error(FsError::BadRequest(format!("不支持的 kind：{other}")));
        }
    };
    // depth=0 合法：只扫起点目录第一层（相册详情用，卡片条数必须与看到的一致）
    let depth = query.depth.unwrap_or(DEFAULT_DEPTH).clamp(0, 4);
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let sort = match media_index::Sort::parse(query.sort.as_deref()) {
        Ok(sort) => sort,
        Err(err) => return fs_error(FsError::BadRequest(err)),
    };
    // 「条目数」是相册墙的概念，媒体列表里排它等于排时间，直接拒绝比默默改成时间好
    if matches!(sort.key, media_index::SortKey::Count) {
        return fs_error(FsError::BadRequest(
            "媒体列表不支持按条目数排序".to_string(),
        ));
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(decode_cursor);

    let scan_root = root.clone();
    let auth_store = Arc::clone(&state.auth);
    let dir_cache = Arc::clone(&state.dir_cache);
    let index = Arc::clone(&state.media_index);
    let refresh = query.refresh.unwrap_or(false);
    let want_dims = query.dims.unwrap_or(false);
    // 媒体库的软链接口径：只跟随目标在本地文件系统上的链接（rclone / NFS /
    // SMB 跳过）。文件管理另有 `system.follow_symlinks`，两者互不影响。
    let links = state.config.read().await.system.media_symlink_scope;
    let outcome = tokio::task::spawn_blocking(move || -> Result<BrowsePage, String> {
        // 首选 SQLite 索引（v4.7.0）：一次扫描入库，之后分页 / 计数全走 SQL，
        // 窗口期内的请求连树都不用 stat
        if let Some(page) = browse_indexed(
            &index,
            &scan_root,
            depth,
            limit,
            sort,
            cursor.as_ref(),
            &wanted,
            want_dims,
            refresh,
            Some(dir_cache.as_ref()),
            links,
            &auth_store,
        ) {
            return Ok(page);
        }
        // 索引打不开（库坏了 / 被删了）才退回整树内存扫描：功能不降级，只是慢
        let (raw, scanned, counts) = scan_raw(
            &scan_root,
            &wanted,
            depth,
            Some(dir_cache.as_ref()),
            refresh,
            links,
        );
        // 稳定排序：主键 + 展示路径兜底，保证翻页不重不漏（方向由用户选的来）
        let mut raw = raw;
        sort_media(&mut raw, sort);

        let total = raw.len();
        let key = cursor_key(sort, cursor.as_ref());
        let start = page_start(&raw, sort, key.as_ref());
        let end = start.saturating_add(limit).min(total);
        let has_more = end < total;
        // 只对当前页做重活（ID3 解析、字幕探测、ThumbHash 查询、像素宽高）
        let slice = &raw[start.min(total)..end];
        let items = build_page_items(&index, slice, &auth_store, want_dims);
        let next_cursor = if has_more && end > start {
            let last = &raw[end - 1];
            Some(encode_cursor(
                &sort_cursor_key(last, sort.key),
                &last.display,
            ))
        } else {
            None
        };
        Ok((items, scanned, total, counts, has_more, next_cursor))
    })
    .await;

    match outcome {
        Ok(Ok((items, scanned, total, counts, has_more, next_cursor))) => Json(BrowseResult {
            root: fs::normalize_display(&root),
            items,
            scanned,
            total,
            counts,
            has_more,
            next_cursor,
        })
        .into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("扫描媒体目录失败：{err}"))),
        Err(err) => fs_error(FsError::Io(format!("扫描媒体目录失败：{err}"))),
    }
}

/// 索引版 browse：同步（窗口期内跳过）→ SQL 分页 + 计数 → 只对当前页做重活
#[allow(clippy::too_many_arguments)]
pub(super) fn browse_indexed(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    limit: usize,
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
    wanted: &[&str],
    want_dims: bool,
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
    auth: &crate::core::auth::AuthStore,
) -> Option<BrowsePage> {
    let mode = if refresh {
        SyncMode::Force
    } else {
        SyncMode::Request
    };
    let scanned = sync_index(index, root, depth, mode, cache, links)?;
    let scope = Scope::new(&fs::normalize_display(root), depth);
    let key = cursor_key(sort, cursor);
    // 查询本身是毫秒级，先一次性取完（数据库锁只在这一小段里握着）
    let (assets, has_more, counts, total) = index.with_conn(|conn| {
        let (image, video, audio) = media_index::totals(conn, &scope)?;
        let counts = KindCounts {
            image,
            video,
            audio,
        };
        let total = wanted
            .iter()
            .map(|kind| match *kind {
                "image" => image,
                "video" => video,
                "audio" => audio,
                _ => 0,
            })
            .sum();
        let (assets, has_more) =
            media_index::page(conn, &scope, wanted, sort, key.as_ref(), limit)?;
        Ok((assets, has_more, counts, total))
    })?;

    let next_cursor = if has_more {
        assets.last().map(|asset| {
            let key = match sort.key {
                media_index::SortKey::Name => media_index::natural_key(&asset.name),
                media_index::SortKey::Size => asset.size.to_string(),
                _ => asset.mtime.to_string(),
            };
            encode_cursor(&key, &asset.path)
        })
    } else {
        None
    };
    let raw: Vec<RawMedia> = assets
        .into_iter()
        .map(|asset| RawMedia {
            name: asset.name,
            path: PathBuf::from(&asset.real),
            display: asset.path,
            folder: asset.dir,
            size: asset.size,
            mtime: asset.mtime,
            kind: match asset.kind.as_str() {
                "video" => "video",
                "audio" => "audio",
                _ => "image",
            },
            ext: asset.ext,
        })
        .collect();
    // 读图头 / 识字幕是慢 I/O：锁内只查缓存，几十秒的 IO 全部在锁外做，
    // 不能让一页把别的请求一起堵住（v4.9.22）
    let items = build_page_items(index, &raw, auth, want_dims);
    // 这一页花了几秒也没关系：窗口从「服务完一页」算，连续翻页就不会再走树
    index.with_conn(|conn| media_index::touch_synced(conn, &scope.root));
    Some((items, scanned, total, counts, has_more, next_cursor))
}

/// GET /api/media/albums?path=…&depth=3
///
/// 照片库「相册视图」：回「直接含有图片的目录」——**含挂载目录本身**（v2.8 口径），
/// 剔除一张图片都没有的目录；每条记录的数量只数该目录第一层，与点进去看到的条数一致。
/// 封面必须取相册里最新的一张图（设计文档 3.4.3），所以遍历时记下最大 mtime。
pub async fn albums(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<AlbumsQuery>,
) -> Response {
    let root = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    if !root.is_dir() {
        return fs_error(FsError::BadRequest("目标不是目录".to_string()));
    }

    let depth = query.depth.unwrap_or(3).clamp(1, 4);
    let wanted: Vec<&'static str> = match query.kind.as_deref() {
        Some("image") => vec!["image"],
        Some("video") => vec!["video"],
        Some("audio") => vec!["audio"],
        Some(other) => return fs_error(FsError::BadRequest(format!("不支持的 kind：{other}"))),
        None => vec!["image"],
    };
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let sort = match media_index::Sort::parse(query.sort.as_deref()) {
        Ok(sort) => sort,
        Err(err) => return fs_error(FsError::BadRequest(err)),
    };
    let cursor = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(decode_cursor);

    let scan_root = root.clone();
    let auth_store = Arc::clone(&state.auth);
    let dir_cache = Arc::clone(&state.dir_cache);
    let index = Arc::clone(&state.media_index);
    let refresh = query.refresh.unwrap_or(false);
    // 与 browse 同一口径：媒体库只跟本地软链接
    let links = state.config.read().await.system.media_symlink_scope;
    let outcome = tokio::task::spawn_blocking(move || {
        // 相册墙也吃索引（v4.7.0）：`GROUP BY dir` 出卡片，封面取册内最新一条。
        // 与浏览共用同一份 media_roots 窗口，所以「时间线 → 文件夹墙」不会各扫一遍
        if let Some(page) = albums_indexed(
            &index,
            &scan_root,
            depth,
            limit,
            sort,
            cursor.as_ref(),
            &wanted,
            refresh,
            Some(dir_cache.as_ref()),
            links,
            &auth_store,
        ) {
            return page;
        }
        let mut raw = scan_albums(
            &scan_root,
            depth,
            &wanted,
            Some(dir_cache.as_ref()),
            refresh,
            links,
        );
        let total = raw.len();
        sort_albums(&mut raw, sort);
        let key = album_cursor_key(sort, cursor.as_ref());
        let start = album_page_start(&raw, sort, key.as_ref());
        let end = start.saturating_add(limit).min(total);
        let has_more = end < total;
        let items = build_albums(&raw[start.min(total)..end], &auth_store);
        let next_cursor = if has_more && end > start {
            let last = &raw[end - 1];
            Some(encode_cursor(&album_sort_key(last, sort.key), &last.path))
        } else {
            None
        };
        (items, total, has_more, next_cursor)
    })
    .await;

    match outcome {
        Ok((items, total, has_more, next_cursor)) => Json(AlbumsResult {
            root: fs::normalize_display(&root),
            items,
            total,
            has_more,
            next_cursor,
        })
        .into_response(),
        Err(err) => fs_error(FsError::Io(format!("扫描相册失败：{err}"))),
    }
}

/// 索引版相册墙：`GROUP BY dir` 出卡片行，本页再各取一张封面
#[allow(clippy::too_many_arguments)]
pub(super) fn albums_indexed(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    limit: usize,
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
    wanted: &[&str],
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
    auth: &crate::core::auth::AuthStore,
) -> Option<AlbumPage> {
    let mode = if refresh {
        SyncMode::Force
    } else {
        SyncMode::Request
    };
    sync_index(index, root, depth, mode, cache, links)?;
    let scope = Scope::new(&fs::normalize_display(root), depth);
    let key = album_cursor_key(sort, cursor);
    // 聚合 + 本页封面一次性取完（都是小查询），后面拼卡片时不占着数据库锁
    let (rows, covers, has_more, total) = index.with_conn(|conn| {
        let (rows, has_more) =
            media_index::album_page(conn, &scope, wanted, sort, key.as_ref(), limit)?;
        let total = media_index::album_total(conn, &scope, wanted)?;
        let mut covers = Vec::with_capacity(rows.len());
        for row in &rows {
            covers.push(media_index::album_cover(conn, &row.dir, wanted)?);
        }
        Ok((rows, covers, has_more, total))
    })?;

    let raw: Vec<RawAlbum> = rows
        .iter()
        .zip(covers.iter())
        .map(|(row, cover)| RawAlbum {
            name: Path::new(&row.dir)
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| row.dir.clone()),
            path: row.dir.clone(),
            count: row.count,
            is_root: row.dir == scope.root,
            // 展示串与真实串在 UNC 上不是一个东西，缩略图键必须用真实串
            cover_path: cover.as_ref().map(|asset| PathBuf::from(&asset.real)),
            mtime: row.mtime,
            first_mtime: row.first_mtime,
            bytes: row.bytes,
        })
        .collect();
    let items = build_albums(&raw, auth);
    let next_cursor = if has_more {
        rows.last()
            .map(|row| encode_cursor(&album_sort_key_of_row(row, sort.key), &row.dir))
    } else {
        None
    };
    index.with_conn(|conn| media_index::touch_synced(conn, &scope.root));
    Some((items, total, has_more, next_cursor))
}

/// 相册游标主键（内存路径用）
pub(super) fn album_sort_key(item: &RawAlbum, key: media_index::SortKey) -> String {
    match key {
        media_index::SortKey::Name => item.path.to_lowercase(),
        media_index::SortKey::Count => item.count.to_string(),
        media_index::SortKey::Size => item.bytes.to_string(),
        media_index::SortKey::Mtime => item.mtime.to_string(),
    }
}

/// 相册游标主键（索引路径用，与 `album_sort_key` 必须同源）
pub(super) fn album_sort_key_of_row(
    row: &media_index::AlbumRow,
    key: media_index::SortKey,
) -> String {
    match key {
        media_index::SortKey::Name => row.dir.to_lowercase(),
        media_index::SortKey::Count => row.count.to_string(),
        media_index::SortKey::Size => row.bytes.to_string(),
        media_index::SortKey::Mtime => row.mtime.to_string(),
    }
}

/// 相册游标规整：形态不匹配就当没传
pub(super) fn album_cursor_key(
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
) -> Option<(String, String)> {
    let cur = cursor?;
    let key = cur.key()?;
    if matches!(sort.key, media_index::SortKey::Name) {
        return if key.is_empty() {
            None
        } else {
            Some((key, cur.p.clone()))
        };
    }
    key.parse::<i64>().ok()?;
    Some((key, cur.p.clone()))
}

/// 相册内存排序（索引不可用时的回退路径）
pub(super) fn sort_albums(raw: &mut [RawAlbum], sort: media_index::Sort) {
    raw.sort_by(|a, b| {
        let by_key = match sort.key {
            media_index::SortKey::Name => a.path.to_lowercase().cmp(&b.path.to_lowercase()),
            media_index::SortKey::Count => a.count.cmp(&b.count),
            media_index::SortKey::Size => a.bytes.cmp(&b.bytes),
            media_index::SortKey::Mtime => a.mtime.cmp(&b.mtime),
        };
        let by_key = if sort.is_desc() {
            by_key.reverse()
        } else {
            by_key
        };
        by_key.then_with(|| a.path.cmp(&b.path))
    });
}

/// 相册游标之后的起始下标
pub(super) fn album_page_start(
    raw: &[RawAlbum],
    sort: media_index::Sort,
    key: Option<&(String, String)>,
) -> usize {
    let Some((cursor_key, cursor_path)) = key else {
        return 0;
    };
    raw.partition_point(|item| {
        let order = match sort.key {
            media_index::SortKey::Name => item.path.to_lowercase().cmp(cursor_key),
            media_index::SortKey::Count => {
                item.count.cmp(&cursor_key.parse::<usize>().unwrap_or(0))
            }
            media_index::SortKey::Size => item.bytes.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
            media_index::SortKey::Mtime => item.mtime.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
        };
        match order {
            Ordering::Greater if sort.is_desc() => true,
            Ordering::Less if !sort.is_desc() => true,
            Ordering::Equal => item.path.as_str() <= cursor_path.as_str(),
            _ => false,
        }
    })
}

/// 从**目录清单**里找同名字幕，不再逐条 `is_file`（v4.9.9）。
///
/// `listings` 是 `目录 -> (小写文件名 -> 磁盘上的真实文件名)`。优先级与旧实现一致：
/// `.vtt` 先于 `.srt`。
pub(super) fn sibling_from_listing(
    listings: &HashMap<PathBuf, HashMap<String, String>>,
    file: &Path,
    extensions: &[&str],
) -> Option<String> {
    let dir = file.parent()?;
    let names = listings.get(dir)?;
    let stem = file.file_stem()?.to_string_lossy().to_lowercase();
    for ext in extensions {
        if let Some(actual) = names.get(&format!("{stem}.{ext}")) {
            return Some(fs::normalize_display(&dir.join(actual)));
        }
    }
    None
}

/// ThumbHash → 平均色（#rrggbb）。解码失败就当没有，前端回退纯色。
pub(super) fn average_color(hash_b64: &str) -> Option<String> {
    let bytes = data_encoding::BASE64
        .decode(hash_b64.trim().as_bytes())
        .ok()?;
    let (r, g, b, _) = thumbhash::thumb_hash_to_average_rgba(&bytes).ok()?;
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        channel(r),
        channel(g),
        channel(b)
    ))
}

/// 给当前页的条目补上「贵」的字段：音频 ID3、视频外挂字幕、图片 ThumbHash 与像素宽高。
///
/// 索引读写走 `PageMeta`（锁内毫秒级），中间整段网盘 IO 在锁外。**不要**在
/// 这里再锁 `MediaIndex` —— 调用方可能正握着那把锁，重入就是死锁。
pub(super) fn build_items(
    raw: &[RawMedia],
    auth: &crate::core::auth::AuthStore,
    want_dims: bool,
    page: &mut PageMeta,
) -> Vec<MediaItem> {
    let mut items: Vec<MediaItem> = Vec::with_capacity(raw.len());
    let mut hash_slots: Vec<(usize, &Path)> = Vec::new();

    // 像素宽高先批量问索引（v4.7.0）：跨会话命中就不必再开图读文件头 ——
    // 网盘上每张一次 open 是几十毫秒，一页 120 张就是「打开图片库很慢」的大头
    let mut dim_candidates: Vec<usize> = Vec::new();
    if want_dims {
        for (position, entry) in raw.iter().enumerate() {
            if entry.kind == "image" {
                dim_candidates.push(position);
            }
        }
    }
    let mut dims: HashMap<usize, Option<(u32, u32)>> = HashMap::new();
    if !dim_candidates.is_empty() {
        let keys: Vec<(String, u64, u64)> = dim_candidates
            .iter()
            .map(|&position| {
                let entry = &raw[position];
                (entry.display.clone(), entry.mtime, entry.size)
            })
            .collect();
        let cached = &page.dims;
        let mut jobs: Vec<DimJob> = Vec::new();
        for (slot, &position) in dim_candidates.iter().enumerate() {
            let (key, mtime, size) = &keys[slot];
            if let Some((w, h)) = cached.get(key) {
                // (0,0) 是「读过、但解不出宽高」的负缓存，别再读一遍
                dims.insert(position, (*w > 0 && *h > 0).then_some((*w, *h)));
                continue;
            }
            jobs.push((
                position,
                key.clone(),
                raw[position].path.clone(),
                *mtime,
                *size,
            ));
        }
        if !jobs.is_empty() {
            let started = std::time::Instant::now();
            let cached_hits = dim_candidates.len() - jobs.len();
            let disk_reads = jobs.len();
            let mut fresh: Vec<(String, u64, u64, u32, u32)> = Vec::new();
            for (position, key, mtime, size, read) in read_dims_parallel(jobs) {
                // 读不出也写回 (0,0)：坏图 / HEIC 这类每开一次页面重读一次纯属浪费
                let (w, h) = read.unwrap_or((0, 0));
                fresh.push((key, mtime, size, w, h));
                dims.insert(position, read);
            }
            if page.enabled && !fresh.is_empty() {
                page.writes.dims.extend(fresh);
            }
            crate::log_debug!(
                "image dimensions: {} files (cache hits {}, disk reads {}) in {}ms",
                dim_candidates.len(),
                cached_hits,
                disk_reads,
                started.elapsed().as_millis()
            );
        }
    }

    // 音频 ID3 与视频外挂字幕同样是网盘 IO：一个读几十 KB 标签块，一个对每条
    // 视频做两次 `is_file`（.vtt / .srt）。串行时一页 120 条又是几十秒的量级。
    let probe_started = std::time::Instant::now();
    // 标签缓存（v4.9.8）：音乐库一页 120 首，每首读一次 ID3 在 UNC 上要 0.5~1 秒，
    // 6 路并发也要二三十秒。标签是纯元数据，缓存后第二次起一次文件都不用碰。
    // v4.9.22 起这两个查询在锁内一次取齐（`PageMeta::prefetch`），这里只做内存查找。
    let cached_tags = &page.tags;
    let cached_durations = &page.durations;

    // 命中缓存的部分先铺好，下面只补缺的
    let mut tags_by_pos: HashMap<usize, crate::core::audio_tags::TrackTags> = HashMap::new();
    let mut duration_by_pos: HashMap<usize, Option<u64>> = HashMap::new();
    for (position, entry) in raw.iter().enumerate() {
        if entry.kind != "audio" {
            continue;
        }
        let key = entry.display.clone();
        if let Some(tags) = cached_tags.get(&key) {
            tags_by_pos.insert(position, tags.clone());
        }
        if let Some(hit) = cached_durations.get(&key) {
            // 0 是「算过但算不出」的负缓存，别再读一遍
            duration_by_pos.insert(position, (*hit > 0).then_some(*hit));
        }
    }

    /// 一条待读盘的音频：`(位置, 缓存键, 路径, mtime, size, 要读标签, 要算时长)`
    type AudioJob = (usize, String, PathBuf, u64, u64, bool, bool);
    /// 读盘结果：`(位置, 缓存键, mtime, size, 标签, 时长)`
    type AudioProbe = (
        usize,
        String,
        u64,
        u64,
        Option<crate::core::audio_tags::TrackTags>,
        Option<u64>,
    );
    let audio_jobs: Vec<AudioJob> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "audio")
        .filter_map(|(position, entry)| {
            let key = entry.display.clone();
            let need_tags = !cached_tags.contains_key(&key);
            let need_duration = !cached_durations.contains_key(&key);
            // 两者都命中就完全不用碰这个文件
            (need_tags || need_duration).then(|| {
                (
                    position,
                    key,
                    entry.path.clone(),
                    entry.mtime,
                    entry.size,
                    need_tags,
                    need_duration,
                )
            })
        })
        .collect();

    let probed: Vec<AudioProbe> = run_parallel(
        audio_jobs,
        |(position, key, path, mtime, size, need_tags, need_duration)| {
            let tags = need_tags.then(|| crate::core::audio_tags::read_tags(&path));
            let ms = if need_duration {
                crate::core::audio_tags::read_duration_ms(&path)
            } else {
                None
            };
            (position, key, mtime, size, tags, ms)
        },
    );

    let mut fresh_tags: Vec<(String, u64, u64, crate::core::audio_tags::TrackTags)> = Vec::new();
    let mut fresh_durations: Vec<(String, u64, u64, u64)> = Vec::new();
    for (position, key, mtime, size, tags, ms) in probed {
        if let Some(tags) = tags {
            tags_by_pos.insert(position, tags.clone());
            fresh_tags.push((key.clone(), mtime, size, tags));
        }
        if !cached_durations.contains_key(&key) {
            fresh_durations.push((key, mtime, size, ms.unwrap_or(0)));
            duration_by_pos.insert(position, ms);
        }
    }
    if page.enabled && !fresh_tags.is_empty() {
        page.writes.tags.extend(fresh_tags);
    }
    if page.enabled && !fresh_durations.is_empty() {
        page.writes.durations.extend(fresh_durations);
    }

    // 外挂字幕（v4.9.9）：原先每条视频两次 `is_file`（.vtt / .srt）。4002 个视频
    // 翻起来就是上万次 UNC stat，单次 200ms+。现在两级省：
    //   1. 持久化缓存（`media_subtitles`，NULL = 确认没有字幕，负缓存也要存）；
    //   2. miss 的按**目录**批量 `readdir`，一次枚举换掉该目录下所有视频的 stat。
    let video_rows: Vec<(usize, String, PathBuf, u64)> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "video")
        .map(|(position, entry)| {
            (
                position,
                entry.display.clone(),
                entry.path.clone(),
                entry.mtime,
            )
        })
        .collect();
    let cached_subs = &page.subtitles;

    let mut subtitle_by_pos: HashMap<usize, Option<String>> = HashMap::new();
    let mut pending_subs: Vec<(usize, String, PathBuf, u64)> = Vec::new();
    // 歌词（v4.9.21）：和字幕同一套打法。音频每首按名字猜一个 `<文件名>.lrc`，
    // 猜错就是一次 SMB 404（实测 0.3~3.8 秒），而目录列表本来就在手上。
    let audio_rows: Vec<(usize, String, PathBuf, u64)> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "audio")
        .map(|(position, entry)| {
            (
                position,
                entry.display.clone(),
                entry.path.clone(),
                entry.mtime,
            )
        })
        .collect();
    let cached_lyrics = &page.lyrics;
    let mut lyrics_by_pos: HashMap<usize, bool> = HashMap::new();
    let mut pending_lyrics: Vec<(usize, String, PathBuf, u64)> = Vec::new();
    for (position, key, path, mtime) in audio_rows {
        if let Some(found) = cached_lyrics.get(&key) {
            lyrics_by_pos.insert(position, found.is_some());
        } else {
            pending_lyrics.push((position, key, path, mtime));
        }
    }
    for (position, key, path, mtime) in video_rows {
        // 注意用 contains_key：值是 None 也是「查过了，没有字幕」
        if cached_subs.contains_key(&key) {
            subtitle_by_pos.insert(position, cached_subs.get(&key).cloned().flatten());
        } else {
            pending_subs.push((position, key, path, mtime));
        }
    }

    if !pending_subs.is_empty() || !pending_lyrics.is_empty() {
        // 同一目录只枚举一次；一页 120 条通常散在几十个目录里
        let mut dirs: Vec<PathBuf> = pending_subs
            .iter()
            .chain(pending_lyrics.iter())
            .filter_map(|(_, _, path, _)| path.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        let listings: HashMap<PathBuf, HashMap<String, String>> = run_parallel(dirs, |dir| {
            let mut names: HashMap<String, String> = HashMap::new();
            if let Ok(iter) = std::fs::read_dir(&dir) {
                for entry in iter.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        // 小写做键、原名做值：Windows 大小写不敏感，但回给前端的
                        // 路径必须是磁盘上真实的那个，否则字幕请求会 404
                        names.insert(name.to_lowercase(), name.to_string());
                    }
                }
            }
            (dir, names)
        })
        .into_iter()
        .collect();

        let mut fresh_subs: Vec<(String, u64, Option<String>)> = Vec::new();
        for (position, key, path, mtime) in pending_subs {
            let found = sibling_from_listing(&listings, &path, &["vtt", "srt"]);
            subtitle_by_pos.insert(position, found.clone());
            fresh_subs.push((key, mtime, found));
        }
        let mut fresh_lyrics: Vec<(String, u64, Option<String>)> = Vec::new();
        for (position, key, path, mtime) in pending_lyrics {
            let found = sibling_from_listing(&listings, &path, &["lrc"]);
            lyrics_by_pos.insert(position, found.is_some());
            fresh_lyrics.push((key, mtime, found));
        }
        if page.enabled {
            page.writes.subtitles.extend(fresh_subs);
            page.writes.lyrics.extend(fresh_lyrics);
        }
    }

    if !tags_by_pos.is_empty() || !subtitle_by_pos.is_empty() {
        crate::log_debug!(
            "tags/lyrics probe: {} audio, {} video, {} lyrics in {}ms",
            tags_by_pos.len(),
            subtitle_by_pos.len(),
            lyrics_by_pos.values().filter(|found| **found).count(),
            probe_started.elapsed().as_millis()
        );
    }

    for (position, entry) in raw.iter().enumerate() {
        let tags = tags_by_pos.get(&position).cloned().unwrap_or_default();
        let subtitle = subtitle_by_pos.get(&position).cloned().flatten();
        let has_lyrics = lyrics_by_pos.get(&position).copied();
        if entry.kind == "image" {
            hash_slots.push((items.len(), entry.path.as_path()));
        }
        let dims_entry = dims.get(&position).copied().flatten();
        items.push(MediaItem {
            name: entry.name.clone(),
            path: entry.display.clone(),
            size: entry.size,
            modified: (entry.mtime > 0).then_some(entry.mtime),
            kind: entry.kind,
            ext: entry.ext.clone(),
            folder: entry.folder.clone(),
            title: tags.title,
            artist: tags.artist,
            album: tags.album,
            cover: tags.has_cover,
            hash: None,
            color: None,
            subtitle,
            has_lyrics,
            duration_ms: duration_by_pos.get(&position).copied().flatten(),
            width: dims_entry.map(|(w, _)| w),
            height: dims_entry.map(|(_, h)| h),
        });
    }

    // 批量取 ThumbHash：一次连接逐键查 SQLite（v2.8.2 起只存库，不落旁路文件）
    if !hash_slots.is_empty() {
        let keys: Vec<String> = hash_slots
            .iter()
            .map(|(_, path)| crate::core::thumbnail::Thumbnailer::hash_key(path))
            .collect();
        let hits = auth.thumb_hashes_get_many(&keys);
        for ((index, _), key) in hash_slots.iter().zip(keys.iter()) {
            if let Some(hash) = hits.get(key)
                && let Some(item) = items.get_mut(*index)
            {
                item.hash = Some(hash.clone());
                item.color = average_color(hash);
            }
        }
    }

    items
}

/// 一页条目的完整组装：**锁内取缓存 → 锁外做 IO → 锁内写回**（v4.9.22）。
///
/// 这是 `build_items` 的唯一入口。把「持锁」压缩成两次毫秒级查询，是为了让
/// 一页 120 条的网盘 IO（ID3、图头、readdir，SMB 上能到几十秒）不再把索引锁
/// 交给同一个进程里所有需要它的请求排队。
pub(super) fn build_page_items(
    index: &crate::core::media_index::MediaIndex,
    raw: &[RawMedia],
    auth: &crate::core::auth::AuthStore,
    want_dims: bool,
) -> Vec<MediaItem> {
    let mut page = index
        .with_conn(|conn| Ok(PageMeta::prefetch(conn, raw)))
        .unwrap_or_default();
    let items = build_items(raw, auth, want_dims, &mut page);
    if page.enabled && !page.writes.is_empty() {
        let writes = std::mem::take(&mut page.writes);
        index.with_conn(|conn| {
            PageMeta::flush(conn, &writes);
            Ok(())
        });
    }
    items
}

pub(super) fn scan_albums(
    root: &Path,
    depth: usize,
    wanted: &[&str],
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    links: MediaSymlinkScope,
) -> Vec<RawAlbum> {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};

    let mut albums: Vec<RawAlbum> = Vec::new();

    // 与 v2.8 相册视图同一口径（设计文档 3.4.3）：遍历目录树，**每个直接含有
    // 图片的目录**都记一本相册——包括扫描起点（挂载目录）自己；计数只看该目录
    // 第一层，点进相册也只列第一层，卡片上的条数才和看到的一致。
    //
    // 没有扫描上限：相册多到几万本也必须能翻到最后一张卡片。
    // 第四项：这一支是不是经软链接进来的（环检测用）。
    let mut stack: Vec<(PathBuf, usize, bool, bool)> = vec![(root.to_path_buf(), 0, true, false)];
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    // 链接目标已在库内的不重复收（口径与 scan_raw / walk_into_index 完全一致）
    let mut policy = LinkPolicy::new(root, depth);

    while let Some((dir, level, is_root, via_link)) = stack.pop() {
        // 读不动（挂载点离线 / 权限不足）就跳过这一支，别当成空相册
        let Some(entries) = read_dir_entries(&dir, cache, refresh, None) else {
            continue;
        };
        let mut count = 0usize;
        let mut bytes = 0u64;
        // (mtime, path)：相册封面取最新的一张图
        let mut newest: Option<(u64, PathBuf)> = None;
        // 最早一张图的 mtime：卡片副标题的时间范围（v4.6.23）
        let mut oldest: u64 = 0;

        for entry in entries {
            let name = entry.name;
            // 系统垃圾（Thumbs.db / .DS_Store / ._*）一律不进媒体库（设计文档 3.3.7）
            if crate::core::junk::is_system_junk(&name) {
                continue;
            }
            let path = dir.join(&name);

            // 软链接：只跟本地目标（口径与 scan_raw / walk_into_index 一致）
            let mut as_dir = entry.kind == KIND_DIR;
            let mut as_file = entry.kind == KIND_FILE;
            let mut size = entry.size;
            let mut mtime = entry.mtime;
            // 解析出来的真实路径：目录分支的环检测直接复用
            let mut link_real: Option<PathBuf> = None;
            if entry.kind == KIND_LINK {
                let Some(target) = resolve_media_link(links, &path) else {
                    continue;
                };
                let Ok(real) = std::fs::canonicalize(&target) else {
                    continue;
                };
                let Ok(meta) = std::fs::metadata(&real) else {
                    continue;
                };
                if policy.already_inside(&real, meta.is_dir()) {
                    continue;
                }
                if meta.is_dir() {
                    as_dir = true;
                    link_real = Some(real);
                } else if meta.is_file() {
                    if !policy.claim_file(&real) {
                        continue;
                    }
                    as_file = true;
                    if let Some((len, at)) = link_stat(&target) {
                        size = len;
                        mtime = at;
                    }
                } else {
                    continue;
                }
            }

            if as_dir {
                // 同上：缩略图缓存目录不是相册
                if level < depth
                    && !name.starts_with('.')
                    && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                    && !crate::core::cache_dir::is_cache_dir_lexical(&path)
                {
                    let linked = via_link || entry.kind == KIND_LINK;
                    if linked {
                        // 环检测：链接子树按真实目录去重
                        let real = match link_real {
                            Some(real) => real,
                            None => match std::fs::canonicalize(&path) {
                                Ok(real) => real,
                                Err(_) => continue,
                            },
                        };
                        if !seen_real.insert(real) {
                            continue;
                        }
                    }
                    stack.push((path, level + 1, false, linked));
                }
                continue;
            }
            if !as_file {
                continue;
            }

            let ext = fs::extension_of_name(&name);
            // 图标类 SVG 不算照片
            if ext == "svg" {
                continue;
            }
            let (kind, _) = fs::classify_name(&name, &ext, false);
            if !wanted.contains(&kind) {
                continue;
            }
            count += 1;
            bytes += size;
            if mtime > 0 && (oldest == 0 || mtime < oldest) {
                oldest = mtime;
            }
            if newest
                .as_ref()
                .map(|(best, _)| mtime > *best)
                .unwrap_or(true)
            {
                newest = Some((mtime, path));
            }
        }

        // 一个媒体文件都没有的目录绝不上架（设计文档 3.4.3）
        if count == 0 {
            continue;
        }

        let name = dir
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| fs::normalize_display(&dir));
        let (mtime, cover_path) = match newest {
            Some((mtime, path)) => (Some(mtime), Some(path)),
            None => (None, None),
        };
        albums.push(RawAlbum {
            name,
            path: fs::normalize_display(&dir),
            count,
            is_root,
            cover_path,
            mtime: mtime.unwrap_or(0),
            first_mtime: oldest,
            bytes,
        });
    }

    albums
}

/// 给当前页的相册补封面 ThumbHash（一次批量查询，不逐本开连接）。
pub(super) fn build_albums(raw: &[RawAlbum], auth: &crate::core::auth::AuthStore) -> Vec<Album> {
    let mut albums: Vec<Album> = raw
        .iter()
        .map(|entry| Album {
            name: entry.name.clone(),
            path: entry.path.clone(),
            count: entry.count,
            is_root: entry.is_root,
            cover: entry
                .cover_path
                .as_ref()
                .map(|path| fs::normalize_display(path)),
            cover_hash: None,
            cover_color: None,
            modified: (entry.mtime > 0).then_some(entry.mtime),
            first_modified: (entry.first_mtime > 0).then_some(entry.first_mtime),
        })
        .collect();

    let lookup: Vec<(usize, &PathBuf)> = raw
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.cover_path.as_ref().map(|path| (index, path)))
        .collect();
    if lookup.is_empty() {
        return albums;
    }

    let keys: Vec<String> = lookup
        .iter()
        .map(|(_, path)| crate::core::thumbnail::Thumbnailer::hash_key(path))
        .collect();
    let hits = auth.thumb_hashes_get_many(&keys);
    for ((index, _), key) in lookup.iter().zip(keys.iter()) {
        if let Some(hash) = hits.get(key)
            && let Some(album) = albums.get_mut(*index)
        {
            album.cover_hash = Some(hash.clone());
            album.cover_color = average_color(hash);
        }
    }
    albums
}
