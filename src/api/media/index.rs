//! 媒体索引扫描：目录遍历、软链接策略、后台增量同步与尺寸缓存。

use super::*;

/// 读一个目录的条目（带 `size` / `mtime`）：命中快照就既不 `readdir` 也不逐条 `stat`。
///
/// 这是媒体库从「每次整树重扫」变成「一次读库」的唯一入口，也是**唯一**读目录的地方。
/// `refresh = true` 时穿透缓存（前端的「重新扫描」按钮），但照样把结果写回。
///
/// 目录自己还是要 `stat` 一次的 —— 快照的失效判定全靠它（`dir_cache::stamp_of`）。
///
/// 返回 `None` 表示**读不动**（挂载点掉线、权限不足）。这与「空目录」必须区分开：
/// 把读失败当成「文件都被删了」，会让索引行和缩略图缓存整片消失（v4.9.18）。
pub(super) fn read_dir_entries(
    dir: &Path,
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    known_stamp: Option<i64>,
) -> Option<Vec<crate::core::dir_cache::MediaEntry>> {
    use crate::core::dir_cache::{self, KIND_DIR, KIND_FILE, KIND_LINK, MediaEntry};

    let display = fs::normalize_display(dir);
    // `known_stamp`：调用方（目录遍历）刚刚并发 stat 过一次，别再白跑一个往返。
    // 拿不到时（stat 失败）才自己再试一次 —— 那是错误路径，多点开销无所谓。
    let stamp = known_stamp.or_else(|| {
        std::fs::metadata(dir)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(dir_cache::stamp_of)
    });

    if !refresh
        && let (Some(cache), Some(stamp)) = (cache, stamp)
        && let Some(entries) = cache.load_media(&display, stamp)
    {
        return Some(entries);
    }

    let Ok(reader) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut entries: Vec<MediaEntry> = Vec::new();
    for entry in reader.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let (kind, size, mtime) = if file_type.is_dir() {
            (KIND_DIR, 0, 0)
        } else if file_type.is_file() {
            // 只有文件需要 size / mtime；目录与链接省掉这次 metadata
            match entry.metadata() {
                Ok(meta) => (
                    KIND_FILE,
                    meta.len(),
                    meta.modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|delta| delta.as_secs())
                        .unwrap_or(0),
                ),
                // stat 失败（权限 / 竞态删除）仍保留条目：下一层过滤会丢掉它，
                // 但如果这里直接跳过，快照就会「少一条」，比多一条更难查
                Err(_) => (KIND_FILE, 0, 0),
            }
        } else {
            (KIND_LINK, 0, 0)
        };
        entries.push(MediaEntry::new(name, kind, size, mtime));
    }
    // 顺序必须自己定死：`readdir` 的顺序不可依赖，快照命中时要复现同一顺序，
    // 相册封面这类「并列取第一个」的逻辑才不会因为缓存而换个结果
    entries.sort_by_cached_key(|entry| entry.name.to_lowercase());

    if let Some(cache) = cache
        && let Some(stamp) = stamp
    {
        cache.store_media(&display, stamp, &entries);
    }
    Some(entries)
}

/// 媒体库侧的软链接解析：`Some(最终目标)` 表示可以按目标处理，`None` 表示丢掉。
///
/// 和文件管理不同，这里**只跟随目标在本机文件系统上的链接**。媒体库是主动遍历，
/// 跟着一条指向 rclone / NFS / SMB 的链接走，会把整棵远程树拖进索引：NAS 上单次
/// readdir 数百毫秒、对象存储按请求计费、目标离线还会把这一轮扫描卡在超时上。
/// 远程目录应当直接配成挂载点，而不是靠链接拖进来。
///
/// 逐跳解析：每一跳先 `read_link` 拿文本、词法绝对化，再交给
/// [`crate::core::fs_kind`] 判定落在哪种文件系统上，**判定为远程就直接放弃，
/// 不对目标发起 stat** —— 在离线的网络挂载上，那次 stat 会阻塞到超时。
pub(super) fn resolve_media_link(scope: MediaSymlinkScope, link: &Path) -> Option<PathBuf> {
    if scope == MediaSymlinkScope::Off {
        return None;
    }
    let mut current = link.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        let text = std::fs::read_link(&current).ok()?;
        let raw = if text.is_absolute() {
            text
        } else {
            match current.parent() {
                Some(parent) => parent.join(&text),
                None => text,
            }
        };
        let target = crate::core::fs_kind::lexical_absolute(&raw)?;
        if crate::core::fs_kind::is_remote_path(&target) {
            return None;
        }
        // 到这里目标已经确认在本地文件系统上，lstat 不会触网
        let meta = std::fs::symlink_metadata(&target).ok()?;
        if meta.file_type().is_symlink() {
            current = target;
            continue;
        }
        return Some(target);
    }
    None
}

