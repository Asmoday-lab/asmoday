use super::engine::*;
use super::*;

/// 测试用落盘根（等价于「挂载点 m0 的根目录」）
fn test_root(path: &Path) -> DownloadRoot {
    DownloadRoot {
        mount_id: "m0".into(),
        mount_name: "test".into(),
        rel: String::new(),
        path: path.to_path_buf(),
        online: true,
    }
}

/// aria2 手册的 offset 例子：A,B,C 时 `tellWaiting(-1, 2)` → C,B；
/// 而 tellStopped 内部是「最新在前」，需先转成「最早停止的在前」再取窗口。
#[test]
fn window_slice_matches_aria2_offset_semantics() {
    fn gids(items: &[serde_json::Value]) -> Vec<String> {
        items
            .iter()
            .map(|item| item["gid"].as_str().unwrap_or("").to_string())
            .collect()
    }
    let queue = |names: &[&str]| -> Vec<serde_json::Value> {
        names
            .iter()
            .map(|name| serde_json::json!({ "gid": name }))
            .collect()
    };
    let waiting = queue(&["A", "B", "C"]);
    assert_eq!(
        gids(&window_slice(waiting.clone(), WindowList::Waiting, 0, 1)),
        vec!["A"]
    );
    assert_eq!(
        gids(&window_slice(waiting.clone(), WindowList::Waiting, 1, 2)),
        vec!["B", "C"]
    );
    assert_eq!(
        gids(&window_slice(waiting.clone(), WindowList::Waiting, -1, 2)),
        vec!["C", "B"]
    );
    assert_eq!(
        gids(&window_slice(waiting.clone(), WindowList::Waiting, -2, 1)),
        vec!["B"]
    );

    let stopped = queue(&["C", "B", "A"]); // 内部顺序：最新在前
    assert_eq!(
        gids(&window_slice(
            stopped.clone(),
            WindowList::Stopped,
            -1,
            1000
        )),
        vec!["C", "B", "A"]
    );
    assert_eq!(
        gids(&window_slice(stopped.clone(), WindowList::Stopped, 0, 1)),
        vec!["A"]
    );
    assert!(window_slice(stopped, WindowList::Stopped, -9, 1000).is_empty());
}

#[test]
fn trackers_are_normalized_and_deduped() {
    // 换行 / 逗号 / 空格混写都要能吃下（前端一行一个，aria2 是逗号）
    let raw = vec![
        "udp://tracker.example:6969/announce\nhttps://t2.example/announce".to_string(),
        "  https://t2.example/announce  ".to_string(),
        "ftp://nope.example/announce".to_string(),
        "udp://".to_string(),
    ];
    let update = normalize_trackers(&raw);
    assert_eq!(
        update.trackers,
        vec![
            "udp://tracker.example:6969/announce",
            "https://t2.example/announce"
        ]
    );
    // 非法 scheme 与空主机名都要报出来，而不是静默吞掉
    assert_eq!(update.rejected.len(), 2);
    // 上限：第 201 条开始丢弃
    let many: Vec<String> = (0..MAX_TRACKERS + 5)
        .map(|i| format!("udp://t{i}.example:6969/announce"))
        .collect();
    let capped = normalize_trackers(&many);
    assert_eq!(capped.trackers.len(), MAX_TRACKERS);
    assert_eq!(capped.rejected.len(), 5);
    // 空输入 = 清空列表（合法请求）
    assert!(normalize_trackers(&[]).trackers.is_empty());
}

#[test]
fn magnet_gets_trackers_appended_once() {
    let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=ubuntu";
    let once = magnet_with_trackers(magnet, &["udp://tracker.example:6969/announce".into()]);
    assert!(once.starts_with(magnet));
    assert!(once.ends_with("&tr=udp%3A%2F%2Ftracker.example%3A6969%2Fannounce"));

    // 重复保存同一份列表不能把同一条 tracker 加两遍
    let twice = magnet_with_trackers(&once, &["udp://tracker.example:6969/announce".into()]);
    assert_eq!(once.matches("tr=").count(), 1);
    assert_eq!(twice.matches("tr=").count(), 1);

    // 40 位裸 info hash 先补成 magnet 再追加
    let bare = "0123456789abcdef0123456789abcdef01234567";
    let from_bare = magnet_with_trackers(bare, &["https://t.example/announce".into()]);
    assert!(from_bare.starts_with("magnet:?xt=urn:btih:"));
    assert!(from_bare.ends_with("&tr=https%3A%2F%2Ft.example%2Fannounce"));

    // 编码后的形态必须能被 librqbit 解回原值（否则 tracker 会被静默丢掉）
    let parsed = librqbit::Magnet::parse(&once).expect("rewritten magnet parses");
    assert_eq!(
        parsed.trackers,
        vec!["udp://tracker.example:6969/announce".to_string()]
    );

    // 没有配置时不改原串（别给客户端造出一个「被我们改过」的 URI）
    assert_eq!(magnet_with_trackers(magnet, &[]), magnet);
}

