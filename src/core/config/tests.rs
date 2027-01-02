#[cfg(test)]
mod tests {
    use super::preserve::*;
    use super::*;

    fn comment_lines(text: &str) -> usize {
        text.lines()
            .filter(|line| line.trim_start().starts_with('#'))
            .count()
    }

    /// 文档里是否真有这一行表头（注释掉的示例不算）
    fn has_headers(text: &str, header: &str) -> bool {
        text.lines().any(|line| line.trim() == header)
    }

    fn parsed(text: &str) -> Config {
        toml::from_str(text).expect("渲染结果必须能被自己解析")
    }

    fn rendered(cfg: &Config) -> String {
        render_preserving_comments(Some(DEFAULT_CONFIG_TOML), cfg).unwrap()
    }

    #[test]
    fn rendering_keeps_every_template_comment() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.port = 5000;
        config.server.host = "127.0.0.1".to_string();

        let text = rendered(&config);
        assert!(
            comment_lines(&text) >= comment_lines(DEFAULT_CONFIG_TOML),
            "注释行数不能减少：{} < {}",
            comment_lines(&text),
            comment_lines(DEFAULT_CONFIG_TOML)
        );
        // 关键注释文案必须还在（不能是“只剩几个 #”）
        for needle in [
            "# Asmoday configuration",
            "# Listen address",
            "# Thumbnail cache ceiling",
            "# Mount points.",
            "# External services",
        ] {
            assert!(text.contains(needle), "注释丢失：{needle}\n---\n{text}");
        }
        assert!(text.contains("port = 5000"), "值没写进去：\n{text}");
        // 数组要摊成单行：序列化产物是多行格式，直接搬会把用户原有的一行撑开
        assert!(
            text.contains(r#"trusted_ips = ["127.0.0.1", "::1"]"#),
            "数组被拆成多行了：\n{text}"
        );
        assert_eq!(parsed(&text), config);
    }