/// 软链接目标被判定可跟随之后，取它的 size / mtime。
///
/// 链接条目本身带着的是「链接文件」的大小（一个几十字节的 inode），直接塞进索引
/// 会让相册卡片显示错误的体积、排序也按链接文件的时间走，所以要用目标自己的元数据。
pub(super) fn link_stat(target: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(target).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|delta| delta.as_secs())
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

/// 走一遍目录树，只做 readdir + 分类 + 一次 metadata。
///
/// **没有扫描上限**：媒体库和文件管理一样，必须能看到最后一条。`counts` 统计的是
/// 全部媒体文件（不受 `wanted` 限制），前端据此显示「库里到底有多少」。
pub(super) fn scan_raw(
    root: &Path,
    wanted: &[&str],
    depth: usize,
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    links: MediaSymlinkScope,
) -> (Vec<RawMedia>, usize, KindCounts) {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};

    let mut out = Vec::new();
    let mut counts = KindCounts::default();
    let mut scanned = 0usize;
    // 第三项：这一支是不是经软链接进来的。链接子树的真实目录要单独去重，
    // 否则 a → b → a 这种环会让扫描转不完。
    let mut queue: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut policy = LinkPolicy::new(root, depth);

    while let Some((dir, level, via_link)) = queue.pop() {
        // 读不动就跳过这一支：不能把「离线/无权限」当「文件都被删了」
        let Some(entries) = read_dir_entries(&dir, cache, refresh, None) else {
            continue;
        };
        scanned += entries.len();
        // 一次 normalize 给这一层的所有条目复用（原来每条都算一次）
        let folder = fs::normalize_display(&dir);

        for entry in entries {
            let name = entry.name;
            // 系统垃圾（Thumbs.db / .DS_Store / ._* / ~$*）一律不进媒体库，
            // 否则相册里会混进一堆打不开的元数据文件（设计文档 3.3.7）
            if crate::core::junk::is_system_junk(&name) {
                continue;
            }
            let path = dir.join(&name);

            // 软链接先解析：判定为远程（rclone / NFS / SMB …）或断链的直接丢掉，
            // 本地的按目标类型继续走下面目录 / 文件两条分支。
            let mut as_dir = entry.kind == KIND_DIR;
            let mut as_file = entry.kind == KIND_FILE;
            let mut size = entry.size;
            let mut mtime = entry.mtime;
            // 解析出来的真实路径：目录分支的环检测直接复用，省一次 canonicalize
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
                // 目标本来就在这座库里：真实位置自己会被扫到，收进来就是重复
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
                // 缩略图缓存目录绝不进媒体库：
                // 缓存里的图会被再缩略图一遍，产物写回同一目录，越扫越多。
                if level < depth
                    && !name.starts_with('.')
                    && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                    && !crate::core::cache_dir::is_cache_dir_lexical(&path)
                {
                    let linked = via_link || entry.kind == KIND_LINK;
                    if linked {
                        // 只有链接可能成环：按真实目录去重，见过就整支跳过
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
                    queue.push((path, level + 1, linked));
                }
                continue;
            }
            if !as_file {
                continue;
            }

            let ext = fs::extension_of_name(&name);
            // 图标类 SVG 不算「照片」
            if ext == "svg" {
                continue;
            }
            let (kind, _) = fs::classify_name(&name, &ext, false);
            match kind {
                "image" => counts.image += 1,
                "video" => counts.video += 1,
                "audio" => counts.audio += 1,
                _ => {}
            }
            if !wanted.contains(&kind) {
                continue;
            }

            out.push(RawMedia {
                name,
                display: fs::normalize_display(&path),
                folder: folder.clone(),
                path,
                size,
                mtime,
                kind,
                ext,
            });
        }
    }

    (out, scanned, counts)
}

