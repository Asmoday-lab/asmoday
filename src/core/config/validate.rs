//! 配置结构与安全自检（设计文档 3.5 / 3.9 / 4.2）。

use super::*;

impl Config {
    /// 结构与安全校验。任何一条不满足都拒绝落盘。
    pub fn validate(&self) -> Result<(), String> {
        if self.server.port == 0 {
            return Err("server.port 必须在 1-65535 之间".to_string());
        }
        // HTTP listener 先于 BT 会话绑定，两者端口重叠已不再导致自伤型启动失败；
        // 重叠只在 safety_issues 里给 WARN（BT 会自动顺延到范围内下一个空闲端口）。
        let host = self.server.host.trim();
        if !host.eq_ignore_ascii_case("auto") && host.parse::<std::net::IpAddr>().is_err() {
            return Err(format!(
                "server.host 必须是合法 IP 地址（如 127.0.0.1 / 0.0.0.0 / ::）或 auto，当前为 {:?}",
                self.server.host
            ));
        }
        // 内置 HTTPS：开了开关就必须给证书和私钥路径；文件是否存在、能否解析在启动
        // （以及 --check-config）时由 core::tls::acceptor 检查并给出带路径的错误。
        // 反代终结 HTTPS 的部署不需要打开 ssl.enabled（Cookie Secure 判定看
        // trust_proxy_headers + X-Forwarded-Proto）。
        if self.server.ssl.enabled {
            if self.server.ssl.cert_path.trim().is_empty() {
                return Err(
                    "server.ssl.enabled=true 时必须配置 server.ssl.cert_path（PEM 证书链）；\
                     HTTPS 由反向代理终结时请关闭 ssl.enabled 并开启 server.proxy.trust_proxy_headers"
                        .to_string(),
                );
            }
            if self.server.ssl.key_path.trim().is_empty() {
                return Err(
                    "server.ssl.enabled=true 时必须配置 server.ssl.key_path（PEM 私钥）；\
                     HTTPS 由反向代理终结时请关闭 ssl.enabled 并开启 server.proxy.trust_proxy_headers"
                        .to_string(),
                );
            }
        }

        // 红线：不允许把认证整体关掉（配置里没有免密开关，这里再兜一层）
        if !self.auth.local_enabled && !self.auth.proxy_trust.enabled {
            return Err(
                "禁止关闭全部认证：auth.local_enabled 与 auth.proxy_trust.enabled 不能同时为 false"
                    .to_string(),
            );
        }

        if self.auth.proxy_trust.enabled && self.auth.proxy_trust.user_header.trim().is_empty() {
            return Err("auth.proxy_trust.user_header 不能为空".to_string());
        }

        let base_url = self.server.proxy.base_url.trim();
        if !base_url.is_empty() && (!base_url.starts_with('/') || base_url.ends_with('/')) {
            return Err(
                "server.proxy.base_url 必须以 / 开头且不以 / 结尾，例如 \"/asmoday\"".to_string(),
            );
        }
        if !base_url
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'))
        {
            return Err(
                "server.proxy.base_url 只能包含字母、数字、- 和 _（避免注入到 HTML 时出错）"
                    .to_string(),
            );
        }

        // 媒体缓存：0 会让淘汰逻辑「永远删到空」或「缓存永不过期」，都不合理
        if self.media.thumb_cache_max_size_mb < 16 {
            return Err("media.thumb_cache_max_size_mb 不能小于 16（MiB）".to_string());
        }
        if self.media.thumb_cache_max_age_days == 0 {
            return Err("media.thumb_cache_max_age_days 必须大于 0".to_string());
        }
        if self.media.upload_retry_count > MAX_UPLOAD_RETRY_COUNT {
            return Err(format!(
                "media.upload_retry_count 不能大于 {MAX_UPLOAD_RETRY_COUNT}（当前 {}）",
                self.media.upload_retry_count
            ));
        }
        // 这个旋钮最容易被填成「1 秒」：每次都整树 stat，NAS 上等于常驻满载
        if self.media.index_scan_interval_secs != 0 && self.media.index_scan_interval_secs < 30 {
            return Err("media.index_scan_interval_secs 必须为 0 或不小于 30（秒）".to_string());
        }

        // 日志：级别与格式必须是可识别的枚举值（设计文档 3.7）
        for (field, raw) in [
            ("log.console_level", &self.log.console_level),
            ("log.file_level", &self.log.file_level),
            ("log.api_level", &self.log.api_level),
        ] {
            if crate::core::logging::Level::parse(raw).is_none() {
                return Err(format!(
                    "{field} 只能是 debug / info / warn / error / off，当前为 {raw:?}"
                ));
            }
        }
        if !matches!(self.log.format.as_str(), "text" | "json") {
            return Err(format!(
                "log.format 只能是 text 或 json，当前为 {:?}",
                self.log.format
            ));
        }

        // FFmpeg 路径允许留空（走环境变量 / PATH）；填目录也可以——
        // 解压版安装包给出的就是 `...\ffmpeg\bin`，运行时会自动补上可执行文件名。
        // 这里只做「不是空串」之外的宽松校验，真正的可用性由探测接口判断。

        // 挂载点的身份是 path，不是 name：name 可省略（由路径末段派生），
        // 但同一个目录绝不能配两次 —— 否则卡片重复、只读判定取「最后的那个」。
        let mut names = HashSet::new();
        let mut paths = HashSet::new();
        for mount in &self.system.mounts {
            let path = mount.path.trim();
            if path.is_empty() {
                return Err("system.mounts[].path 不能为空".to_string());
            }
            // 显式填了名字才要求唯一；派生名冲突由 load() 自动加后缀区分
            if let Some(name) = mount
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !names.insert(name.to_lowercase())
            {
                return Err(format!("system.mounts[].name 重复: {name}"));
            }
            if !paths.insert(normalize_mount_path(path)) {
                return Err(format!("system.mounts[].path 重复: {path}"));
            }
        }

        let mut ids = HashSet::new();
        for service in &self.services {
            let id = service.id.trim();
            if id.is_empty() {
                return Err("services[].id 不能为空".to_string());
            }
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!("services[{id}].id 只能包含字母、数字、- 和 _"));
            }
            if !ids.insert(id.to_string()) {
                return Err(format!("services[].id 重复: {id}"));
            }
            if service.name.trim().is_empty() {
                return Err(format!("services[{id}].name 不能为空"));
            }
            let target = service.target_url.trim();
            if !(target.starts_with("http://") || target.starts_with("https://")) {
                return Err(format!(
                    "services[{id}].target_url 必须以 http:// 或 https:// 开头"
                ));
            }
            if service.kind != "external" {
                return Err(format!("services[{id}].type 目前仅支持 \"external\""));
            }
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // 危险配置自检（设计文档 3.5 / 3.9 / 4.2）
    //
    // 只打日志 + 在设置页展示警告条，**不阻止启动**；唯一例外是
    // `proxy_trust.enabled=true` 但白名单为空 —— 那等于任何人都能伪造 Header
    // 冒充管理员，必须强制关掉（见 `apply_safety`）。
    // -----------------------------------------------------------------------

