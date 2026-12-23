//! BT Tracker 订阅源：内置公开列表源 + 单个自定义 URL、手动/订阅合并与安全抓取。
//!
//! 为什么不交给前端拉：页面受 CORS 限制，自部署环境也可能连不上 GitHub；
//! 内置源是固定白名单（主地址 + 备用镜像），另允许用户填一个自定义 https
//! 公网地址（仿 BitComet 单 URL），所有请求都逐跳校验并限制响应大小。
//!
//! 语义：数据库 `download_trackers` 是**手动列表**，`download_tracker_sync`
//! 存订阅开关与各源缓存；两者合并（手动在前、订阅在后、去重）得到生效列表
//! 交给 `DownloadManager`。只对新任务生效，与 aria2 的 `bt-tracker` 一致。

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::download::normalize_trackers;

/// 订阅配置与缓存的设置键（JSON，见 [`TrackerSubscriptions`]）。
pub const SYNC_SETTING: &str = "download_tracker_sync";

/// 自动更新默认间隔（小时）：公开列表一天一变就够，不必频繁打第三方。
pub const DEFAULT_INTERVAL_HOURS: u32 = 24;
/// 自动更新间隔允许范围（小时）：页面只给 6/12/24/72/168 几档，接口放宽一些。
pub const MIN_INTERVAL_HOURS: u32 = 1;
pub const MAX_INTERVAL_HOURS: u32 = 720;

/// 单个列表响应的大小上限：best 列表只有几 KB，256 KiB 足够且能挡住跑偏的大文件。
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// 单次请求超时（含读完 body）：连不上要尽快切下一个镜像。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 最多跟几跳重定向；每一跳都要重新过 [`validate_source_url`]。
const MAX_REDIRECTS: usize = 3;
/// 自定义订阅源固定 id（单个 URL，仿 BitComet）。
pub const CUSTOM_SOURCE_ID: &str = "custom";
/// 自定义订阅源展示名（服务端错误提示里使用）。
pub const CUSTOM_SOURCE_NAME: &str = "自定义订阅";
/// 自定义订阅地址长度上限。
const MAX_CUSTOM_URL_LEN: usize = 2048;

/// 一个内置订阅源：主地址 + 备用镜像（按顺序尝试，第一个成功即止）。
pub struct TrackerSourcePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub urls: &'static [&'static str],
}

/// 内置源只收社区维护、每天自动更新的两个 `best` 列表。
///
/// 不预置 `all`（一百多条会让 announce 数量膨胀），也不做在线发现；两个源
/// 有重叠，合并时去重。镜像只是同一份文件的不同托管：主地址失败才顺延。
pub const TRACKER_SOURCES: &[TrackerSourcePreset] = &[
    TrackerSourcePreset {
        id: "ngosang",
        name: "ngosang/trackerslist (best)",
        urls: &[
            "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
            "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/trackers_best.txt",
            "https://ngosang.github.io/trackerslist/trackers_best.txt",
        ],
    },
    TrackerSourcePreset {
        id: "xiu2",
        name: "XIU2/TrackersListCollection (best)",
        urls: &[
            "https://cf.trackerslist.com/best.txt",
            "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/best.txt",
            "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection@master/best.txt",
        ],
    },
];

/// 某个源最近一次成功抓取的缓存 + 最近一次错误。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackerCache {
    #[serde(default)]
    pub entries: Vec<String>,
    /// 最近一次成功抓取的 Unix 秒；`None` 表示从未成功过。
    #[serde(default)]
    pub fetched_at: Option<u64>,
    /// 最近一次尝试的错误；成功后清空。
    #[serde(default)]
    pub error: Option<String>,
}

/// `download_tracker_sync` 的完整形状：用户开关 + 每源缓存。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerSubscriptions {
    /// 已勾选的源 id（内置源 + 可选的 `custom`；未知 id 在 [`Self::sanitize`] 里丢掉）
    #[serde(default)]
    pub enabled: Vec<String>,
    /// 自定义订阅地址（单 URL，仿 BitComet；空 = 未配置）
    #[serde(default)]
    pub custom_url: String,
    /// 自动更新开关（默认关闭：不替用户静默联网）
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default = "default_interval_hours")]
    pub interval_hours: u32,
    /// 最近一次更新尝试时间（Unix 秒），用于自动更新的到期判断
    #[serde(default)]
    pub last_check: Option<u64>,
    #[serde(default)]
    pub caches: BTreeMap<String, TrackerCache>,
}

