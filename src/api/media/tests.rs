/// 测试里的默认排序：新的在前
const NEWEST: media_index::Sort =
    media_index::Sort::new(media_index::SortKey::Mtime, media_index::SortDir::Desc);

use super::browse::*;
use super::index::*;
use super::*;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("asmoday-media-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 造文件并给一个可预测的 mtime（秒），方便断言排序
fn touch(dir: &Path, name: &str, mtime: u64) {
    let path = dir.join(name);
    std::fs::write(&path, b"x").unwrap();
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
}

/// 建目录软链接。Windows 没开开发者模式时会失败，调用方直接跳过这条用例。
fn try_symlink_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
}

/// 建文件软链接（同上，失败即跳过）
fn try_symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

/// 展示路径统一按 `/` 比较：Linux 本来就是 `/`，Windows 上 normalize 也会转
fn shown(path: &str) -> String {
    path.replace('\\', "/")
}

#[test]
fn app_work_directory_is_not_media() {
    let root = scratch("skip-app");
    std::fs::create_dir_all(root.join("asmoday/web")).unwrap();
    touch(&root.join("asmoday/web"), "screenshot.png", 1_700_000_100);
    touch(&root, "photo.jpg", 1_700_000_200);

    let (raw, _, counts) = scan_raw(&root, &["image"], 3, None, true, MediaSymlinkScope::Local);
    assert_eq!(
        raw.len(),
        1,
        "{:?}",
        raw.iter().map(|item| &item.display).collect::<Vec<_>>()
    );
    assert!(raw[0].display.ends_with("photo.jpg"));
    assert_eq!(counts.image, 1);
    let _ = std::fs::remove_dir_all(root);
}

/// 媒体库不重复收录：链接指向库内内容时只保留真实位置那一份
#[test]
fn symlink_into_library_is_not_duplicated() {
    let root = scratch("link-inside");
    let real = root.join("real");
    std::fs::create_dir_all(&real).unwrap();
    touch(&real, "inside.jpg", 1_700_000_100);
    if !try_symlink_dir(&real, &root.join("album"))
        || !try_symlink_file(&real.join("inside.jpg"), &root.join("cover.jpg"))
    {
        eprintln!("跳过 symlink_into_library_is_not_duplicated：当前环境不允许创建软链接");
        return;
    }

    let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
    let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
    // 链接目录与链接文件都被丢掉，只剩真实路径那一张
    assert_eq!(displays.len(), 1, "{displays:?}");
    assert!(displays[0].ends_with("/real/inside.jpg"), "{displays:?}");
    assert_eq!(counts.image, 1);

    // off 口径结果一致
    let (raw, _, _) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Off);
    let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
    assert_eq!(displays.len(), 1, "{displays:?}");
    assert!(displays[0].ends_with("/real/inside.jpg"));
}