    /// 自检结果（`code` 供前端 i18n 翻译，`level` 决定颜色）
    pub fn safety_issues(&self) -> Vec<SafetyIssue> {
        let mut issues = Vec::new();
        let proxy = &self.server.proxy;
        let trust = &self.auth.proxy_trust;

        if trust.enabled && trust.trusted_ips.iter().all(|ip| ip.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "error",
                code: "PROXY_TRUST_NO_TRUSTED_IPS",
            });
        }
        if proxy.trust_proxy_headers && proxy.trusted_ips.iter().all(|ip| ip.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "warn",
                code: "PROXY_HEADERS_NO_TRUSTED_IPS",
            });
        }
        if trust.skip_2fa {
            issues.push(SafetyIssue {
                level: "warn",
                code: "PROXY_TRUST_SKIP_2FA",
            });
        }
        // 全接口监听（0.0.0.0 / :: / auto 三者同义，解析失败已被上面的 validate 拦截）。
        // 不能只 parse IP：`auto` 不是 IP，但运行时与通配地址走同一条绑定路径，
        // 漏判会让设置页 / --check-config 看不到这条 WARN。
        let host = self.server.host.trim();
        let host_unspecified = host.eq_ignore_ascii_case("auto")
            || host
                .parse::<std::net::IpAddr>()
                .map(|ip| ip.is_unspecified())
                .unwrap_or(false);
        if host_unspecified && !self.server.ssl.enabled {
            issues.push(SafetyIssue {
                level: "warn",
                code: "HOST_ALL_INTERFACES_NO_SSL",
            });
        }
        let base = proxy.base_url.trim();
        if !self.server.ssl.enabled && base.starts_with("https://") {
            issues.push(SafetyIssue {
                level: "warn",
                code: "SSL_DISABLED_WITH_HTTPS_BASE",
            });
        }
        if std::env::var("ASMODAY_RESET_PASSWORD").is_ok_and(|value| !value.trim().is_empty()) {
            issues.push(SafetyIssue {
                level: "warn",
                code: "RESET_PASSWORD_ENV_PRESENT",
            });
        }
        if self.download.enable
            && self.download.enable_bt
            && let Some(range) = self.download.bt_port_range()
            && range.contains(&self.server.port)
        {
            issues.push(SafetyIssue {
                level: "warn",
                code: "BT_PORT_OVERLAPS_SERVER",
            });
        }
        issues
    }

    /// 把自检里「必须强制修正」的项落到配置上，并逐条打日志。
    ///
    /// 返回自检结果，供设置页展示。
    pub fn apply_safety(&mut self) -> Vec<SafetyIssue> {
        let issues = self.safety_issues();

        if self.auth.proxy_trust.enabled
            && self
                .auth
                .proxy_trust
                .trusted_ips
                .iter()
                .all(|ip| ip.trim().is_empty())
        {
            self.auth.proxy_trust.enabled = false;
        }

        for issue in &issues {
            let message = match issue.code {
                "PROXY_TRUST_NO_TRUSTED_IPS" => {
                    "auth.proxy_trust.enabled ignored: trusted_ips is empty (config refused)"
                }
                "PROXY_HEADERS_NO_TRUSTED_IPS" => {
                    "server.proxy.trust_proxy_headers is on but trusted_ips is empty: all clients share the proxy IP"
                }
                "PROXY_TRUST_SKIP_2FA" => {
                    "auth.proxy_trust.skip_2fa is enabled: 2FA is bypassed for SSO logins"
                }
                "SSL_DISABLED_WITH_HTTPS_BASE" => {
                    "server.ssl.enabled=false but base_url looks like an https URL"
                }
                "HOST_ALL_INTERFACES_NO_SSL" => {
                    "listening on all interfaces (0.0.0.0/::/auto) without SSL. If you plan to expose this to the internet, please use a reverse proxy like Caddy/Nginx with HTTPS."
                }
                "RESET_PASSWORD_ENV_PRESENT" => {
                    "ASMODAY_RESET_PASSWORD is set: it takes effect on every start, remove it after resetting"
                }
                "BT_PORT_OVERLAPS_SERVER" => {
                    "server.port falls inside [download] bt_listen_port_min/max; BT will skip that port"
                }
                other => other,
            };
            if issue.level == "error" {
                crate::log_error!("config safety check: {message}");
            } else {
                crate::log_warn!("config safety check: {message}");
            }
        }
        issues
    }
}