pub(crate) fn sync_index(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    mode: SyncMode,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
) -> Option<usize> {
    let _serial = SYNC_SERIAL.lock().ok()?;
    let refresh = mode.refresh();
    let scope = Scope::new(&fs::normalize_display(root), depth);

    // 阶段 1（短锁，毫秒级）：窗口判定 + Force 时清字幕负缓存。
    // 命中窗口直接返回 —— 常规浏览路径一步 IO 都不做，这条必须先于走树。
    let window_hit = index.with_conn(|conn| {
        if mode.honors_window()
            && let Some((synced_depth, at)) = media_index::synced(conn, &scope.root)?
            && synced_depth >= depth as i64
            && (crate::core::auth::now_secs().max(0) as u64).saturating_sub(at)
                <= media_index::FRESH
        {
            return Ok(true);
        }
        // 用户点「重新扫描」（Force）：连带清掉字幕缓存。给视频补了 .srt 之后
        // 视频自身的 mtime 不变，不清负缓存就要等 7 天 TTL 才看得见。
        if refresh {
            media_index::subtitles_clear(conn);
            media_index::lyrics_clear(conn);
        }
        Ok(false)
    })?;
    if window_hit {
        crate::log_debug!("media index: scan window hit for {}", scope.root);
        return Some(0);
    }

    let started = std::time::Instant::now();
    // 阶段 2 + 3：走树（锁外纯 IO）+ 每批两次短锁（查戳 / 写行），
    // 末尾一个短事务收尾（尾批 flush + prune + mark_synced）。
    let outcome = walk_into_index(index, root, &scope, refresh, cache, links)?;
    crate::log_debug!(
        "media index synced: {} ({} entries, {}ms)",
        scope.root,
        outcome.0,
        started.elapsed().as_millis()
    );

    // 缓存回收放在数据库锁之外：删目录是纯文件操作，不该占着索引那条连接。
    // 只处理扫描**确认消失**的条目（外部删除 / 改名）；读不动的子树已在扫描里排除。
    if let Some(cache_dir) = index.thumb_cache() {
        let units = crate::core::thumbnail::purge_paths(cache_dir, &outcome.1);
        if units > 0 {
            crate::log_debug!("thumbnail cache: purged {units} units for externally deleted files");
        }
    }
    Some(outcome.0)
}

/// 一批目录一个事务。只做写，不夹任何文件系统调用 —— 事务时长直接等于写锁时长。
pub(super) fn flush_dirs(
    conn: &rusqlite::Connection,
    batch: &mut Vec<PendingDir>,
) -> rusqlite::Result<Vec<String>> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }
    let mut removed: Vec<String> = Vec::new();
    let tx = conn.unchecked_transaction()?;
    for item in batch.iter() {
        removed.extend(media_index::replace_dir(
            &tx,
            &item.dir,
            item.depth,
            item.stamp,
            &item.assets,
        )?);
    }
    tx.commit()?;
    batch.clear();
    Ok(removed)
}