    #[test]
    fn ssl_enabled_requires_cert_and_key_paths() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        assert!(config.validate().is_ok());
        config.server.ssl.enabled = true;
        assert!(config.validate().is_err());
        config.server.ssl.cert_path = "cert.pem".to_string();
        assert!(config.validate().is_err());
        config.server.ssl.key_path = "key.pem".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn user_added_comments_and_keys_survive() {
        let source = r#"# 我自己的备注：这台机器给客厅用
[server]
# 端口别用 4242，和 NAS 冲突
port = 4242

[media]
thumb_cache_max_size_mb = 512
"#;
        let mut config = parsed(source);
        config.server.port = 8080;
        config.media.thumb_cache_max_size_mb = 2048;

        let text = render_preserving_comments(Some(source), &config).unwrap();
        assert!(text.contains("# 我自己的备注：这台机器给客厅用"), "{text}");
        assert!(text.contains("# 端口别用 4242，和 NAS 冲突"), "{text}");
        assert!(text.contains("port = 8080"), "{text}");
        assert!(text.contains("thumb_cache_max_size_mb = 2048"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    /// 新插入的段必须紧跟在父段之后（v4.9.13）。
    ///
    /// 回归用例来自实测：一份手写的精简配置（缺 ssl / proxy / limits /
    /// proxy_trust 等段）保存一次后，`[server.proxy]` 跑到 `[auth]` 后面、
    /// `[auth.proxy_trust]` 跑到 `[terminal]` 后面 —— 根因是 clone 进来的新表
    /// 带着 **fresh 文档** 的 `doc_position`，和 existing 的编号混在一起排序。
    #[test]
    fn new_tables_land_next_to_their_parent() {
        let source = r#"[server]
host = "0.0.0.0"
port = 4242

[auth]
local_enabled = true

[[system.mounts]]
path = 'Z:\'
readonly = false

[shares]
referer_allowlist = []

[terminal]
shell = ""
args = []
idle_kill_seconds = 180
max_sessions = 10
"#;
        let config = parsed(source);
        let text = render_preserving_comments(Some(source), &config).unwrap();
        let pos = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("渲染结果里缺少 {needle}:\n{text}"))
        };

        // 同一父表的子段必须连续
        assert!(pos("[server]") < pos("[server.ssl]"), "{text}");
        assert!(pos("[server.ssl]") < pos("[server.proxy]"), "{text}");
        assert!(pos("[server.proxy]") < pos("[server.limits]"), "{text}");
        assert!(pos("[server.limits]") < pos("[auth]"), "{text}");
        assert!(pos("[auth]") < pos("[auth.proxy_trust]"), "{text}");
        // 原有段序保持：mounts 在 auth 之后、shares 之前
        assert!(
            pos("[auth.proxy_trust]") < pos("[[system.mounts]]"),
            "{text}"
        );
        assert!(pos("[[system.mounts]]") < pos("[shares]"), "{text}");
        assert!(pos("[shares]") < pos("[terminal]"), "{text}");
        assert!(pos("[terminal]") < pos("[media]"), "{text}");
        assert!(pos("[media]") < pos("[log]"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    /// 旧文件里悬在末尾的挂载点说明，保存时要搬回挂载点段之前（v4.9.13）。
    #[test]
    fn legacy_mount_notes_move_next_to_the_mounts() {
        let source = r#"[server]
host = "127.0.0.1"
port = 4242

[auth]
local_enabled = true

[[system.mounts]]
path = 'Z:\'
readonly = false

[shares]
referer_allowlist = []

[terminal]
shell = ""
args = []
idle_kill_seconds = 180
max_sessions = 10

# Mount points. `name` is optional: when omitted it is derived from the last
# path segment. Set it only when two mounts would otherwise look the same.
# Duplicate paths are rejected; nested mounts are allowed and warn on startup.
# [[system.mounts]]
# path = "D:/Media"
# readonly = false

# Follow symlinks that point outside a mount point. Traversal stays on the link
# path; writes never follow the final segment.
# [system]
# follow_symlinks = true

# Media library symlink policy: "off" ignores symlinks entirely; "local" follows
# only those whose target lives on a local filesystem, skipping rclone / NFS /
# SMB / sshfs mounts. Within one library a real file is indexed once: links
# pointing back into the library are skipped (the real location is scanned
# anyway); links to content outside the library are indexed at the link path.
# File manager browsing is unaffected and always follows `follow_symlinks` above.
# media_symlink_scope = "local"
"#;
        let config = parsed(source);
        let text = render_preserving_comments(Some(source), &config).unwrap();

        // 只留一份，且就在真段之前
        assert_eq!(text.matches("# Mount points.").count(), 1, "{text}");
        let notes = text.find("# Mount points.").unwrap();
        let section = text.find("[[system.mounts]]\npath").unwrap();
        assert!(notes < section, "{text}");
        let gap = &text[notes..section];
        assert!(
            gap.contains("# follow_symlinks = true"),
            "说明块要完整，不能只剩标题:\n{text}"
        );
        assert!(gap.ends_with("\n\n"), "说明与段之间要有空行:\n{text}");

        // 文件末尾不再挂着一份
        assert!(
            !text.trim_end().ends_with("# follow_symlinks = true"),
            "{text}"
        );
        // 幂等
        let again = render_preserving_comments(Some(&text), &config).unwrap();
        assert_eq!(again, text);
    }

    ///
    /// 判断依据是 `DocumentMut` 的 `doc_position` —— 它来自文本顺序。模板把
    /// `system` / `services` 放在文件末尾时，`[[system.mounts]]` 的说明块就和
    /// 实际段落隔着 media/log 好几段，用户看到的注释跟它描述的东西完全脱节。
    #[test]
    fn template_orders_sections_like_the_struct() {
        /// 按出现顺序收集表头（含注释掉的形式），重复的只留第一次
        fn headers(text: &str) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for line in text.lines() {
                let line = line.trim_start_matches('#').trim_start();
                let name = line
                    .strip_prefix("[[")
                    .and_then(|rest| rest.split("]]").next())
                    .or_else(|| {
                        line.strip_prefix('[')
                            .and_then(|rest| rest.split(']').next())
                    });
                if let Some(name) = name
                    && !name.is_empty()
                    && !out.iter().any(|seen| seen == name)
                {
                    out.push(name.to_string());
                }
            }
            out
        }

        let order = headers(DEFAULT_CONFIG_TOML);
        let first = |section: &str| {
            order
                .iter()
                .position(|name| name == section || name.starts_with(&format!("{section}.")))
                .unwrap_or_else(|| panic!("模板里找不到 [{section}]: {order:?}"))
        };

        // 与 `pub struct Config` 的字段顺序逐一对应
        let expected = [
            "server", "auth", "system", "services", "shares", "media", "download", "log",
            "terminal",
        ];
        let positions: Vec<usize> = expected.iter().map(|s| first(s)).collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "模板段序与结构体不一致：{order:?}"
        );
    }

    #[test]
    fn duplicate_mount_paths_are_rejected_but_names_are_optional() {
        let mount = |name: Option<&str>, path: &str| MountConfig {
            name: name.map(str::to_string),
            path: path.to_string(),
            readonly: false,
        };

        // 同一目录配两次（尾斜杠 / 分隔符差异）必须拒绝
        let mut config = Config::default();
        config.system.mounts.push(mount(None, "/mnt/nas"));
        config.system.mounts.push(mount(None, "/mnt/nas/"));
        let err = config.validate().unwrap_err();
        assert!(err.contains("path 重复"), "{err}");

        // 同名目录不同来源 → 允许，派生名在 load() 里补序号
        let mut ok = Config::default();
        ok.system.mounts.push(mount(None, "/mnt/a/电影"));
        ok.system.mounts.push(mount(None, "/mnt/b/电影"));
        assert!(ok.validate().is_ok());

        // 显式重名仍然报错：用户手填的名字重复，UI 无法区分
        let mut dup = Config::default();
        dup.system.mounts.push(mount(Some("电影"), "/mnt/a"));
        dup.system.mounts.push(mount(Some("电影"), "/mnt/b"));
        assert!(dup.validate().unwrap_err().contains("name 重复"));

        // 空白 name 视为未填
        let mut blank = Config::default();
        blank.system.mounts.push(mount(Some("   "), "/mnt/a"));
        assert!(blank.validate().is_ok());
    }

    #[test]
    fn server_port_overlapping_bt_range_is_warned_not_rejected() {
        // HTTP 先绑定，端口重叠不再拒绝启动，只出安全告警
        let mut overlap = Config::default();
        overlap.server.port = 6881;
        assert!(overlap.validate().is_ok());
        assert!(
            overlap
                .safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // 上边界同样包含在范围内
        let mut upper = Config::default();
        upper.server.port = 6999;
        assert!(
            upper
                .safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // 紧邻范围之外不放告警
        let mut ok = Config::default();
        ok.server.port = 7000;
        assert!(
            !ok.safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );

        // BT 入站关闭（0..0）不告警
        let mut off = Config::default();
        off.download.bt_listen_port_min = 0;
        off.download.bt_listen_port_max = 0;
        assert!(
            !off.safety_issues()
                .iter()
                .any(|issue| issue.code == "BT_PORT_OVERLAPS_SERVER")
        );
    }

    #[test]
    fn all_interfaces_without_ssl_is_warned_for_every_wildcard() {
        // 0.0.0.0 / :: / auto 运行时走同一条通配绑定路径，安全自检必须一致告警
        for host in ["0.0.0.0", "::", "auto", "AUTO"] {
            let mut config = Config::default();
            config.server.host = host.to_string();
            config.server.ssl.enabled = false;
            assert!(
                config
                    .safety_issues()
                    .iter()
                    .any(|issue| issue.code == "HOST_ALL_INTERFACES_NO_SSL"),
                "host={host:?} 应告警"
            );
        }
        // 只绑回环 / 具体网卡地址不告警
        for host in ["127.0.0.1", "::1", "192.168.1.20"] {
            let mut config = Config::default();
            config.server.host = host.to_string();
            config.server.ssl.enabled = false;
            assert!(
                !config
                    .safety_issues()
                    .iter()
                    .any(|issue| issue.code == "HOST_ALL_INTERFACES_NO_SSL"),
                "host={host:?} 不应告警"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn mount_paths_are_case_insensitive_on_windows() {
        let mut config = Config::default();
        config.system.mounts.push(MountConfig {
            name: None,
            path: "D:/Media".to_string(),
            readonly: false,
        });
        config.system.mounts.push(MountConfig {
            name: None,
            path: "d:/media".to_string(),
            readonly: false,
        });
        assert!(config.validate().unwrap_err().contains("path 重复"));
    }

    #[test]
    fn mounts_and_services_are_added_then_removed_cleanly() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.system.mounts.push(MountConfig {
            name: Some("Local Storage".to_string()),
            path: "/mnt/nas".to_string(),
            readonly: true,
        });
        config.services.push(ServiceConfig {
            id: "grafana".to_string(),
            name: "监控面板".to_string(),
            icon: Some("chart".to_string()),
            kind: "external".to_string(),
            target_url: "http://192.168.1.50:3000".to_string(),
            strip_prefix: true,
            rewrite_html: false,
            insecure_skip_verify: false,
            inject_headers: BTreeMap::from([("X-WEBAUTH-USER".to_string(), "admin".to_string())]),
        });

        let text = rendered(&config);
        // 只认真正的表头行：模板里的 `# [[system.mounts]]` 是注释示例，contains 会误判
        assert!(has_headers(&text, "[[system.mounts]]"), "{text}");
        assert!(has_headers(&text, "[[services]]"), "{text}");
        assert!(has_headers(&text, "[services.inject_headers]"), "{text}");
        assert!(text.contains("# Mount points."), "模板注释不能丢：\n{text}");
        assert_eq!(parsed(&text), config);

        // 删干净之后，文档里不该留下空段或空数组
        let mut emptied = config.clone();
        emptied.system.mounts.clear();
        emptied.services.clear();
        let text = render_preserving_comments(Some(&text), &emptied).unwrap();
        assert!(!has_headers(&text, "[[system.mounts]]"), "{text}");
        assert!(!has_headers(&text, "[[services]]"), "{text}");
        assert!(!has_headers(&text, "[services.inject_headers]"), "{text}");
        assert!(
            !has_headers(&text, "[system]"),
            "空的 [system] 段应当移除：\n{text}"
        );
        assert_eq!(parsed(&text), emptied);
    }

    #[test]
    fn empty_scalar_array_is_not_dropped() {
        // trust_proxy_headers 为 true 但白名单清空 = 所有人都被当成代理，
        // 这个「空」是用户的真实意图，绝不能因为“空就省略”而被默认值顶掉。
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.proxy.trusted_ips.clear();
        config.auth.proxy_trust.trusted_ips.clear();

        let text = rendered(&config);
        assert!(text.contains("trusted_ips = []"), "{text}");
        assert_eq!(parsed(&text), config);
    }

    #[test]
    fn follow_symlinks_only_written_when_not_default() {
        // 只看「真正的键行」，不能拿 contains 判：模板里本来就有示例注释
        fn key_lines(text: &str) -> Vec<&str> {
            text.lines()
                .map(str::trim)
                .filter(|line| line.starts_with("follow_symlinks"))
                .collect()
        }

        // 默认 true：不该在文档里留噪（否则每次保存都凭空多一行）
        let config = parsed(DEFAULT_CONFIG_TOML);
        assert!(config.system.follow_symlinks, "默认必须是 true");
        let text = rendered(&config);
        assert!(key_lines(&text).is_empty(), "{text}");

        // 改成 false 必须落到文件里，且能读回来
        let mut strict = parsed(DEFAULT_CONFIG_TOML);
        strict.system.follow_symlinks = false;
        let text = rendered(&strict);
        assert_eq!(key_lines(&text), vec!["follow_symlinks = false"]);
        assert_eq!(parsed(&text), strict);

        // 再改回 true：这一行应当消失，且两次渲染逐字一致
        strict.system.follow_symlinks = true;
        let back = render_preserving_comments(Some(&text), &strict).unwrap();
        assert!(key_lines(&back).is_empty(), "{back}");
        let again = render_preserving_comments(Some(&back), &strict).unwrap();
        assert_eq!(back, again, "保存必须幂等");
    }

    #[test]
    fn rendering_is_idempotent() {
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.log.format = "json".to_string();
        config.shares.referer_allowlist = vec!["example.com".to_string()];

        let first = rendered(&config);
        let second = render_preserving_comments(Some(&first), &config).unwrap();
        assert_eq!(first, second, "同样的配置渲染两次必须一字不差");
    }

    #[test]
    fn broken_template_falls_back_to_plain_serialization() {
        // 现有文件被手改坏了（例如少个方括号）：保存动作本身不能失败
        let mut config = parsed(DEFAULT_CONFIG_TOML);
        config.server.port = 9000;
        let text = render_preserving_comments(Some("[server\nport = 1"), &config).unwrap();
        assert_eq!(parsed(&text), config);
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asmoday-config-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn save_to_keeps_comments_on_disk() {
        let dir = scratch("comments");
        let path = dir.join(CONFIG_FILENAME);
        std::fs::write(
            &path,
            "# 主机上的手写备注：别删这一行\n[server]\n# 端口备注\nport = 4242\n",
        )
        .unwrap();

        let (mut config, created) = load_or_create(&path).await.unwrap();
        assert!(!created);
        config.server.port = 4321;
        config.media.thumb_cache_max_size_mb = 256;
        config.save_to(&path).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# 主机上的手写备注：别删这一行"), "{text}");
        assert!(text.contains("# 端口备注"), "{text}");
        assert!(text.contains("port = 4321"), "{text}");
        assert_eq!(parsed(&text), config);

        // 内容没变就不写盘（避免自触发一次热重载）
        let stable = std::fs::read_to_string(&path).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        config.save_to(&path).await.unwrap();
        let again = std::fs::read_to_string(&path).unwrap();
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(stable, again, "第二次保存不应该改变内容");
        assert_eq!(before, after, "内容未变化的保存不应落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_to_creates_annotated_config_from_scratch() {
        let dir = scratch("fresh");
        let path = dir.join("nested").join(CONFIG_FILENAME);
        let mut config = Config::default();
        config.server.port = 4243;
        config.save_to(&path).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Asmoday configuration (TOML)"), "{text}");
        assert!(text.contains("port = 4243"), "{text}");
        assert_eq!(parsed(&text), config);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dangerous_proxy_defaults_are_off() {
        // 默认不信任转发头：信任的代价是同网段任意主机可伪造来源 IP，
        // 绕过按 IP 的防爆破与访问日志（设计文档 3.1.5 / 5）。
        let config = Config::default();
        assert!(!config.server.proxy.trust_proxy_headers);
        assert_eq!(
            config.server.proxy.trusted_ips,
            vec!["127.0.0.1".to_string(), "::1".to_string()]
        );
    }

    #[test]
    fn limits_accept_zero_and_round_trip() {
        let text = r#"
[server]
port = 4242

[server.limits]
batch_max_items = 0
batch_max_bytes_mb = 0
"#;
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.server.limits.batch_max_items, 0);
        assert_eq!(config.server.limits.batch_max_bytes_mb, 0);

        let rendered = parsed(&rendered(&config));
        assert_eq!(rendered.server.limits, config.server.limits);
    }

    #[test]
    fn limits_have_conservative_defaults() {
        let limits = LimitsConfig::default();
        assert_eq!(limits.batch_max_items, 100);
        assert_eq!(limits.batch_max_bytes_mb, 2048);
    }
}