#[test]
fn tracker_list_is_runtime_replaceable() {
    let dir = std::env::temp_dir().join(format!("asmoday-trackers-{}", new_gid()));
    std::fs::create_dir_all(&dir).unwrap();
    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret".into(),
        vec![test_root(&dir)],
        4,
        2,
        true,
        None,
    );
    assert!(manager.trackers().is_empty());
    manager.replace_trackers(vec!["udp://t.example:6969/announce".into()]);
    assert_eq!(
        manager.trackers(),
        vec!["udp://t.example:6969/announce".to_string()]
    );
    // 全局选项按 aria2 形状暴露（逗号分隔），客户端据此回显
    assert_eq!(
        manager
            .global_options()
            .get("bt-tracker")
            .and_then(Value::as_str),
        None,
        "BT 关掉时不声明 bt-tracker"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn split_segments_even_and_remainder() {
    let segs = split_segments(100, 8);
    assert_eq!(segs.len(), 8);
    assert_eq!(segs[0].start, 0);
    assert_eq!(segs[7].end, 99);
    for pair in segs.windows(2) {
        assert_eq!(pair[1].start, pair[0].end + 1);
    }
    // 小于段数
    let tiny = split_segments(3, 8);
    assert_eq!(tiny.len(), 3);
    assert_eq!(tiny[2].end, 2);
    // 零长度
    assert!(split_segments(0, 8).is_empty());
    // 单段
    let one = split_segments(10, 1);
    assert_eq!(one.len(), 1);
    assert_eq!((one[0].start, one[0].end), (0, 9));
}

#[test]
fn filenames_are_derived_safely() {
    assert_eq!(filename_from_url("http://x/a/b/big.zip?t=1"), "big.zip");
    assert_eq!(filename_from_url("http://x/"), "index.html");
    assert_eq!(
        filename_from_url("http://x/a/b/%E6%8A%A5%E5%91%8A.pdf"),
        "报告.pdf"
    );
    // percent-decode 之后才净化：/ 与 .. 都不能变成路径成分（aria2 fixTaintedBasename）
    assert_eq!(filename_from_url("http://x/a%2Fb%2Fevil"), "a%2Fb%2Fevil");
    assert_eq!(filename_from_url("http://x/%2E%2E%2Fescape"), "..%2Fescape");
    assert_eq!(filename_from_url("http://x/.."), "index.html");
    assert_eq!(
        filename_from_disposition("attachment; filename=\"report.pdf\""),
        Some("report.pdf".to_string())
    );
    assert_eq!(
        filename_from_disposition("attachment; filename*=UTF-8''%E6%8A%A5%E5%91%8A.pdf"),
        Some("报告.pdf".to_string())
    );
    // RFC 6266：扩展形式优先于 filename=
    assert_eq!(
        filename_from_disposition("attachment; filename=\"old.bin\"; filename*=UTF-8''new.bin"),
        Some("new.bin".to_string())
    );
    // CD 名带路径成分 / 穿越片段 → 整段忽略，退回 URL 名
    assert_eq!(
        filename_from_disposition("attachment; filename=\"../escape\""),
        None
    );
    assert_eq!(
        filename_from_disposition("attachment; filename=\"a\\b\""),
        None
    );
    assert!(is_safe_filename("ok.bin"));
    assert!(!is_safe_filename("../escape"));
    assert!(!is_safe_filename("a/b"));
    assert!(!is_safe_filename("a\\b"));
    assert!(!is_safe_filename("..hidden.."));
}

#[test]
fn aria2_auto_renaming_shapes() {
    assert_eq!(renamed_candidate("file.zip", 1), "file.1.zip");
    assert_eq!(renamed_candidate("archive.tar.gz", 3), "archive.tar.3.gz");
    assert_eq!(renamed_candidate("noext", 9), "noext.9");
    // 隐藏文件没有扩展名，数字只能追加在末尾（aria2 的 idx != 0 规则）
    assert_eq!(renamed_candidate(".hidden", 2), ".hidden.2");
}

#[test]
fn aria2_option_flags_default_and_override() {
    let empty: Vec<(String, String)> = Vec::new();
    assert!(!option_flag(&empty, "allow-overwrite", false));
    assert!(option_flag(&empty, "auto-file-renaming", true));
    let flags = vec![
        ("allow-overwrite".into(), "true".into()),
        ("auto-file-renaming".into(), "false".into()),
    ];
    assert!(option_flag(&flags, "allow-overwrite", false));
    assert!(!option_flag(&flags, "auto-file-renaming", true));
}

#[test]
fn disposition_charset_follows_aria2_flag() {
    // filename* 自带 UTF-8，不受 charset 开关影响
    let both = b"attachment; filename=\"caf\xe9.pdf\"; filename*=UTF-8''new.bin";
    assert_eq!(
        filename_from_disposition(&decode_disposition_bytes(both, false)),
        Some("new.bin".to_string())
    );
    let latin = b"attachment; filename=\"caf\xe9.pdf\"";
    assert_eq!(
        filename_from_disposition(&decode_disposition_bytes(latin, false)),
        Some("caf\u{e9}.pdf".to_string())
    );
    assert_eq!(
        filename_from_disposition(&decode_disposition_bytes(latin, true)),
        Some("caf\u{fffd}.pdf".to_string())
    );
}

#[test]
fn percent_decode_handles_utf8() {
    assert_eq!(percent_decode("%E4%B8%AD%E6%96%87"), "中文");
    assert_eq!(percent_decode("plain"), "plain");
    assert_eq!(percent_decode("bad%2"), "bad%2");
}

#[test]
fn path_prefix_guard_rejects_escape() {
    let root = Path::new("/data/downloads");
    assert!(path_contains(root, Path::new("/data/downloads/a/b.bin")));
    assert!(path_contains(root, Path::new("/data/downloads")));
    // 前缀撞名不算包含
    assert!(!path_contains(root, Path::new("/data/downloads-extra/x")));
    assert!(!path_contains(root, Path::new("/data")));
    assert!(!path_contains(Path::new(""), Path::new("/data")));
}

#[test]
fn segments_fit_rejects_stale_control() {
    let good = vec![SegmentState {
        start: 0,
        end: 9,
        done: 3,
    }];
    assert!(segments_fit(&good, 10));
    let stale = vec![SegmentState {
        start: 0,
        end: 99,
        done: 3,
    }];
    assert!(!segments_fit(&stale, 10));
}

#[tokio::test]
async fn task_lifecycle_remove_and_purge() {
    let base = std::env::temp_dir().join("asmoday-dl-lifecycle");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    // 不可达端口：任务创建成功，随后自己走向 error
    let gid = manager
        .add_uri(
            vec!["http://127.0.0.1:9/nothing.bin".into()],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("nothing.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(gid.len(), 16);

    // 等 error 落定（三级探测各要过一趟代理，本机环境单跳可到 2s）
    for _ in 0..150 {
        if manager
            .tell_stopped()
            .await
            .iter()
            .any(|t| t["gid"] == gid.as_str())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stopped = manager.tell_stopped().await;
    let entry = stopped.iter().find(|t| t["gid"] == gid.as_str()).unwrap();
    assert_eq!(entry["status"], "error");
    assert!(entry["errorCode"].as_u64().unwrap_or(0) != 0);
    // tellStatus 关键字段齐全（AriaNg 直接绑定这些键）
    assert!(entry["totalLength"].is_u64());
    assert!(entry["completedLength"].is_u64());
    assert!(entry["downloadSpeed"].is_u64());
    assert!(entry["connections"].is_u64());
    assert!(entry["errorMessage"].is_string());

    // removeDownloadResult 删得掉已停止任务；purge 清空
    assert!(manager.remove_result(&gid).await.is_ok());
    assert!(manager.remove_result(&gid).await.is_err());
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 暂停的任务只属于 waiting 族（aria2 语义），不能同时出现在 tellStopped
/// —— 否则客户端的「已停止」页会多出一条还能继续的条目（v4.9.31）。
#[tokio::test]
async fn paused_task_stays_out_of_stopped_list() {
    let base = std::env::temp_dir().join("asmoday-dl-paused");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        1,
        true,
        None,
    ));
    // 只接受连接、不回响应：任务停在「等响应头」，暂停一定来得及
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });

    let gid = manager
        .add_uri(
            vec![format!("http://{addr}/slow.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("slow.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.pause(&gid).await.unwrap();

    let waiting = manager.tell_waiting().await;
    let entry = waiting.iter().find(|t| t["gid"] == gid.as_str()).unwrap();
    assert_eq!(entry["status"], "paused");
    assert!(
        !manager
            .tell_stopped()
            .await
            .iter()
            .any(|t| t["gid"] == gid.as_str()),
        "paused 不该出现在 tellStopped"
    );

    // 继续后回到 active/waiting，再移除收尾
    manager.unpause(&gid).await.unwrap();
    let status = manager.status_with_keys(&gid, None).await.unwrap()["status"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(matches!(status.as_str(), "active" | "waiting"), "{status}");
    manager.remove(&gid).await.unwrap();
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 刷新密钥（v4.9.36）：旧 `token:` 立即失效、新值生效，不需要重建管理器。
#[tokio::test]
async fn rotated_secret_invalidates_old_token() {
    let base = std::env::temp_dir().join("asmoday-dl-secret");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        1,
        true,
        None,
    );
    assert!(manager.secret_matches("token:secret1"));
    assert!(!manager.secret_matches("token:secret2"));
    // aria2 语义：必须带 `token:` 前缀，裸密钥不算
    assert!(!manager.secret_matches("secret1"));

    manager.replace_secret("secret2".into());
    assert!(!manager.secret_matches("token:secret1"));
    assert!(manager.secret_matches("token:secret2"));
    assert_eq!(manager.secret(), "secret2");

    // 引擎关闭时任何 key 都不放行
    let disabled = DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        1,
        false,
        None,
    );
    assert!(!disabled.secret_matches("token:secret1"));
    let _ = tokio::fs::remove_dir_all(&base).await;
}

#[tokio::test]
async fn dir_whitelist_rejects_escape() {
    let base = std::env::temp_dir().join("asmoday-dl-roots");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    );
    assert!(manager.resolve_dir(Some(base.to_str().unwrap())).is_ok());
    let outside = std::env::temp_dir().join("asmoday-dl-roots-outside");
    assert!(
        manager
            .resolve_dir(Some(outside.to_str().unwrap()))
            .is_err()
    );
    // 根目录下的 .. 逃逸：目录可能尚不存在，canonicalize 失败后曾退化为
    // 纯字符串前缀比较而放行。必须显式拒绝（Termux/全量审查 2026-11-20）。
    let escape = format!("{}/../asmoday-dl-roots-evil", base.display());
    assert!(
        manager.resolve_dir(Some(&escape)).is_err(),
        "dir with .. must be rejected even when the target does not exist"
    );
    // 未指定 → 默认根
    let resolved = manager.resolve_dir(None).unwrap();
    assert!(path_contains(&base, &resolved));
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 懒创建后目标子目录可能尚不存在：按最近已存在祖先解析后仍须落在根内；
/// 中间某级是指向根外的软链接时，即使叶子还不存在也必须拒绝。
#[tokio::test]
async fn resolve_dir_allows_missing_subdir_but_rejects_symlink_escape() {
    let tag = new_gid();
    let base = std::env::temp_dir().join(format!("asmoday-dl-lazy-{tag}"));
    std::fs::create_dir_all(&base).unwrap();
    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        1,
        true,
        None,
    );
    let missing = base.join("new");
    assert!(
        manager.resolve_dir(Some(missing.to_str().unwrap())).is_ok(),
        "a not-yet-created subdirectory inside a root must resolve"
    );
    let up = missing.join("..");
    assert!(
        manager.resolve_dir(Some(up.to_str().unwrap())).is_err(),
        ".. must still be rejected"
    );
    #[cfg(unix)]
    {
        let outside = std::env::temp_dir().join(format!("asmoday-dl-lazy-out-{tag}"));
        std::fs::create_dir_all(&outside).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let escape = link.join("new");
        assert!(
            manager.resolve_dir(Some(escape.to_str().unwrap())).is_err(),
            "symlinked subdirectory escaping the root must be rejected"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// 「删除任务并连带删文件」只清白名单内的普通文件（v4.9.66）：
/// 目标文件 + `.aria2` 控制文件删掉；白名单外、目录、软链接一律不碰。
#[tokio::test]
async fn delete_output_files_stays_inside_roots() {
    let tag = new_gid();
    let base = std::env::temp_dir().join(format!("asmoday-dl-purge-{tag}"));
    let outside = std::env::temp_dir().join(format!("asmoday-dl-purge-out-{tag}"));
    tokio::fs::create_dir_all(&base).await.unwrap();
    tokio::fs::create_dir_all(&outside).await.unwrap();

    let target = base.join("movie.mkv");
    let control = base.join("movie.mkv.aria2");
    let foreign = outside.join("keep.mkv");
    let folder = base.join("a-folder");
    tokio::fs::write(&target, b"data").await.unwrap();
    tokio::fs::write(&control, b"{}").await.unwrap();
    tokio::fs::write(&foreign, b"data").await.unwrap();
    tokio::fs::create_dir_all(&folder).await.unwrap();

    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret".into(),
        vec![test_root(&base)],
        2,
        1,
        true,
        None,
    );
    let (deleted, failed) = manager
        .delete_output_files(&[
            target.clone(),
            control.clone(),
            foreign.clone(),
            folder.clone(),
        ])
        .await;

    assert_eq!(deleted, 2, "目标文件与控制文件应该被删掉");
    assert!(!target.exists());
    assert!(!control.exists());
    assert!(foreign.exists(), "白名单外的文件绝不能删");
    assert!(folder.exists(), "目录绝不能删");
    assert_eq!(failed.len(), 1, "白名单外的文件要报给前端");

    #[cfg(unix)]
    {
        let link = base.join("link.mkv");
        tokio::fs::symlink(&foreign, &link).await.unwrap();
        let (deleted, _) = manager
            .delete_output_files(std::slice::from_ref(&link))
            .await;
        assert_eq!(deleted, 0, "软链接不跟随、不删除");
        assert!(foreign.exists());
        let _ = tokio::fs::remove_file(&link).await;
    }

    let _ = tokio::fs::remove_dir_all(&base).await;
    let _ = tokio::fs::remove_dir_all(&outside).await;
}

/// 子路径规范化：只接受挂载点内的相对路径（v4.9.37）
#[test]
fn rel_rejects_absolute_and_parent() {
    assert_eq!(normalize_rel("").unwrap(), "");
    assert_eq!(normalize_rel(" /media//movies/ ").unwrap(), "media/movies");
    assert_eq!(normalize_rel(r"media\movies").unwrap(), "media/movies");
    assert_eq!(normalize_rel(".").unwrap(), "");
    assert!(normalize_rel("../escape").is_err());
    assert!(normalize_rel("a/../../b").is_err());
    assert!(normalize_rel("C:/Windows").is_err());
    assert!(normalize_rel("//server/share").is_err());
    assert!(normalize_rel("~/home").is_err());
}

fn test_mount(
    id: &str,
    name: &str,
    display: &str,
    root: Option<&str>,
    readonly: bool,
) -> crate::core::path_guard::MountEntry {
    crate::core::path_guard::MountEntry {
        info: crate::core::path_guard::MountPoint {
            id: id.into(),
            name: name.into(),
            path: display.into(),
            readonly,
            implicit: false,
            online: root.is_some(),
            follow_symlinks: true,
        },
        root: root.map(PathBuf::from),
    }
}

/// 只读 / 未知 / 越界条目丢弃并给出原因；掉线条目保留但标 offline
#[test]
fn resolve_roots_filters_readonly_and_unknown() {
    let set = crate::core::path_guard::MountSet {
        mounts: vec![
            test_mount("m0", "Movies", "/srv/movies", Some("/srv/movies"), false),
            test_mount("m1", "Backup", "/mnt/backup", Some("/mnt/backup"), true),
            test_mount("m2", "Offline", "/mnt/offline", None, false),
        ],
        implicit: false,
    };
    let specs = vec![
        RootSpec {
            mount_id: "m0".into(),
            rel: "downloads".into(),
        },
        RootSpec {
            mount_id: "m1".into(),
            rel: String::new(),
        },
        RootSpec {
            mount_id: "m9".into(),
            rel: String::new(),
        },
        RootSpec {
            mount_id: "m2".into(),
            rel: "dl".into(),
        },
        RootSpec {
            mount_id: "m0".into(),
            rel: "../etc".into(),
        },
    ];
    let (roots, warnings) = resolve_roots(&set, &specs);
    assert_eq!(roots.len(), 2, "{warnings:?}");
    assert!(roots[0].path.ends_with("downloads"));
    assert!(roots[0].online);
    assert_eq!(roots[0].label(), "Movies / downloads");
    assert_eq!(roots[1].label(), "Offline / dl");
    assert!(!roots[1].online);
    // 只读、未知、越界各一条
    assert_eq!(warnings.len(), 3, "{warnings:?}");
}

/// 默认保存根优先程序目录：二进制落在在线可写挂载点内时取
/// `<程序目录>/downloads`，即使它不是列表里的第一个挂载点。
#[test]
fn default_root_prefers_program_dir_when_in_writable_mount() {
    let exe_dir = std::fs::canonicalize(crate::core::config::runtime_dir()).unwrap();
    let parent = exe_dir.parent().expect("exe dir has parent");
    let exe_name = exe_dir
        .file_name()
        .expect("exe dir has file name")
        .to_string_lossy()
        .into_owned();
    let parent_text = parent.to_string_lossy().into_owned();
    let set = crate::core::path_guard::MountSet {
        mounts: vec![
            test_mount("m0", "Data", "/srv/data", Some("/srv/data"), false),
            test_mount(
                "m1",
                "Program",
                &crate::core::fs::normalize_display(parent),
                Some(parent_text.as_str()),
                false,
            ),
        ],
        implicit: false,
    };
    let spec = default_root_spec(&set).expect("default root");
    assert_eq!(spec.mount_id, "m1");
    assert_eq!(spec.rel, format!("{exe_name}/downloads"));
}

/// 程序目录本身就是挂载点根（无配置时的隐式挂载点）时，直接取根下的
/// `downloads`，不能拼出 `/downloads`。
#[test]
fn default_root_uses_downloads_when_program_dir_is_mount_root() {
    let exe_dir = std::fs::canonicalize(crate::core::config::runtime_dir()).unwrap();
    let exe_text = exe_dir.to_string_lossy().into_owned();
    let mount = test_mount(
        "m0",
        "Program Directory",
        &crate::core::fs::normalize_display(&exe_dir),
        Some(exe_text.as_str()),
        false,
    );
    let set = crate::core::path_guard::MountSet {
        mounts: vec![mount],
        implicit: true,
    };
    let spec = default_root_spec(&set).expect("default root");
    assert_eq!(spec.mount_id, "m0");
    assert_eq!(spec.rel, "downloads");
}

/// 程序目录不在任何在线可写挂载点内时回退到第一个在线可写挂载点。
#[test]
fn default_root_falls_back_outside_mounts() {
    let set = crate::core::path_guard::MountSet {
        mounts: vec![
            test_mount("m0", "Readonly", "/srv/ro", Some("/srv/ro"), true),
            test_mount("m1", "Data", "/srv/data", Some("/srv/data"), false),
        ],
        implicit: false,
    };
    let spec = default_root_spec(&set).expect("default root");
    assert_eq!(spec.mount_id, "m1");
    assert_eq!(spec.rel, "downloads");
}

/// 程序目录落在只读挂载点里时同样回退，不能默认可写目录。
#[test]
fn default_root_skips_readonly_program_mount() {
    let exe_dir = std::fs::canonicalize(crate::core::config::runtime_dir()).unwrap();
    let parent = exe_dir.parent().expect("exe dir has parent");
    let parent_text = parent.to_string_lossy().into_owned();
    let set = crate::core::path_guard::MountSet {
        mounts: vec![
            test_mount(
                "m0",
                "Program",
                &crate::core::fs::normalize_display(parent),
                Some(parent_text.as_str()),
                true,
            ),
            test_mount("m1", "Data", "/srv/data", Some("/srv/data"), false),
        ],
        implicit: false,
    };
    let spec = default_root_spec(&set).expect("default root");
    assert_eq!(spec.mount_id, "m1");
    assert_eq!(spec.rel, "downloads");
}

/// 保存目录改完立即生效：旧根立刻不再放行，新根立刻可用（无需重启）
#[tokio::test]
async fn replacing_roots_takes_effect_immediately() {
    let first = std::env::temp_dir().join("asmoday-dl-roots-first");
    let second = std::env::temp_dir().join("asmoday-dl-roots-second");
    tokio::fs::create_dir_all(&first).await.unwrap();
    tokio::fs::create_dir_all(&second).await.unwrap();
    let manager = DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&first)],
        4,
        2,
        true,
        None,
    );
    assert!(manager.resolve_dir(Some(second.to_str().unwrap())).is_err());
    manager.replace_roots(vec![test_root(&second)]);
    assert!(manager.resolve_dir(Some(second.to_str().unwrap())).is_ok());
    assert!(manager.resolve_dir(Some(first.to_str().unwrap())).is_err());
    let _ = tokio::fs::remove_dir_all(&first).await;
    let _ = tokio::fs::remove_dir_all(&second).await;
}

#[test]
fn torrent_uri_detection() {
    assert!(is_torrent_uri("magnet:?xt=urn:btih:abc"));
    assert!(is_torrent_uri("cab507494d02ebb1178b38f2e9d7be299c86b862"));
    assert!(!is_torrent_uri("http://example.com/a.torrent"));
    assert!(!is_torrent_uri("cab507494d02ebb1178b38f2e9d7be299c86b86")); // 39 位
    assert!(!is_torrent_uri("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
}

#[tokio::test]
async fn magnet_rejected_when_bt_disabled() {
    let base = std::env::temp_dir().join("asmoday-dl-bt-off");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    let err = manager
        .add_uri(
            vec!["magnet:?xt=urn:btih:cab507494d02ebb1178b38f2e9d7be299c86b862".into()],
            UriOptions::default(),
        )
        .await
        .unwrap_err();
    // 能力关闭时是「明确的拒绝」，而不是默默创建一个永远 waiting 的任务
    assert!(err.message.contains("bittorrent"));
    let _ = tokio::fs::remove_dir_all(&base).await;
}

// -- Aria2 Explorer 兼容（v4.9.52）-------------------------------------

#[test]
fn header_option_accepts_array_and_newline_string() {
    // Aria2 Explorer 发数组（`["Cookie: ...", "User-Agent: ..."]`）
    let array = serde_json::json!(["Cookie: sid=abc; theme=dark", "User-Agent: Chrome/140"]);
    let parsed = parse_header_option(&array).unwrap();
    assert_eq!(
        parsed[0],
        ("Cookie".to_string(), "sid=abc; theme=dark".to_string())
    );
    assert_eq!(parsed[1].0, "User-Agent");

    // AriaNg 设置里那格是换行分隔的单串，同一份解析
    let text = serde_json::json!("Referer: https://a.example/p\nX-Token: a:b:c\n\nbogus");
    let parsed = parse_header_option(&text).unwrap();
    assert_eq!(parsed.len(), 2);
    // 值里的冒号必须保留（token 常见 `a:b:c`）
    assert_eq!(parsed[1], ("X-Token".to_string(), "a:b:c".to_string()));

    // 键不存在 -> None（changeOption 靠这个区分「不动」与「清空」）
    assert!(parse_header_option(&serde_json::Value::Null).is_none());
    assert_eq!(
        parse_header_option(&serde_json::json!([])).unwrap().len(),
        0
    );
}

#[test]
fn task_headers_drop_bad_names_and_let_header_win() {
    let headers = vec![
        ("Cookie".to_string(), "sid=abc".to_string()),
        ("Bad Name".to_string(), "x".to_string()),
        ("User-Agent".to_string(), "Mozilla/5.0".to_string()),
    ];
    let map = task_header_map(
        Some("aria2/1.37.0"),
        Some("https://ref.example/p"),
        &headers,
    );
    assert_eq!(map.get("cookie").unwrap(), "sid=abc");
    assert_eq!(map.get("referer").unwrap(), "https://ref.example/p");
    // 显式 header 覆盖 user-agent 选项（aria2 同口径）
    assert_eq!(map.get("user-agent").unwrap(), "Mozilla/5.0");
    // 非法名字整条丢掉，且不能 panic（否则任务协程会静默消失）
    assert!(map.get("bad name").is_none());
    assert_eq!(map.len(), 3);
}

#[tokio::test]
async fn change_option_roundtrips_header_and_referer() {
    let base = std::env::temp_dir().join("asmoday-dl-changeoption");
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::new(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec!["http://127.0.0.1:9/nothing.bin".into()],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    manager
        .change_option(
            &gid,
            &serde_json::json!({
                "referer": "https://site.example/page",
                "header": ["Cookie: sid=abc"],
            }),
        )
        .await
        .unwrap();
    let options = manager.option_of(&gid).await.unwrap();
    assert_eq!(options["referer"], "https://site.example/page");
    assert_eq!(options["header"], serde_json::json!(["Cookie: sid=abc"]));

    // 空数组 = 清空（aria2 语义），别把「清空」实现成「不动」
    manager
        .change_option(&gid, &serde_json::json!({ "header": [] }))
        .await
        .unwrap();
    let options = manager.option_of(&gid).await.unwrap();
    assert!(options.get("header").is_none());
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 极简 HTTP 桩：只解析请求行 + 头，把响应字节写回去。端口由内核分配。
fn spawn_stub(
    handler: impl Fn(&str, &str, &std::collections::HashMap<String, String>) -> Vec<u8>
    + Send
    + Sync
    + 'static,
) -> u16 {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::Arc as StdArc;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handler = StdArc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let handler = handler.clone();
            std::thread::spawn(move || {
                let Ok(clone) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(clone);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    return;
                }
                let mut headers = std::collections::HashMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                    }
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let _ = stream.write_all(&handler(&method, &path, &headers));
                let _ = stream.flush();
            });
        }
    });
    port
}

/// 浏览器插件那条链路的重头戏，一次覆盖四件事：
/// 1. HEAD 被 405 拒 → 退回 `GET + Range: bytes=0-0` 探测；
/// 2. 跨端口 302（= 跨源）→ 每一跳都重带 `Cookie` / `Referer`（reqwest 自动跟随会丢）；
/// 3. `referer` 选项与 `header` 数组真的到达服务端；
/// 4. 分段 Range 请求同样带头。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_headers_survive_head_405_and_cross_host_redirect() {
    const BODY: &[u8] = b"asmoday-";
    let content = spawn_stub(|method, _path, headers| {
        let authorized = headers.get("referer").map(String::as_str)
            == Some("https://site.example/page")
            && headers.get("cookie").map(String::as_str) == Some("sid=abc; theme=dark");
        if !authorized {
            return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        }
        // 防盗链站点的典型表现：HEAD 直接 405
        if method == "HEAD" {
            return b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec();
        }
        let (start, end) = match headers.get("range") {
            Some(raw) => {
                let spec = raw.trim_start_matches("bytes=");
                let (a, b) = spec.split_once('-').unwrap();
                let start: usize = a.parse().unwrap();
                let end: usize = b.parse().unwrap_or(BODY.len() - 1);
                (start.min(BODY.len()), end.min(BODY.len() - 1))
            }
            None => (0, BODY.len() - 1),
        };
        let slice = &BODY[start..=end];
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            BODY.len(),
            slice.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(slice);
        response
    });
    // 短链 / 图片站常见的形态：302 跳到另一个主机（这里用另一个端口模拟跨源）
    let jump = spawn_stub(move |_method, _path, _headers| {
        format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{content}/file.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
    });

    let base = std::env::temp_dir().join(format!(
        "asmoday-dl-explorer-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        1,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{jump}/download?id=7")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                referer: Some("https://site.example/page".into()),
                headers: vec![("Cookie".into(), "sid=abc; theme=dark".into())],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..100 {
        let entry = manager.option_of(&gid).await.unwrap();
        assert_eq!(entry["referer"], "https://site.example/page");
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            status = item["status"].as_str().unwrap_or_default().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "complete", "task did not finish: {status}");
    let written = tokio::fs::read(base.join("file.bin")).await.unwrap();
    assert_eq!(written, BODY);
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// WAF / 防盗链的另一种形态：HEAD 与**一切**带 Range 的请求都 403，
/// 只有普通 GET 放行 —— 原版 aria2 能下（它不探测、直接普通 GET）。
/// 三级退路的最后一级必须兜住：普通 GET 探测成功 → 强制单流，任务照常完成。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waf_rejecting_head_and_range_still_downloads_via_plain_get() {
    const BODY: &[u8] = b"waf-allow-plain-get-only";
    let content = spawn_stub(|method, _path, headers| {
        if method == "HEAD" || headers.contains_key("range") {
            return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"w1\"\r\nConnection: close\r\n\r\n",
            BODY.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(BODY);
        response
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-waf-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/file.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..100 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            status = item["status"].as_str().unwrap_or_default().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "complete", "task did not finish: {status}");
    let written = tokio::fs::read(base.join("file.bin")).await.unwrap();
    assert_eq!(written, BODY);
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 普通 GET 也被拒 = 真实拒绝（缺 Cookie / Referer 或风控）：任务失败，
/// 且 errorMessage 给出可自救的排查方向，而不是一个让人对着猜的裸 403。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_403_reports_hint_in_error_message() {
    let content = spawn_stub(|_method, _path, _headers| {
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-hard403-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder().build().unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/file.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut entry = None;
    for _ in 0..200 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            entry = Some(item);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entry = entry.expect("task never reached a terminal state");
    assert_eq!(entry["status"], "error");
    assert_eq!(entry["errorCode"], 403);
    let message = entry["errorMessage"].as_str().unwrap_or_default();
    assert!(
        message.contains("403") && message.contains("Cookie"),
        "error message lacks diagnostic hint: {message}"
    );
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 一次性签名链接：只允许一次请求，第二次起一律 403。
/// 旧版「HEAD → GET+Range → GET 探测 → GET 下载」会把额度耗光，
/// 原版 aria2 只发一次所以能下 —— 这正是「连接测试成功、下载却 403」的真身。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_shot_link_is_fetched_with_exactly_one_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const BODY: &[u8] = b"one-shot-token-link";
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let content = spawn_stub(move |_method, _path, _headers| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n > 0 {
            return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            BODY.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(BODY);
        response
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-oneshot-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/file.bin?token=once")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..100 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            status = item["status"].as_str().unwrap_or_default().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "complete", "task did not finish: {status}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "a single download must not spend more than one HTTP request"
    );
    assert_eq!(tokio::fs::read(base.join("file.bin")).await.unwrap(), BODY);
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 短链在 302 上种 Cookie、CDN 那一跳才校验：原版 aria2 的 CookieStorage
/// 会带上，我们以前不会（reqwest 自动跟随只会删敏感头）。插件自带的
/// Cookie 与站点新种的必须同时存在，且不能互相覆盖。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirect_set_cookie_reaches_the_next_hop() {
    const BODY: &[u8] = b"cookie-from-redirect";
    let content = spawn_stub(|_method, _path, headers| {
        let cookie = headers.get("cookie").map(String::as_str).unwrap_or("");
        if !(cookie.contains("sid=abc") && cookie.contains("ticket=xyz")) {
            return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            BODY.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(BODY);
        response
    });
    let jump = spawn_stub(move |_method, _path, _headers| {
        format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{content}/file.bin\r\nSet-Cookie: ticket=xyz; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-cookie-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{jump}/download?id=7")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                headers: vec![("Cookie".into(), "sid=abc".into())],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..100 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            status = item["status"].as_str().unwrap_or_default().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "complete", "task did not finish: {status}");
    assert_eq!(tokio::fs::read(base.join("file.bin")).await.unwrap(), BODY);
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 403 页面上写着的真实原因要进 errorMessage；确定性拒绝也不许重试四次
/// （多打几次只会更招风控，还把一次性链接彻底耗死）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_403_forwards_server_reason_without_retrying() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let content = spawn_stub(move |_method, _path, _headers| {
        counter.fetch_add(1, Ordering::SeqCst);
        let body = b"login required: cookie missing";
        let head = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(body);
        response
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-reason-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/file.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("file.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut entry = None;
    for _ in 0..100 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            entry = Some(item);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entry = entry.expect("task never reached a terminal state");
    assert_eq!(entry["status"], "error");
    assert_eq!(entry["errorCode"], 403);
    let message = entry["errorMessage"].as_str().unwrap_or_default();
    assert!(
        message.contains("login required: cookie missing"),
        "server-side reason lost: {message}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "a deterministic 403 must fail fast instead of retrying"
    );
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 站点谎报 `Accept-Ranges: bytes`、却把所有带 Range 的请求都 403：
/// 分段方案必须能整体退回一个普通 GET 单流，而不是把任务判死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lying_accept_ranges_falls_back_to_single_stream() {
    let body = Arc::new(vec![b'z'; 1024 * 1024 + 7]);
    let expected_len = body.len();
    let shared = body.clone();
    let content = spawn_stub(move |_method, _path, headers| {
        if headers.contains_key("range") {
            return b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
            shared.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(&shared);
        response
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-lierange-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        4,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/big.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("big.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..150 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            status = item["status"].as_str().unwrap_or_default().to_string();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, "complete", "task did not finish: {status}");
    assert_eq!(
        tokio::fs::read(base.join("big.bin")).await.unwrap().len(),
        expected_len
    );
    let _ = tokio::fs::remove_dir_all(&base).await;
}

/// 反爬拒绝要分类：Cloudflare 质询页给可执行结论，防火墙硬判决别让人白补
/// Cookie，普通站点则保留剥掉标签后的原文。
#[test]
fn reject_details_classify_cloudflare_and_plain_text() {
    let cf = classify_reject(
        r#"<!DOCTYPE html><html lang="en-US"><head><title>Just a moment...</title>
<meta http-equiv="Content-Type" content="text/html; charset=UTF-8"></head>
<body><script src="/cdn-cgi/challenge-platform/h/b/scripts/jsd/main.js"></script></body></html>"#,
    );
    let reason = cf.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("Cloudflare browser challenge"), "{reason}");
    assert!(reason.contains("cf_clearance"), "{reason}");
    assert!(
        cf.excerpt.is_none(),
        "challenge HTML must not be dumped into errorMessage"
    );

    let block = classify_reject("<html><body>error code: 1010</body></html>");
    assert!(
        block.reason.as_deref().unwrap_or_default().contains("1010"),
        "{:?}",
        block.reason
    );
    assert!(block.excerpt.is_none());

    let plain = classify_reject("<html><body>login required: cookie missing</body></html>");
    assert!(plain.reason.is_none());
    assert_eq!(
        plain.excerpt.as_deref(),
        Some("login required: cookie missing")
    );
}

/// 端到端复刻用户实际收到的那张 Cloudflare 403 页：错误信息里不能再出现
/// `<!DOCTYPE html>` 这类 boilerplate，而要告诉人 cf_clearance / UA / IP 三件事。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloudflare_challenge_page_reports_actionable_hint() {
    let content = spawn_stub(|_method, _path, _headers| {
        let body = b"<!DOCTYPE html><html lang=\"en-US\"><head><title>Just a moment...</title><meta http-equiv=\"Content-Type\" content=\"text/html; charset=UTF-8\"></head><body><script src=\"/cdn-cgi/challenge-platform/h/b/scripts/jsd/main.js\"></script></body></html>";
        let head = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(body);
        response
    });

    let base = crate::core::test_scratch_dir().join(format!("dl-cf-{}", new_gid()));
    tokio::fs::create_dir_all(&base).await.unwrap();
    let manager = Arc::new(DownloadManager::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        "secret1".into(),
        vec![test_root(&base)],
        2,
        2,
        true,
        None,
    ));
    let gid = manager
        .add_uri(
            vec![format!("http://127.0.0.1:{content}/protected.bin")],
            UriOptions {
                dir: Some(base.to_str().unwrap().into()),
                out: Some("protected.bin".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut entry = None;
    for _ in 0..100 {
        let found = manager
            .tell_stopped()
            .await
            .into_iter()
            .find(|item| item["gid"] == gid.as_str());
        if let Some(item) = found {
            entry = Some(item);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entry = entry.expect("task never reached a terminal state");
    assert_eq!(entry["status"], "error");
    assert_eq!(entry["errorCode"], 403);
    let message = entry["errorMessage"].as_str().unwrap_or_default();
    assert!(
        message.contains("Cloudflare browser challenge"),
        "{message}"
    );
    assert!(message.contains("cf_clearance"), "{message}");
    assert!(message.contains("User-Agent"), "{message}");
    assert!(!message.contains("<!DOCTYPE"), "{message}");
    assert!(!message.contains("<html"), "{message}");
    let _ = tokio::fs::remove_dir_all(&base).await;
}