/// 走一遍树并把每个目录的结果写进索引（v4.9.20 起不再整树持锁）。
///
/// 与 `scan_raw` 的口径必须完全一致（junk / svg / SKIP_DIRS / 深度 / 分类），
/// 否则「索引版」和「回退版」会给出两套结果。
///
/// 锁的形态：走树与构建 `Asset` 全程不碰索引连接；每批 `WALK_IO` 个目录
/// 只拿两次短锁 —— 一次批量查目录戳（毫秒级 SELECT），一次写行
/// （`flush_dirs` 的事务时长 = 写锁时长）。整树扫描期间其他请求的阻塞
/// 从「秒到分钟」降到「单批几毫秒」。
pub(super) fn walk_into_index(
    index: &MediaIndex,
    root: &Path,
    scope: &Scope,
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
) -> Option<(usize, Vec<String>)> {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};
    use std::collections::HashMap;

    let depth = (scope.max_depth - scope.min_depth).max(0) as usize;
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 这一轮读不动的目录：只保护、不删除（挂载点掉线 ≠ 用户删了文件）
    let mut unreadable: Vec<String> = Vec::new();
    // 确认消失的条目路径：扫描结束后统一回收缩略图缓存
    let mut removed: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut dirs = 0usize;
    let mut reused = 0usize;
    let mut io_time = std::time::Duration::ZERO;
    let mut stack: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    // 经链接进入的子树按真实目录去重（环检测）：普通目录树本身无环，不必为此多付
    // 一次 canonicalize。
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    // 链接目标已在库内的不重复收（口径与 scan_raw 完全一致）
    let mut policy = LinkPolicy::new(root, depth);
    // 首次建库要写两万行。**读盘与写库必须分开**：NAS 上 readdir 一个目录 250ms，
    // 要是把 readdir 包在事务里，写锁会被持有几十秒，登录 / 上传 / 缩略图缓存
    // 全部撞 `database is locked`（v4.8.0 修的就是这个）。现在循环只做读，
    // 攒够一批才开一个几毫秒的写事务。
    let mut batch: Vec<PendingDir> = Vec::new();

    // 每批并发探测这么多目录。瓶颈是「每目录一次网络往返」而不是带宽，
    // 所以重叠延迟几乎线性收益；16 路是 SMB 会话能舒服消化的量级。
    const WALK_IO: usize = 16;

    while !stack.is_empty() {
        let take = stack.len().min(WALK_IO);
        let dir_batch: Vec<(PathBuf, usize, bool)> = stack.split_off(stack.len() - take);

        // 第一步：并发拿目录 mtime（这一层名字集合的版本号）。
        // 以前是「遍历一个、stat 一个、再 readdir」，三个网络往返串着走；
        // 现在 stat 这一层 16 路重叠，结果直接喂给 read_dir_entries 复用。
        // 并发做完「stat + readdir」两件事。同一批 16 路重叠，快照命中时只剩一次 stat。
        // `DirCache` 内部是 `Mutex<Connection>`，跨线程安全；索引连接留在调用方，
        // 因为 rusqlite 的 `Connection` 不是 `Sync`。
        let fetch_started = std::time::Instant::now();
        let mut listings: Vec<DirListing> =
            run_parallel_n(dir_batch, WALK_IO, |(dir, level, via_link)| {
                let stamp = std::fs::metadata(&dir)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(crate::core::dir_cache::stamp_of);
                let entries = read_dir_entries(&dir, cache, refresh, stamp);
                (dir, level, via_link, stamp, entries)
            });
        io_time += fetch_started.elapsed();

        // 先算好展示串（短锁内外都要用），再拿一次短锁批量查这批目录的库里戳
        let displays: Vec<String> = listings
            .iter()
            .map(|(dir, level, _, _, _)| {
                if *level == 0 {
                    scope.root.clone()
                } else {
                    fs::normalize_display(dir)
                }
            })
            .collect();
        let stamps: HashMap<String, Option<i64>> = index.with_conn(|conn| {
            let mut map = HashMap::with_capacity(displays.len());
            for display in &displays {
                map.insert(display.clone(), media_index::dir_stamp(conn, display)?);
            }
            Ok(map)
        })?;

        for ((dir, level, via_link, stamp, entries), display) in listings.drain(..).zip(displays) {
            // 读不动（挂载点掉线 / 权限不足）：这一支保持原样，既不重写行、
            // 也不让 prune 把它和它的子孙当成「外部删除」（v4.9.18）
            let Some(entries) = entries else {
                unreadable.push(display);
                continue;
            };
            visited.insert(display.clone());
            dirs += 1;
            scanned += entries.len();
            // 快照命中（戳一致）就认为库里这一目录的行还是对的；`stamp` 取不到时一律重写
            let unchanged =
                !refresh && stamp.is_some() && stamps.get(&display).copied().flatten() == stamp;
            if unchanged {
                reused += 1;
            }

            let mut assets: Vec<media_index::Asset> = Vec::new();
            for entry in entries {
                let name = entry.name;
                if crate::core::junk::is_system_junk(&name) {
                    continue;
                }
                let path = dir.join(&name);

                // 软链接：本地目标才跟，远程（rclone / NFS / SMB …）与断链一律丢掉
                let mut as_dir = entry.kind == KIND_DIR;
                let mut as_file = entry.kind == KIND_FILE;
                let mut size = entry.size;
                let mut mtime = entry.mtime;
                // 缩略图键 / open 用真实文件；展示路径仍是链接路径
                let mut real_path = path.clone();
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
                    // 目标本来就在这座库里：真实位置自己会被扫到，收进来就是重复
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
                        real_path = target;
                    } else {
                        continue;
                    }
                }

                if as_dir {
                    if level < depth
                        && !name.starts_with('.')
                        && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                        && !crate::core::cache_dir::is_cache_dir_lexical(&path)
                    {
                        let linked = via_link || entry.kind == KIND_LINK;
                        if linked {
                            // 环检测：链接子树按真实目录去重，见过就整支跳过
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
                        stack.push((path, level + 1, linked));
                    }
                    continue;
                }
                if !as_file {
                    continue;
                }
                let ext = fs::extension_of_name(&name);
                if ext == "svg" {
                    continue;
                }
                let (kind, _) = fs::classify_name(&name, &ext, false);
                if !matches!(kind, "image" | "video" | "audio") || unchanged {
                    continue;
                }
                assets.push(media_index::Asset {
                    path: fs::normalize_display(&path),
                    // 展示串是给前端用的（`//server/share`），真实串是给缩略图键和 open 用的
                    real: real_path.to_string_lossy().to_string(),
                    name,
                    dir: display.clone(),
                    kind: kind.to_string(),
                    ext,
                    size,
                    mtime,
                });
            }

            if !unchanged {
                batch.push(PendingDir {
                    dir: display,
                    depth: scope.depth_of(level),
                    stamp: stamp.unwrap_or(0),
                    assets,
                });
            }
        }

        // 这一批的写行进短锁（事务时长 = 写锁时长，毫秒级）
        if batch.len() >= media_index::CHUNK {
            removed.extend(index.with_conn(|conn| flush_dirs(conn, &mut batch))?);
        }
    }
    // 收尾短事务：尾批 flush + prune + mark_synced。
    // 批与批之间目录可能被并发改动（上传失效 / 另一轮扫描），与旧版
    // 「整树持锁 = 快照」相比这是可接受的弱化：prune 已用 `unreadable`
    // 保护挂载点掉线，漏网的死行由下一轮自愈。
    // 这次没走到的目录（外面删掉了）连同条目一起清掉，索引不能留死行；
    // 读不动的子树原地保留 —— 否则网络抖一下整棵树就被当成删除。
    index.with_conn(|conn| {
        let tail = flush_dirs(conn, &mut batch)?;
        let tx = conn.unchecked_transaction()?;
        let pruned = media_index::prune(&tx, scope, &visited, &unreadable)?;
        tx.commit()?;
        media_index::mark_synced(conn, &scope.root, depth)?;
        removed.extend(tail);
        removed.extend(pruned);
        Ok(())
    })?;

    crate::log_debug!(
        "media index walk: {} dirs ({} reused from mtime, write skipped), read_dir {}ms",
        dirs,
        reused,
        io_time.as_millis()
    );
    Some((scanned, removed))
}