fn default_interval_hours() -> u32 {
    DEFAULT_INTERVAL_HOURS
}

impl Default for TrackerSubscriptions {
    fn default() -> Self {
        Self {
            enabled: Vec::new(),
            custom_url: String::new(),
            auto_update: false,
            interval_hours: DEFAULT_INTERVAL_HOURS,
            last_check: None,
            caches: BTreeMap::new(),
        }
    }
}

impl TrackerSubscriptions {
    /// 从设置值解析；空值给默认值。失败返回 Err（启动时由调用方记 WARN 并退回默认）。
    pub fn from_setting(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(Self::default());
        };
        let parsed: Self = serde_json::from_str(raw).map_err(|err| err.to_string())?;
        Ok(parsed.sanitize())
    }

    /// 清掉不认识的源 id、重复项与越界的间隔；自定义地址非法时连同它的启用
    /// 状态与缓存一起清掉。每次启动都会过一遍，坏配置不会把生效列表拖坏。
    pub fn sanitize(mut self) -> Self {
        self.custom_url = normalize_custom_url(&self.custom_url).unwrap_or_default();
        let custom_ready = !self.custom_url.is_empty();
        let mut enabled: Vec<String> = TRACKER_SOURCES
            .iter()
            .filter(|preset| self.enabled.iter().any(|id| id == preset.id))
            .map(|preset| preset.id.to_string())
            .collect();
        if custom_ready && self.enabled.iter().any(|id| id == CUSTOM_SOURCE_ID) {
            enabled.push(CUSTOM_SOURCE_ID.to_string());
        }
        self.enabled = enabled;
        self.interval_hours = self
            .interval_hours
            .clamp(MIN_INTERVAL_HOURS, MAX_INTERVAL_HOURS);
        self.caches.retain(|id, _| {
            TRACKER_SOURCES.iter().any(|preset| preset.id == id)
                || (custom_ready && id == CUSTOM_SOURCE_ID)
        });
        for cache in self.caches.values_mut() {
            let entries = std::mem::take(&mut cache.entries);
            cache.entries = normalize_trackers(&entries).trackers;
        }
        self
    }

    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|err| err.to_string())
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.enabled.iter().any(|item| item == id)
    }

    /// 自定义源是否启用（必须已经填了地址）。
    pub fn custom_enabled(&self) -> bool {
        !self.custom_url.is_empty() && self.is_enabled(CUSTOM_SOURCE_ID)
    }

    pub fn enabled_presets(&self) -> Vec<&'static TrackerSourcePreset> {
        TRACKER_SOURCES
            .iter()
            .filter(|preset| self.is_enabled(preset.id))
            .collect()
    }

    /// 到期判断：从未检查过也算到期；时钟回拨（now < last）按到期处理，不要卡死。
    pub fn is_due(&self, now: u64) -> bool {
        match self.last_check {
            None => true,
            Some(last) if now < last => true,
            Some(last) => now.saturating_sub(last) >= u64::from(self.interval_hours) * 3600,
        }
    }
}

/// 手动列表 + 订阅配置的运行时状态（AppState 用 RwLock 持有）。
#[derive(Debug, Clone)]
pub struct TrackerState {
    pub manual: Vec<String>,
    pub subs: TrackerSubscriptions,
}

/// 生效列表：手动在前，其次按内置源顺序追加上次成功的订阅结果，最后是自定义源，
/// 统一归一化去重。
pub fn merge_effective(manual: &[String], subs: &TrackerSubscriptions) -> Vec<String> {
    let mut raw: Vec<String> = manual.to_vec();
    for preset in TRACKER_SOURCES {
        if subs.is_enabled(preset.id)
            && let Some(cache) = subs.caches.get(preset.id)
        {
            raw.extend(cache.entries.iter().cloned());
        }
    }
    if subs.custom_enabled()
        && let Some(cache) = subs.caches.get(CUSTOM_SOURCE_ID)
    {
        raw.extend(cache.entries.iter().cloned());
    }
    normalize_trackers(&raw).trackers
}