/// 链接指向库外的真实内容（外接盘 / 别的分区）时照常收录，且多条链接
/// 指向同一份内容只收一条
#[test]
fn symlink_outside_library_is_followed_once() {
    let tag = "link-outside";
    let root = scratch(tag);
    // 库外目标：与媒体根平级的另一个目录
    let outside = std::env::temp_dir().join(format!(
        "asmoday-media-{tag}-external-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    touch(&outside, "disk2.jpg", 1_700_000_400);
    if !try_symlink_dir(&outside, &root.join("disk2"))
        || !try_symlink_file(&outside.join("disk2.jpg"), &root.join("alias.jpg"))
    {
        eprintln!("跳过 symlink_outside_library_is_followed_once：当前环境不允许创建软链接");
        return;
    }

    let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
    let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
    // 链接目录与链接文件都按链接位置收进来，且同一份 disk2.jpg 只出现一次
    assert!(
        displays
            .iter()
            .any(|item| item.ends_with("/disk2/disk2.jpg")),
        "{displays:?}"
    );
    assert!(
        displays.iter().any(|item| item.ends_with("/alias.jpg")),
        "{displays:?}"
    );
    assert_eq!(counts.image, 2, "{displays:?}");
    let _ = std::fs::remove_dir_all(&outside);
}

/// 软链接成环时扫描必须停得下来（a/back → b → a）
#[test]
fn symlink_loop_terminates() {
    let root = scratch("link-loop");
    let a = root.join("a");
    std::fs::create_dir_all(&a).unwrap();
    touch(&a, "one.jpg", 1_700_000_200);
    let b = root.join("b");
    if !try_symlink_dir(&a, &b) || !try_symlink_dir(&b, &a.join("back")) {
        eprintln!("跳过 symlink_loop_terminates：当前环境不允许创建软链接");
        return;
    }

    let (raw, _, _) = scan_raw(&root, &["image"], 6, None, true, MediaSymlinkScope::Local);
    // 真实路径去重把环挡在 a/back 之前：只该剩下 a、b 两条路径各一张
    assert!(raw.len() <= 4, "环没被拦住：{} 条", raw.len());
    assert!(
        raw.iter()
            .any(|item| shown(&item.display).ends_with("/one.jpg"))
    );
}

/// 断链不 panic、也不进库
#[test]
fn broken_symlink_is_skipped() {
    let root = scratch("link-broken");
    if !try_symlink_file(&root.join("missing.jpg"), &root.join("dead.jpg")) {
        eprintln!("跳过 broken_symlink_is_skipped：当前环境不允许创建软链接");
        return;
    }
    let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
    let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
    assert!(displays.is_empty(), "{displays:?}");
    assert_eq!(counts.image, 0);
}

/// 索引路径（walk_into_index）与内存扫描同口径：库内链接去重、库外链接收录
#[test]
fn index_walk_symlink_scope_matches_memory_scan() {
    let root = scratch("link-index");
    let real = root.join("real");
    std::fs::create_dir_all(&real).unwrap();
    touch(&real, "inside.jpg", 1_700_000_300);
    // 库外目标
    let outside = std::env::temp_dir().join(format!(
        "asmoday-media-link-index-external-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    touch(&outside, "disk2.jpg", 1_700_000_500);
    if !try_symlink_dir(&real, &root.join("album"))
        || !try_symlink_dir(&outside, &root.join("disk2"))
    {
        eprintln!("跳过 index_walk_symlink_scope_matches_memory_scan：当前环境不允许创建软链接");
        return;
    }

    let (dir, index) = index_db("link-index-db");
    let scanned = sync_index(
        &index,
        &root,
        2,
        SyncMode::Force,
        None,
        MediaSymlinkScope::Local,
    )
    .expect("索引不可用");
    assert!(scanned > 0);

    let rows = index
        .with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT path, real FROM media_assets ORDER BY path")?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap();
    // 库内链接（album）不进索引：只有真实路径一条
    assert!(
        !rows
            .iter()
            .any(|(path, _)| shown(path).ends_with("/album/inside.jpg")),
        "库内链接不该重复进索引：{rows:?}"
    );
    assert_eq!(rows.len(), 2, "{rows:?}");
    // 库外链接（disk2）按链接位置收录，real 指向真实文件
    let linked = rows
        .iter()
        .find(|(path, _)| shown(path).ends_with("/disk2/disk2.jpg"))
        .unwrap_or_else(|| panic!("库外链接没进索引：{rows:?}"));
    assert!(shown(&linked.1).ends_with("disk2.jpg"), "{linked:?}");
    drop(dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn scan_has_no_upper_limit_and_counts_every_kind() {
    let root = scratch("count");
    // 5000 张图，远超旧实现的 4000 上限
    for index in 0..5000u64 {
        touch(&root, &format!("p{index:05}.jpg"), 1_700_000_000 + index);
    }
    touch(&root, "clip.mp4", 1_700_000_000);
    touch(&root, "song.mp3", 1_700_000_000);

    let (raw, _scanned, counts) =
        scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
    assert_eq!(raw.len(), 5000, "旧实现到 4000 就截断，现在必须全都在");
    // counts 统计全部媒体文件，与 wanted 无关
    assert_eq!(counts.image, 5000);
    assert_eq!(counts.video, 1);
    assert_eq!(counts.audio, 1);

    let _ = std::fs::remove_dir_all(&root);
}

/// 图片像素宽高（v4.6.19）：时间线的等高行要真实宽高比，解不开的格式退回 None
#[test]
fn image_dims_reads_header_and_survives_broken_files() {
    let root = scratch("dims");
    let wide = root.join("wide.png");
    image::RgbImage::new(40, 20).save(&wide).unwrap();
    let tall = root.join("tall.png");
    image::RgbImage::new(20, 40).save(&tall).unwrap();

    assert_eq!(image_dims(&wide, 1, 1), Some((40, 20)));
    assert_eq!(image_dims(&tall, 1, 1), Some((20, 40)));
    // mtime/大小变了当成新文件重读（缓存不能把换过的图按旧尺寸铺）
    assert_eq!(image_dims(&wide, 2, 1), Some((40, 20)));

    // 坏文件（或 HEIC 这类没编解码器的格式）只返回 None，不 panic
    let broken = root.join("broken.jpg");
    std::fs::write(&broken, b"not an image").unwrap();
    assert_eq!(image_dims(&broken, 1, 11), None);

    let _ = std::fs::remove_dir_all(&root);
}

/// v4.9.3：一页 120 张图头串行要几十秒，必须并行跑
#[test]
fn run_parallel_actually_overlaps_jobs() {
    // 30 个任务、每个 20ms：串行要 600ms，6 路并发应在 100~200ms 完成
    let jobs: Vec<usize> = (0..30).collect();
    let started = std::time::Instant::now();
    let mut out = run_parallel(jobs, |n| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        n * 2
    });
    out.sort_unstable();
    assert_eq!(
        out,
        (0..30).map(|n| n * 2).collect::<Vec<_>>(),
        "任务不能漏也不能重"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_millis(450),
        "并发没生效，耗时 {:?}",
        started.elapsed()
    );
}

#[test]
fn cursor_paging_covers_every_item_exactly_once() {
    let root = scratch("paging");
    for index in 0..17u64 {
        touch(&root, &format!("p{index:02}.jpg"), 1_700_000_000 + index);
    }

    let (mut raw, _, _) = scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
    sort_media(&mut raw, NEWEST);
    let expected: Vec<String> = raw.iter().map(|item| item.display.clone()).collect();
    // 新的在前
    assert!(expected[0].ends_with("p16.jpg"));

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<MediaCursor> = None;
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds < 20, "分页没有收敛");
        let key = cursor_key(NEWEST, cursor.as_ref());
        let start = page_start(&raw, NEWEST, key.as_ref());
        let end = (start + 5).min(raw.len());
        for item in &raw[start..end] {
            seen.push(item.display.clone());
        }
        if end >= raw.len() {
            break;
        }
        cursor = Some(MediaCursor {
            k: raw[end - 1].mtime.to_string(),
            m: None,
            p: raw[end - 1].display.clone(),
        });
    }

    assert_eq!(seen, expected);
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), seen.len(), "翻页出现重复条目");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cursor_with_same_mtime_still_converges() {
    let root = scratch("same-mtime");
    // 同一秒内写入的一批文件（真实目录里非常常见），靠路径兜底也必须有确定顺序
    for index in 0..9u64 {
        touch(&root, &format!("same{index}.jpg"), 1_700_000_000);
    }
    let (mut raw, _, _) = scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
    sort_media(&mut raw, NEWEST);

    let mut seen = Vec::new();
    let mut cursor: Option<MediaCursor> = None;
    loop {
        let key = cursor_key(NEWEST, cursor.as_ref());
        let start = page_start(&raw, NEWEST, key.as_ref());
        let end = (start + 4).min(raw.len());
        seen.extend(raw[start..end].iter().map(|item| item.display.clone()));
        if end >= raw.len() {
            break;
        }
        cursor = Some(MediaCursor {
            k: raw[end - 1].mtime.to_string(),
            m: None,
            p: raw[end - 1].display.clone(),
        });
    }
    assert_eq!(seen.len(), 9, "mtime 相同也不能漏项或死循环");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cursor_decodes_what_encode_produced() {
    let raw = encode_cursor("1700000123", "D:/media/a.jpg");
    let cursor = decode_cursor(&raw).expect("游标必须能解回来");
    assert_eq!(cursor.key().as_deref(), Some("1700000123"));
    assert_eq!(cursor.p, "D:/media/a.jpg");
    // 手工改坏的游标当第一页处理，不报错
    assert!(decode_cursor("not-a-cursor").is_none());
}

#[test]
fn legacy_cursor_without_key_still_decodes() {
    // v4.8.x 的游标只有数字 m：升级后翻页途中刷新不能回到第一页
    let legacy = serde_json::json!({ "m": 1_700_000_123u64, "p": "D:/media/a.jpg" });
    let encoded = data_encoding::BASE64URL_NOPAD.encode(&serde_json::to_vec(&legacy).unwrap());
    let cursor = decode_cursor(&encoded).expect("老游标必须还能解");
    assert_eq!(cursor.key().as_deref(), Some("1700000123"));
    assert_eq!(cursor.p, "D:/media/a.jpg");
}

#[test]
fn albums_are_paged_and_skip_empty_dirs() {
    let root = scratch("albums");
    for (index, name) in ["a", "b", "c"].iter().enumerate() {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        touch(&dir, "1.jpg", 1_700_000_000 + index as u64);
    }
    // 空目录不是相册
    std::fs::create_dir_all(root.join("empty")).unwrap();
    // 构建/依赖目录（SKIP_DIRS）里的图不算
    let skipped = root.join("node_modules");
    std::fs::create_dir_all(&skipped).unwrap();
    touch(&skipped, "cache.jpg", 1_700_000_009);

    let mut raw = scan_albums(&root, 3, &["image"], None, false, MediaSymlinkScope::Local);
    sort_albums(&mut raw, NEWEST);
    assert_eq!(raw.len(), 3, "只该有 a/b/c 三本，空目录与 SKIP_DIRS 都不算");

    let mut seen = Vec::new();
    let mut cursor: Option<MediaCursor> = None;
    loop {
        let key = album_cursor_key(NEWEST, cursor.as_ref());
        let start = album_page_start(&raw, NEWEST, key.as_ref());
        let end = (start + 2).min(raw.len());
        seen.extend(raw[start..end].iter().map(|item| item.path.clone()));
        if end >= raw.len() {
            break;
        }
        cursor = Some(MediaCursor {
            k: album_sort_key(&raw[end - 1], NEWEST.key),
            m: None,
            p: raw[end - 1].path.clone(),
        });
    }
    assert_eq!(seen.len(), 3);

    let _ = std::fs::remove_dir_all(&root);
}

/// 文件夹墙排序（v4.6.18）：路径升序让同父目录的册子相邻，翻页不重不漏。
#[test]
fn albums_by_path_keep_siblings_together() {
    let root = scratch("albums-path");
    for rel in ["zeta/a", "alpha/b", "alpha/c", "beta"] {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        touch(&dir, "1.jpg", 1_700_000_000);
    }

    let mut raw = scan_albums(&root, 3, &["image"], None, false, MediaSymlinkScope::Local);
    let by_name = media_index::Sort::new(media_index::SortKey::Name, media_index::SortDir::Asc);
    sort_albums(&mut raw, by_name);
    let names: Vec<&str> = raw.iter().map(|item| item.name.as_str()).collect();
    // alpha 自己不放图，不算一本册；alpha/b、alpha/c 必须相邻
    assert_eq!(
        names,
        vec!["b", "c", "beta", "a"],
        "alpha 下的 b/c 必须紧挨着，跨父目录不会被按时间打散"
    );

    // 分页键与排序键同源：每页 2 本走到底，结果与一次排好的完全一致
    let expected: Vec<String> = raw.iter().map(|item| item.path.clone()).collect();
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<MediaCursor> = None;
    loop {
        let key = album_cursor_key(by_name, cursor.as_ref());
        let start = album_page_start(&raw, by_name, key.as_ref());
        let end = (start + 2).min(raw.len());
        seen.extend(raw[start..end].iter().map(|item| item.path.clone()));
        if end >= raw.len() {
            break;
        }
        cursor = Some(MediaCursor {
            k: album_sort_key(&raw[end - 1], by_name.key),
            m: None,
            p: raw[end - 1].path.clone(),
        });
    }
    assert_eq!(seen, expected);

    let _ = std::fs::remove_dir_all(&root);
}

/// 快照缓存：落定的目录第二次只读库；目录变了自动重扫；`refresh` 强制穿透。
#[test]
fn scan_reuses_snapshot_and_refresh_bypasses_it() {
    use crate::core::dir_cache;

    let root = scratch("snapshot");
    touch(&root, "a.jpg", 1_700_000_001);
    touch(&root, "b.jpg", 1_700_000_002);
    let db_dir = std::env::temp_dir().join(format!("asmoday-media-cache-{}", std::process::id()));
    let cache = dir_cache::test_cache(&db_dir);

    let snapshot = |refresh: bool| {
        let (mut raw, _, _) = scan_raw(
            &root,
            &["image"],
            0,
            Some(&cache),
            refresh,
            MediaSymlinkScope::Local,
        );
        raw.sort_by(|a, b| a.name.cmp(&b.name));
        raw.iter()
            .map(|item| (item.name.clone(), item.size, item.mtime))
            .collect::<Vec<_>>()
    };

    let first = snapshot(false);
    assert_eq!(first.len(), 2);
    assert_eq!(cache.count_media(), 0, "刚写过的目录不该进缓存");

    // 目录 mtime 要「落定」2 秒才可信，等过去再读一次，这时才会写库
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(snapshot(false), first, "缓存命中的结果必须与现扫一致");
    assert_eq!(cache.count_media(), 1, "落定后应当写入媒体快照");

    // 结构变化（新增文件）会推进目录 mtime —— 不 refresh 也能看到
    touch(&root, "c.jpg", 1_700_000_003);
    let after_add = snapshot(false);
    assert_eq!(after_add.len(), 3, "目录变了却只吃了缓存：{after_add:?}");

    // 刚动过的目录又回到「不可缓存」状态，等落定后重扫一次把新快照写进去，
    // 下面才谈得上「读到旧值」
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(snapshot(false).len(), 3);

    // 原地覆盖：文件内容与大小变了，但目录 mtime 不动。
    // 不 refresh 会读到缓存里的旧 size —— 这正是「重新扫描」按钮存在的理由。
    std::fs::write(root.join("a.jpg"), vec![b'x'; 4096]).unwrap();
    let cached_size = snapshot(false)
        .into_iter()
        .find(|(name, _, _)| name == "a.jpg")
        .map(|(_, size, _)| size)
        .unwrap_or(0);
    assert_eq!(
        cached_size, 1,
        "缓存本就应该给出旧的大小（否则这个测试没有意义）"
    );

    let refreshed = snapshot(true)
        .into_iter()
        .find(|(name, _, _)| name == "a.jpg")
        .map(|(_, size, _)| size)
        .unwrap_or(0);
    assert_eq!(refreshed, 4096, "refresh 必须真的穿透缓存重扫");
    // 穿透之后顺手把新结果写回，下次不 refresh 也是新的
    assert_eq!(
        snapshot(false)
            .into_iter()
            .find(|(name, _, _)| name == "a.jpg")
            .map(|(_, size, _)| size)
            .unwrap_or(0),
        4096
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}

/// 外部删除（不经应用）→ 下一轮扫描把缩略图缓存一起收掉（v4.9.18）。
///
/// 这是「尽快回收」的实现路径：索引扫描本来就发现「这个文件没了」，
/// 顺手把它的缓存单元删掉，不必等 90 天闲置或容量淘汰，也不用全盘 stat。
#[test]
fn sync_purges_cache_of_externally_deleted_files() {
    let root = scratch("thumb-purge-sync");
    touch(&root, "gone.jpg", 1_700_000_000);
    touch(&root, "keep.jpg", 1_700_000_001);

    let cache = scratch("thumb-purge-sync-cache");
    let (db_dir, index) = index_db("thumb-purge-sync");
    let index = index.with_thumb_cache(cache.clone());

    sync_index(
        &index,
        &root,
        1,
        SyncMode::Force,
        None,
        MediaSymlinkScope::Local,
    )
    .expect("索引不可用");

    // 手工造两个缓存单元：路径口径必须与扫描写进索引的展示串一致
    let gone_unit = crate::core::thumbnail::unit_dir(&cache, &root.join("gone.jpg"));
    let keep_unit = crate::core::thumbnail::unit_dir(&cache, &root.join("keep.jpg"));
    std::fs::create_dir_all(&gone_unit).unwrap();
    std::fs::create_dir_all(&keep_unit).unwrap();
    std::fs::write(gone_unit.join("v5-1-1-400-jpg"), b"x").unwrap();

    // 外部删掉一个文件，再强制重扫（Force 不受目录快照窗口影响）
    std::fs::remove_file(root.join("gone.jpg")).unwrap();
    sync_index(
        &index,
        &root,
        1,
        SyncMode::Force,
        None,
        MediaSymlinkScope::Local,
    )
    .expect("索引不可用");

    assert!(!gone_unit.exists(), "外部删除的条目必须回收缓存单元");
    assert!(keep_unit.exists(), "还在的条目不能误删");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache);
    let _ = std::fs::remove_dir_all(&db_dir);
}

/// 建一个走正式迁移的临时库（媒体索引要用真表）
fn index_db(tag: &str) -> (std::path::PathBuf, crate::core::media_index::MediaIndex) {
    // 名字前缀必须与 `scratch(tag)` 错开，否则会把待扫的目录一起删掉
    let dir = scratch(&format!("db-{tag}"));
    let db = dir.join("asmoday.db");
    let store = crate::core::auth::AuthStore::new(db.clone());
    store.init().unwrap();
    let index = crate::core::media_index::MediaIndex::new(db);
    (dir, index)
}

/// 索引版与内存扫描版必须是同一套口径、同一个顺序（v4.7.0）
#[test]
fn index_pages_the_same_tree_as_memory_scan() {
    let root = scratch("index-parity");
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    for index in 0..5u64 {
        touch(&root, &format!("a{index}.jpg"), 1_700_000_000 + index);
    }
    touch(&root, "clip.mp4", 1_700_000_100);
    touch(&root, "Thumbs.db", 1_700_000_000);
    touch(&root, "icon.svg", 1_700_000_000);
    for index in 0..3u64 {
        touch(&sub, &format!("s{index}.jpg"), 1_700_000_500 + index);
    }

    let (db_dir, index) = index_db("parity");
    // 深度 1：根 + sub，两层的媒体都进索引；系统垃圾与 svg 不进
    let scanned = sync_index(
        &index,
        &root,
        1,
        SyncMode::Request,
        None,
        MediaSymlinkScope::Local,
    )
    .expect("索引不可用");
    assert!(scanned >= 11, "至少要读到根与 sub 两层的条目");

    let scope = Scope::new(&fs::normalize_display(&root), 1);
    let (assets, more) = index
        .with_conn(|conn| media_index::page(conn, &scope, &["image", "video"], NEWEST, None, 100))
        .expect("查询失败");
    assert!(!more);

    let indexed: Vec<String> = assets.iter().map(|asset| asset.path.clone()).collect();
    let (mut raw, _, _) = scan_raw(
        &root,
        &["image", "video"],
        1,
        None,
        true,
        MediaSymlinkScope::Local,
    );
    sort_media(&mut raw, NEWEST);
    let expected: Vec<String> = raw.iter().map(|item| item.display.clone()).collect();
    assert_eq!(indexed, expected, "顺序与内存扫描必须完全一致");

    let counts = index
        .with_conn(|conn| media_index::totals(conn, &scope))
        .expect("计数失败");
    assert_eq!(counts, (8, 1, 0), "五张根图 + 三张 sub 图 + 一个视频");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}

/// 窗口期内不再碰树；refresh 必须穿透（「重新扫描」按钮）
#[test]
fn index_window_skips_the_walk_until_refreshed() {
    let root = scratch("index-window");
    touch(&root, "a.jpg", 1_700_000_000);
    let (db_dir, index) = index_db("window");

    assert!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Request,
            None,
            MediaSymlinkScope::Local
        )
        .unwrap()
            > 0,
        "第一次要真扫"
    );
    assert_eq!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Request,
            None,
            MediaSymlinkScope::Local
        ),
        Some(0),
        "窗口期内必须一个目录都不碰"
    );
    assert!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Force,
            None,
            MediaSymlinkScope::Local
        )
        .unwrap()
            > 0,
        "refresh 必须穿透窗口"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}