pub(super) fn image_dims(path: &Path, mtime: u64, size: u64) -> Option<(u32, u32)> {
    if let Ok(cache) = IMAGE_DIMS.lock()
        && let Some(hit) = cache.get(path)
        && hit.mtime == mtime
        && hit.size == size
    {
        return hit.dims;
    }
    // 解不开的格式（HEIC/AVIF 等）返回 None，前端回落到默认比例，不影响列表
    let dims = image::image_dimensions(path).ok();
    if let Ok(mut cache) = IMAGE_DIMS.lock() {
        if cache.len() >= IMAGE_DIMS_CAP {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), DimEntry { mtime, size, dims });
    }
    dims
}

/// 把一批「每条都要碰一次文件」的活并行跑掉（v4.9.3）。
///
/// 顺序不保证 —— 每条任务的返回值里都带着自己的下标，调用方按它归位。
/// 只有一两条时不值得开线程，直接串行（省掉建线程的固定开销）。
pub(super) fn run_parallel<T, R>(jobs: Vec<T>, worker: impl Fn(T) -> R + Sync) -> Vec<R>
where
    T: Send,
    R: Send,
{
    run_parallel_n(jobs, DIMS_THREADS, worker)
}

/// 指定并发度的版本。
///
/// 目录遍历用 16 路：那里的瓶颈是「每个目录一次网络往返」，重叠延迟几乎线性收益；
/// 而读文件头是 CPU + 磁盘混合，6 路更稳（并发太高反而把 SMB 会话挤爆）。
pub(super) fn run_parallel_n<T, R>(
    jobs: Vec<T>,
    threads: usize,
    worker: impl Fn(T) -> R + Sync,
) -> Vec<R>
where
    T: Send,
    R: Send,
{
    let total = jobs.len();
    if total == 0 {
        return Vec::new();
    }
    if total == 1 {
        let job = jobs.into_iter().next().unwrap();
        return vec![worker(job)];
    }
    let queue = std::sync::Mutex::new(jobs.into_iter());
    let done = std::sync::Mutex::new(Vec::with_capacity(total));
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(total) {
            scope.spawn(|| {
                loop {
                    // 取任务只锁一瞬间，真正的读盘在锁外
                    let job = match queue.lock() {
                        Ok(mut guard) => guard.next(),
                        Err(_) => None,
                    };
                    let Some(job) = job else {
                        break;
                    };
                    let out = worker(job);
                    if let Ok(mut guard) = done.lock() {
                        guard.push(out);
                    }
                }
            });
        }
    });
    done.into_inner().unwrap_or_default()
}