/// 当前 Unix 秒（订阅缓存时间戳与到期判断共用）。
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// 把列表文本解析成 Tracker：一行一个，忽略空行 / `#` 注释 / UTF-8 BOM；
/// 再走 [`normalize_trackers`] 过滤协议与非法行。
pub fn parse_source_entries(text: &str) -> Vec<String> {
    let lines: Vec<String> = text
        .lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}').trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect();
    normalize_trackers(&lines).trackers
}

/// 校验并规范化自定义订阅地址：去首尾空白；空串表示未配置。
///
/// 与内置源同一口径：仅 https、公网、不带凭据；只接受单个地址（不允许空白/换行）。
pub fn normalize_custom_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > MAX_CUSTOM_URL_LEN {
        return Err(format!("地址过长（上限 {MAX_CUSTOM_URL_LEN} 字符）"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("地址不能包含空白字符".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|err| format!("URL 不合法：{err}"))?;
    validate_source_url(&parsed)?;
    Ok(trimmed.to_string())
}

/// 只允许 https 公网地址：拒绝 http、带凭据的 URL、localhost / 内网 / 链路本地 IP 字面量。
/// 预置 URL 是固定的，这里是防线：跳转与自定义源都不能把服务端变成内网探测器。
fn validate_source_url(url: &reqwest::Url) -> Result<(), String> {
    if url.scheme() != "https" {
        return Err(format!("只允许 https 地址（收到 {}）", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL 不允许携带用户名或密码".to_string());
    }
    let host = url.host_str().ok_or_else(|| "URL 缺少主机名".to_string())?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok_and(is_non_public_ip) {
        return Err(format!("拒绝内网或回环地址 {host}"));
    }
    let lower = bare.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err(format!("拒绝本地主机 {host}"));
    }
    Ok(())
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || octets == [255, 255, 255, 255]
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                // 100.64.0.0/10（CGNAT）
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7 唯一本地地址
                || (segments[0] & 0xfe00) == 0xfc00
                // fe80::/10 链路本地
                || (segments[0] & 0xffc0) == 0xfe80
                // ::ffff:a.b.c.d 映射的 IPv4 一律按非公网拒绝
                || (segments[0] == 0
                    && segments[1] == 0
                    && segments[2] == 0
                    && segments[3] == 0
                    && segments[4] == 0
                    && segments[5] == 0xffff)
        }
    }
}

/// Tracker 列表抓取器：禁用自动跳转（手动跟且逐跳校验）、短超时、限制响应大小。
pub struct TrackerFetcher {
    client: reqwest::Client,
}

impl TrackerFetcher {
    pub fn new() -> Result<Self, String> {
        let client = super::dns::configure(reqwest::Client::builder())
            .user_agent("Asmoday tracker-list/1")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|err| format!("初始化 Tracker 抓取客户端失败：{err}"))?;
        Ok(Self { client })
    }

    /// 按预置顺序尝试主地址与镜像，返回第一个成功且非空的列表。
    pub async fn fetch(&self, preset: &TrackerSourcePreset) -> Result<Vec<String>, String> {
        let mut errors = Vec::new();
        for url in preset.urls {
            match self.fetch_one(url).await {
                Ok(entries) => return Ok(entries),
                Err(err) => errors.push(format!("{url}：{err}")),
            }
        }
        Err(if errors.is_empty() {
            "没有可用地址".to_string()
        } else {
            errors.join("；")
        })
    }

    /// 抓取自定义订阅地址（同样逐跳校验、限时并限制响应大小）。
    pub async fn fetch_url(&self, raw_url: &str) -> Result<Vec<String>, String> {
        self.fetch_one(raw_url).await
    }

    async fn fetch_one(&self, raw_url: &str) -> Result<Vec<String>, String> {
        let mut url = reqwest::Url::parse(raw_url).map_err(|err| format!("URL 不合法：{err}"))?;
        for _ in 0..=MAX_REDIRECTS {
            validate_source_url(&url)?;
            let response = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(|err| format!("请求失败：{err}"))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
                    .ok_or_else(|| "重定向缺少 Location".to_string())?;
                let next = url
                    .join(&location)
                    .map_err(|err| format!("重定向地址不合法：{err}"))?;
                validate_source_url(&next)?;
                url = next;
                continue;
            }
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            let bytes = read_limited(response).await?;
            let text = String::from_utf8(bytes).map_err(|_| "响应不是 UTF-8 文本".to_string())?;
            let entries = parse_source_entries(&text);
            if entries.is_empty() {
                return Err("列表为空或没有合法的 tracker".to_string());
            }
            return Ok(entries);
        }
        Err("重定向次数过多".to_string())
    }
}