/// 后台轮询（v4.8.0）：不服从新鲜窗口，但目录戳一致时不重写行
///
/// 两件事都要成立 —— 只绕过窗口不跳过写库，等于每 5 分钟把整库重写一遍；
/// 只跳过写库不绕过窗口，后台任务第一行就返回，永远不干活。
#[test]
fn background_sync_ignores_window_but_reuses_rows() {
    let root = scratch("bg-sync");
    touch(&root, "a.jpg", 1_700_000_000);
    touch(&root, "b.mp4", 1_700_000_100);
    let (db_dir, index) = index_db("bg-sync");

    assert!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Request,
            None,
            MediaSymlinkScope::Local
        )
        .unwrap()
            > 0
    );
    // 记下隐式 rowid：replace_dir 是「先删后插」，重写就会换一批新 rowid
    let ids_before: Vec<i64> = index
        .with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT rowid FROM media_assets ORDER BY path")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            Ok(rows.filter_map(Result::ok).collect::<Vec<i64>>())
        })
        .expect("查询失败");

    // 请求模式：窗口内一步不动
    assert_eq!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Request,
            None,
            MediaSymlinkScope::Local
        ),
        Some(0)
    );
    // 后台模式：照样走树（返回条目数 > 0），但戳没变 → 一行都不重写
    assert!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Background,
            None,
            MediaSymlinkScope::Local
        )
        .unwrap()
            > 0,
        "后台轮询必须绕过窗口"
    );
    let ids_after: Vec<i64> = index
        .with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT rowid FROM media_assets ORDER BY path")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            Ok(rows.filter_map(Result::ok).collect::<Vec<i64>>())
        })
        .expect("查询失败");
    assert_eq!(ids_before, ids_after, "目录戳没变就不该重写行");

    // 目录里多一个文件 → 下一轮后台必须把它收进来
    touch(&root, "c.jpg", 1_700_000_200);
    assert!(
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Background,
            None,
            MediaSymlinkScope::Local
        )
        .unwrap()
            > 0
    );
    let total = index
        .with_conn(|conn| media_index::totals(conn, &Scope::new(&fs::normalize_display(&root), 1)))
        .expect("计数失败");
    assert_eq!(total.0, 2, "新增的那张图要被后台轮询发现");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&db_dir);
}