/// 并发读一批图头，返回 `(位置, 缓存键, mtime, size, 宽高)`
pub(super) fn read_dims_parallel(jobs: Vec<DimJob>) -> Vec<DimResult> {
    run_parallel(jobs, |(position, key, path, mtime, size)| {
        (position, key, mtime, size, image_dims(&path, mtime, size))
    })
}

/// 后台预热音频标签与时长（v4.9.8）。
///
/// 音乐库列表现在只查缓存，缓存冷的时候首开还是慢（每首要读一次 ID3 + 一遍音频流）。
/// 索引器每轮顺手补一批，用户重启几分钟后音乐库就是秒开。
/// 返回补了多少首。
pub fn warm_audio_meta(index: &MediaIndex) -> usize {
    const BATCH: usize = 40;
    let mut done = 0usize;
    while let Some(rows) = index.with_conn(|conn| Ok(media_index::audio_missing_meta(conn, BATCH)))
    {
        if rows.is_empty() {
            break;
        }
        let batch = rows.len();
        let probed = run_parallel(rows, |(path, mtime, size)| {
            let file = PathBuf::from(&path);
            let tags = crate::core::audio_tags::read_tags(&file);
            let ms = crate::core::audio_tags::read_duration_ms(&file);
            (path, mtime, size, tags, ms)
        });
        let _ = index.with_conn(|conn| {
            let tags_rows: Vec<(&str, u64, u64, &crate::core::audio_tags::TrackTags)> = probed
                .iter()
                .map(|(path, mtime, size, tags, _)| (path.as_str(), *mtime, *size, tags))
                .collect();
            media_index::tags_put_many(conn, &tags_rows);
            let ms_rows: Vec<(&str, u64, u64, u64)> = probed
                .iter()
                .map(|(path, mtime, size, _, ms)| (path.as_str(), *mtime, *size, ms.unwrap_or(0)))
                .collect();
            media_index::durations_put_many(conn, &ms_rows);
            Ok(())
        });
        done += batch;
        if batch < BATCH {
            break;
        }
    }
    done
}