async fn read_limited(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    if let Some(length) = response.content_length()
        && length > MAX_RESPONSE_BYTES as u64
    {
        return Err(format!("响应超过 {MAX_RESPONSE_BYTES} 字节上限"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("读取响应失败：{err}"))?
    {
        if out.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(format!("响应超过 {MAX_RESPONSE_BYTES} 字节上限"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_subs(enabled: &[&str], caches: &[(&str, &[&str])]) -> TrackerSubscriptions {
        let mut map = BTreeMap::new();
        for (id, entries) in caches {
            map.insert(
                (*id).to_string(),
                TrackerCache {
                    entries: entries.iter().map(|entry| (*entry).to_string()).collect(),
                    fetched_at: Some(1),
                    error: None,
                },
            );
        }
        TrackerSubscriptions {
            enabled: enabled.iter().map(|id| (*id).to_string()).collect(),
            custom_url: String::new(),
            auto_update: false,
            interval_hours: DEFAULT_INTERVAL_HOURS,
            last_check: None,
            caches: map,
        }
    }

    #[test]
    fn effective_merges_manual_then_enabled_sources_with_dedupe() {
        let manual = vec![
            "udp://manual.example:1337/announce".to_string(),
            "udp://shared.example:1337/announce".to_string(),
        ];
        let subs = make_subs(
            &["xiu2", "ngosang"],
            &[
                (
                    "ngosang",
                    &[
                        "udp://shared.example:1337/announce",
                        "udp://ng.example:1337/announce",
                    ],
                ),
                (
                    "xiu2",
                    &[
                        "udp://shared.example:1337/announce",
                        "udp://xiu.example:1337/announce",
                        "not a tracker",
                    ],
                ),
            ],
        );
        let merged = merge_effective(&manual, &subs);
        assert_eq!(
            merged,
            vec![
                "udp://manual.example:1337/announce",
                "udp://shared.example:1337/announce",
                "udp://ng.example:1337/announce",
                "udp://xiu.example:1337/announce",
            ]
        );
    }

    #[test]
    fn disabled_source_cache_is_not_applied() {
        let subs = make_subs(
            &["ngosang"],
            &[
                ("ngosang", &["udp://ng.example:1337/announce"]),
                ("xiu2", &["udp://xiu.example:1337/announce"]),
            ],
        );
        assert_eq!(
            merge_effective(&[], &subs),
            vec!["udp://ng.example:1337/announce"]
        );
    }

    #[test]
    fn custom_cache_ignored_when_disabled() {
        let mut subs = make_subs(
            &["custom"],
            &[("custom", &["udp://custom.example:1337/announce"])],
        );
        subs.custom_url = "https://example.com/list.txt".to_string();
        assert_eq!(
            merge_effective(&[], &subs),
            vec!["udp://custom.example:1337/announce"]
        );
        subs.enabled.clear();
        assert!(merge_effective(&[], &subs).is_empty());
    }

    #[test]
    fn custom_url_sanitize_keeps_cache_only_when_valid_and_enabled() {
        let raw = r#"{"enabled":["custom"],"custom_url":"  https://example.com/list.txt  ","caches":{"custom":{"entries":["udp://custom.example:1337/announce"]}}}"#;
        let parsed = TrackerSubscriptions::from_setting(Some(raw)).unwrap();
        assert_eq!(parsed.enabled, vec!["custom"]);
        assert_eq!(parsed.custom_url, "https://example.com/list.txt");
        assert_eq!(
            merge_effective(&[], &parsed),
            vec!["udp://custom.example:1337/announce"]
        );

        // 清空或非法地址：禁用自定义源并删掉缓存，避免旧列表继续生效
        for bad in [
            "",
            "http://example.com/list.txt",
            "https://127.0.0.1/list.txt",
            "https://example.com/a b.txt",
        ] {
            let raw = format!(
                r#"{{"enabled":["custom"],"custom_url":"{bad}","caches":{{"custom":{{"entries":["udp://custom.example:1337/announce"]}}}}}}"#
            );
            let parsed = TrackerSubscriptions::from_setting(Some(&raw)).unwrap();
            assert!(parsed.enabled.is_empty(), "bad={bad}");
            assert!(!parsed.caches.contains_key("custom"), "bad={bad}");
            assert!(merge_effective(&[], &parsed).is_empty(), "bad={bad}");
        }
    }

    #[test]
    fn custom_url_accepts_public_https_and_rejects_unsafe() {
        assert_eq!(normalize_custom_url("").unwrap(), "");
        assert_eq!(
            normalize_custom_url("  https://example.com/list.txt  ").unwrap(),
            "https://example.com/list.txt"
        );
        for bad in [
            "http://example.com/list.txt",
            "https://localhost/list.txt",
            "https://192.168.1.2/list.txt",
            "https://user:pass@example.com/list.txt",
            "https://example.com/a\nb",
        ] {
            assert!(normalize_custom_url(bad).is_err(), "bad={bad}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_CUSTOM_URL_LEN));
        assert!(normalize_custom_url(&long).is_err());
    }

    #[test]
    fn source_text_skips_comments_blanks_bom_and_bad_schemes() {
        let text = "\u{feff}# comment\n\nudp://tracker.example:6969/announce\n udp://tracker.example:6969/announce \nftp://bad.example/announce\nhttp://ok.example:80/announce\r\n";
        assert_eq!(
            parse_source_entries(text),
            vec![
                "udp://tracker.example:6969/announce",
                "http://ok.example:80/announce",
            ]
        );
    }

    #[test]
    fn subscriptions_sanitize_and_due() {
        let raw = r#"{"enabled":["unknown","xiu2","xiu2"],"auto_update":true,"interval_hours":0,"caches":{"unknown":{"entries":["udp://x.example:1337/announce"]},"ngosang":{"entries":["udp://a.example:1337/announce","bad"]}}}"#;
        let parsed = TrackerSubscriptions::from_setting(Some(raw)).unwrap();
        assert_eq!(parsed.enabled, vec!["xiu2"]);
        assert!(parsed.auto_update);
        assert_eq!(parsed.interval_hours, MIN_INTERVAL_HOURS);
        assert!(!parsed.caches.contains_key("unknown"));
        assert_eq!(
            parsed.caches["ngosang"].entries,
            vec!["udp://a.example:1337/announce"]
        );

        let empty = TrackerSubscriptions::from_setting(None).unwrap();
        assert!(empty.enabled.is_empty());
        assert!(!empty.auto_update);
        assert_eq!(empty.interval_hours, DEFAULT_INTERVAL_HOURS);

        let never = TrackerSubscriptions::default();
        assert!(never.is_due(1_000), "never checked is due");
        let probe = TrackerSubscriptions {
            last_check: Some(1_000),
            interval_hours: 24,
            ..Default::default()
        };
        assert!(!probe.is_due(1_000 + 24 * 3600 - 1));
        assert!(probe.is_due(1_000 + 24 * 3600));
        assert!(probe.is_due(999), "clock going backwards is due");
    }

    #[test]
    fn source_urls_must_be_public_https() {
        for (url, ok) in [
            (
                "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best.txt",
                true,
            ),
            ("https://cf.trackerslist.com/best.txt", true),
            ("http://cf.trackerslist.com/best.txt", false),
            ("https://127.0.0.1/list.txt", false),
            ("https://[::1]/list.txt", false),
            ("https://10.0.0.5/list.txt", false),
            ("https://192.168.1.2/list.txt", false),
            ("https://localhost/list.txt", false),
            ("https://user:pass@example.com/list.txt", false),
        ] {
            let parsed = reqwest::Url::parse(url).unwrap();
            assert_eq!(validate_source_url(&parsed).is_ok(), ok, "url={url}");
        }
        for preset in TRACKER_SOURCES {
            assert!(!preset.urls.is_empty());
            for url in preset.urls {
                let parsed = reqwest::Url::parse(url).unwrap();
                validate_source_url(&parsed).unwrap_or_else(|err| panic!("{url}: {err}"));
            }
        }
    }
}
