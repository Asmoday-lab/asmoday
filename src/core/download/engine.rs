//! 任务执行器：HTTP 多连接分段下载、BT 调度、远端探测与文件命名规则。

use super::*;

pub(super) async fn run_task(
    engine: EngineHandle,
    manager: Arc<DownloadManager>,
    handle: Arc<TaskHandle>,
) {
    // 排队：信号量限制全局并发
    let _permit = match engine.max_concurrent.acquire().await {
        Ok(permit) => permit,
        Err(_) => return,
    };
    // 排队期间被暂停/删除：直接退出（状态已由 pause()/remove() 改好）
    if handle.current_token().is_cancelled() {
        return;
    }

    let gid = handle.state.lock().await.gid.clone();
    let outcome = download_task(&engine, &handle).await;

    match outcome {
        Ok(()) => {
            let mut state = handle.state.lock().await;
            if state.status == Status::Active {
                state.status = Status::Complete;
                state.speed = 0;
                state.connections = 0;
                let control = state.control_path();
                drop(state);
                // 成功即清控制文件
                let _ = tokio::fs::remove_file(control).await;
                manager.mark_stopped(&gid).await;
                engine.events.send((gid, Event::Complete)).ok();
            }
        }
        Err(FailKind::Cancelled) => {
            // 「删除任务并连带删文件」：不要重建控制文件，否则删完又残留一个 .aria2
            if handle.purging_files() {
                return;
            }
            // 暂停：状态已被 pause() 置好；落控制文件供下次续传
            let state = handle.state.lock().await;
            let control = serde_json::json!({
                "gid": state.gid,
                "url": state.uris.first().cloned().unwrap_or_default(),
                "total": state.total,
                "etag": state.etag,
                "segments": state.segments,
            });
            let path = state.control_path();
            drop(state);
            let _ = tokio::fs::write(path, control.to_string()).await;
        }
        Err(FailKind::Failed(code, msg)) => {
            let mut state = handle.state.lock().await;
            // Waiting：探测阶段（转 Active 之前）就失败，同样要落定成 error，
            // 否则任务永远悬在 waiting。Paused（用户刚暂停）不覆盖。
            if matches!(state.status, Status::Active | Status::Waiting) {
                state.status = Status::Error;
                state.error_code = code;
                state.error_message = msg;
                state.speed = 0;
                state.connections = 0;
                drop(state);
                manager.mark_stopped(&gid).await;
                engine.events.send((gid, Event::Error)).ok();
            }
        }
    }
}

/// BT 任务协程：加入会话 → 周期性同步 → 落定完成/失败。
///
/// 与 HTTP 任务的区别：没有「分段 worker 全部返回」这种天然终点，完成与否
/// 只有 librqbit 知道。所以这里是一个轻量监控循环（800ms），把最终状态
/// 写回任务表并发通知；暂停不退出（用户随时可能恢复）。
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_bt_task(
    manager: Arc<DownloadManager>,
    bt: Arc<BtEngine>,
    events: broadcast::Sender<(String, Event)>,
    permit: Arc<Semaphore>,
    handle: Arc<TaskHandle>,
    source: TorrentSource,
    only_files: Option<Vec<usize>>,
    paused: bool,
) {
    // 与 HTTP 任务共用 max-concurrent-downloads 配额
    let _permit = match permit.acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => return,
    };

    let gid = handle.state.lock().await.gid.clone();
    let dir = handle.state.lock().await.dir.clone();

    // Tracker 列表在这一刻取快照：页面上改完只影响之后添加的任务
    let trackers = manager.trackers();
    let torrent = match bt.add(source, &dir, only_files, paused, &trackers).await {
        Ok(torrent) => torrent,
        Err(err) => {
            let mut state = handle.state.lock().await;
            // 用户可能在 add 期间就删了任务，别把 Removed 覆盖成 Error
            if matches!(
                state.status,
                Status::Waiting | Status::Active | Status::Paused
            ) {
                state.status = Status::Error;
                state.error_code = 1;
                state.error_message = err;
                state.speed = 0;
                state.connections = 0;
                drop(state);
                manager.mark_stopped(&gid).await;
                events.send((gid, Event::Error)).ok();
            }
            return;
        }
    };

    let info_hash = torrent.info_hash().as_string();
    {
        let mut state = handle.state.lock().await;
        if state.status == Status::Removed {
            drop(state);
            bt.remove(&torrent).await;
            return;
        }
        // 加会话期间用户可能已点暂停：先挂上句柄，再按当前状态补一刀
        let should_pause = state.status == Status::Paused;
        state.bt = Some(torrent.clone());
        state.info_hash = info_hash;
        // 第一次同步：把种子名/文件清单/总长填上，客户端立刻能看到结构
        state.refresh_speed();
        drop(state);
        if should_pause {
            let _ = bt.pause(&torrent).await;
        }
    }
    events.send((gid.clone(), Event::Start)).ok();

    loop {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let (status, _) = {
            let mut state = handle.state.lock().await;
            state.refresh_speed();
            (state.status, state.error_code)
        };
        match status {
            Status::Removed => return,
            Status::Complete => {
                manager.mark_stopped(&gid).await;
                // aria2 在 BT 完成时两条通知都发：onBtDownloadComplete 给种子，
                // onDownloadComplete 给通用列表（AriaNg 靠后者刷新行状态）。
                events.send((gid.clone(), Event::BtComplete)).ok();
                events.send((gid, Event::Complete)).ok();
                return;
            }
            Status::Error => {
                manager.mark_stopped(&gid).await;
                events.send((gid, Event::Error)).ok();
                return;
            }
            _ => {}
        }
    }
}

/// 失败日志里标出进程看到的代理：cf_clearance 绑定出口 IP，浏览器与下载器
/// 走不同出口时 Cookie 必然失效。只打印 host:port，绝不打印代理账号密码。
pub(super) fn proxy_summary() -> String {
    let mut parts = Vec::new();
    for (label, keys) in [
        ("http", ["http_proxy", "HTTP_PROXY"]),
        ("https", ["https_proxy", "HTTPS_PROXY"]),
        ("all", ["all_proxy", "ALL_PROXY"]),
    ] {
        if let Some(value) = keys.iter().find_map(|key| std::env::var(key).ok()) {
            let host = value.rsplit('@').next().unwrap_or(&value);
            parts.push(format!(
                "{label}={}",
                host.chars().take(64).collect::<String>()
            ));
        }
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(" ")
    }
}

/// 日志只记「发了哪些头 / 各多长」，绝不打印 Cookie、Authorization 的值。
pub(super) fn header_summary(headers: &reqwest::header::HeaderMap) -> String {
    let summary = headers
        .iter()
        .map(|(name, value)| format!("{}={}B", name.as_str(), value.len()))
        .collect::<Vec<_>>()
        .join(",");
    if summary.is_empty() {
        "(none; client defaults only)".to_string()
    } else {
        summary
    }
}

/// 发一次请求并**自己**跟随 3xx，每一跳重新装上同一份请求头。
///
/// 为什么不用 reqwest 的自动跟随：它在跨源跳转时按规范删掉 `Cookie` /
/// `Authorization` / `Proxy-Authorization`（`remove_sensitive_headers`），而且
/// 这个行为不受 redirect policy 控制。浏览器插件抓下来的链接恰好最常跨源跳
/// （短链 → CDN、图片站 → 图床、`/download?id=` → 对象存储），头一丢就是 403/401；
/// 原版 aria2 的 `--header` 是**每一跳原样重发**的，这里对齐它。
///
/// Range 也逐跳重发：跳转后拿到的是同一个文件，续传语义不能断。
pub(super) async fn send_following(
    engine: &EngineHandle,
    method: reqwest::Method,
    uri: &str,
    headers: &reqwest::header::HeaderMap,
    range: Option<&str>,
    cookies: &mut TaskCookies,
) -> Result<reqwest::Response, FailKind> {
    let mut url = reqwest::Url::parse(uri)
        .map_err(|err| FailKind::Failed(1, format!("bad url {uri}: {err}")))?;
    for _ in 0..=MAX_REDIRECTS {
        let mut hop_headers = headers.clone();
        cookies.apply(&mut hop_headers);
        let mut request = engine
            .http
            .request(method.clone(), url.clone())
            .headers(hop_headers.clone());
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }
        let response = request
            .send()
            .await
            .map_err(|err| FailKind::Failed(1, err.to_string()))?;
        cookies.absorb(response.headers());
        let status = response.status();
        // 只有失败才打日志：403 到底出在哪一跳、当时带了哪些头，一眼可查
        if !status.is_success() && !status.is_redirection() {
            crate::log_warn!(
                "download {} {} range={} -> {}; sent headers: {}; proxy: {}",
                method,
                url,
                range.unwrap_or("-"),
                status,
                header_summary(&hop_headers),
                proxy_summary()
            );
        }
        if !status.is_redirection() {
            return Ok(response);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
        else {
            // 3xx 却没有 Location：交给调用方按状态码判定失败
            return Ok(response);
        };
        let next = url
            .join(location)
            .map_err(|err| FailKind::Failed(1, format!("bad redirect target {location}: {err}")))?;
        // http(s) 之外（file://、ftp://）不跟：那不是我们要下的东西
        if !matches!(next.scheme(), "http" | "https") {
            return Err(FailKind::Failed(
                1,
                format!("redirected to unsupported scheme: {next}"),
            ));
        }
        url = next;
    }
    Err(FailKind::Failed(
        1,
        format!("too many redirects (> {MAX_REDIRECTS})"),
    ))
}

/// `bytes 0-0/12345` → `Some(12345)`；`bytes 0-0/*` → `None`
pub(super) fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit_once('/')?.1.trim().parse::<u64>().ok()
}

/// 从响应头读出探测结果（首请求就是普通 GET，没有独立探针）
pub(super) fn remote_info_from(response: &reqwest::Response) -> RemoteInfo {
    let headers = response.headers();
    let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let accept_ranges = partial
        || headers
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("bytes"));
    let total = if partial {
        headers
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_range_total)
    } else {
        headers
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
    };
    let etag = headers
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    RemoteInfo {
        total,
        accept_ranges,
        etag,
    }
}

pub(super) fn plain_excerpt(raw: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect()
}

/// Cloudflare 的 `Just a moment...` 是**质询页**而不是权限拒绝：它要求客户端
/// 跑 JS / Turnstile 换 `cf_clearance`，而 clearance 绑定 IP + UA + TLS 指纹，
/// 换一个下载器就失效。这时候「补 Cookie/Referer」的建议是错的，得说清楚。
pub(super) fn classify_reject(raw: &str) -> RejectDetail {
    let lower = raw.to_ascii_lowercase();
    let challenge = lower.contains("just a moment")
        || lower.contains("cf-chl")
        || lower.contains("challenge-platform")
        || lower.contains("cf-turnstile")
        || lower.contains("checking your browser")
        || lower.contains("cf-browser-verification")
        || lower.contains("enable javascript and cookies to continue");
    if challenge {
        return RejectDetail {
            reason: Some(
                "Cloudflare browser challenge: this site requires a JavaScript / Turnstile check that no download client (aria2 included) can pass by itself. Open the link in your browser first, then pass the cf_clearance Cookie together with the EXACT same User-Agent through the SAME exit IP (proxy); cf_clearance is bound to IP + UA + TLS fingerprint and expires quickly".to_string(),
            ),
            excerpt: None,
        };
    }
    // 只有四位错误码、没有挑战脚本 = 防火墙硬判决，换头没用
    let cf_code = ["1020", "1010", "1015", "1006", "1007", "1008", "1009"]
        .into_iter()
        .find(|code| {
            let short = format!("error {code}");
            let long = format!("error code: {code}");
            lower.contains(short.as_str()) || lower.contains(long.as_str())
        });
    if let Some(code) = cf_code {
        return RejectDetail {
            reason: Some(format!(
                "Cloudflare firewall verdict {code}: IP / browser-signature / rate-limit rejection, not a missing header. Retrying or adding cookies will not help; the exit IP or client fingerprint must change"
            )),
            excerpt: None,
        };
    }
    let excerpt = plain_excerpt(raw);
    RejectDetail {
        reason: None,
        excerpt: (!excerpt.is_empty()).then_some(excerpt),
    }
}

/// 读一小段响应体并分类。站点可能只回了 403 头却磨蹭着不发 body，给短超时。
pub(super) async fn reject_detail(response: &mut reqwest::Response) -> Option<RejectDetail> {
    let mut text = String::new();
    let read = async {
        while text.len() < 8192 {
            match response.chunk().await.ok().flatten() {
                Some(chunk) => text.push_str(&String::from_utf8_lossy(&chunk)),
                None => break,
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), read).await;
    (!text.is_empty()).then(|| classify_reject(&text))
}

/// 目标站明确拒绝：错误信息带上可执行的诊断结论 + 站点原文摘录。
/// 这条消息会原样进 tellStatus 的 errorMessage（插件 / WebUI 直接展示给用户）。
pub(super) fn http_reject(status: reqwest::StatusCode, detail: Option<&RejectDetail>) -> FailKind {
    let code = status.as_u16() as u32;
    let fallback = "the link may need Cookie/Referer that were not forwarded, or a WAF is blocking non-browser clients";
    let msg = if let Some(reason) = detail.and_then(|item| item.reason.as_deref()) {
        format!("HTTP {status} ({reason})")
    } else {
        match code {
            401 | 403 => format!("HTTP {status} (target site refused: {fallback})"),
            _ => format!("HTTP {status}"),
        }
    };
    let excerpt = detail
        .and_then(|item| item.excerpt.as_deref())
        .map(|text| format!("; server said: {text}"))
        .unwrap_or_default();
    FailKind::Failed(code, format!("{msg}{excerpt}"))
}

/// 起手式：**只发一次普通 GET，这个响应体直接拿去下载**（对齐原版 aria2）。
///
/// v4.9.52/54 的独立探测链会先连发 HEAD、GET+Range、GET 三次，再另起一次下载
/// 请求。一次性签名链接 / 按请求次数做风控的 WAF 恰好被这几次「白请求」耗掉：
/// 探测全过、真正下载却 403，而 aria2 从头到尾只发一次所以能下。现在没有
/// 独立探测阶段——这一个响应既给长度 / ETag / Range 能力，也直接是数据流。
pub(super) async fn open_remote(
    engine: &EngineHandle,
    uri: &str,
    headers: &reqwest::header::HeaderMap,
    cookies: &mut TaskCookies,
) -> Result<(reqwest::Response, RemoteInfo), FailKind> {
    let mut response =
        send_following(engine, reqwest::Method::GET, uri, headers, None, cookies).await?;
    if !response.status().is_success() {
        let status = response.status();
        let detail = reject_detail(&mut response).await;
        return Err(http_reject(status, detail.as_ref()));
    }
    let info = remote_info_from(&response);
    Ok((response, info))
}

/// 首响应到手、还没落盘之前定稿文件名（对齐 aria2 的顺序）：
/// 1. 没有显式 `out` 时，用 `Content-Disposition` 的名字（不合法则整段忽略）；
/// 2. `allow-overwrite=false`（默认）且目标已存在、又没有可续传控制文件时，
///    按 `name.1.ext` … `name.9999.ext` 自动改名，绝不覆盖已有文件。
///
/// `name_resolved` 门闩：暂停恢复会重跑 `download_task`，没有它每恢复一次就会
/// 再加一个 `.N`，并把控制文件留在旧名字上。
pub(super) async fn resolve_target_name(
    handle: &Arc<TaskHandle>,
    response: &reqwest::Response,
    total: Option<u64>,
    etag: &Option<String>,
) -> Result<(), FailKind> {
    if handle.state.lock().await.name_resolved {
        return Ok(());
    }

    // 1. Content-Disposition：aria2 的 `-o` 优先，所以只有自动命名时才接管
    if let Some(raw) = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .map(|value| value.as_bytes())
    {
        // HeaderValue::to_str() 只认 ASCII；`filename="…"` 里的非 ASCII 字节
        // 要按 aria2 `content-disposition-default-utf8` 的口径解释（默认 ISO-8859-1）
        let default_utf8 = {
            let state = handle.state.lock().await;
            option_flag(
                &state.options.extra,
                "content-disposition-default-utf8",
                false,
            )
        };
        if let Some(name) = filename_from_disposition(&decode_disposition_bytes(raw, default_utf8))
        {
            let mut state = handle.state.lock().await;
            if state.options.out.is_none() && state.out_name != name {
                state.out_name = name;
            }
        }
    }

    // 2. 同名冲突（aria2 `shouldCancelDownloadForSafety` / `tryAutoFileRenaming`）
    let (dir, name, allow_overwrite, auto_renaming) = {
        let state = handle.state.lock().await;
        (
            state.dir.clone(),
            state.out_name.clone(),
            option_flag(&state.options.extra, "allow-overwrite", false),
            option_flag(&state.options.extra, "auto-file-renaming", true),
        )
    };
    if !allow_overwrite {
        let target = dir.join(&name);
        let exists = tokio::fs::metadata(&target)
            .await
            .map(|meta| meta.is_file())
            .unwrap_or(false);
        if exists {
            // 控制文件与本次的 total / ETag 对得上 = 本任务的续传，不改名
            let control = dir.join(format!("{name}.aria2"));
            let resumable = load_control(&control)
                .await
                .is_some_and(|saved| saved.total == total.unwrap_or(0) && saved.etag == *etag);
            if !resumable {
                if !auto_renaming {
                    return Err(FailKind::Failed(
                        13, // aria2 FILE_ALREADY_EXISTS
                        format!("file already exists: {}", target.display()),
                    ));
                }
                let mut picked = None;
                for index in 1..10000 {
                    let candidate = renamed_candidate(&name, index);
                    let busy = tokio::fs::metadata(dir.join(&candidate))
                        .await
                        .map(|meta| meta.is_file())
                        .unwrap_or(false);
                    // aria2：候选已存在但有 .aria2 控制文件，视为未完成任务可复用
                    let has_control = tokio::fs::metadata(dir.join(format!("{candidate}.aria2")))
                        .await
                        .is_ok();
                    if !busy || has_control {
                        picked = Some(candidate);
                        break;
                    }
                }
                let Some(candidate) = picked else {
                    return Err(FailKind::Failed(
                        14, // aria2 FILE_RENAMING_FAILED
                        format!("file renaming failed: {}", target.display()),
                    ));
                };
                crate::log_info!("download target renamed: {name} -> {candidate}");
                handle.state.lock().await.out_name = candidate;
            }
        }
    }

    handle.state.lock().await.name_resolved = true;
    Ok(())
}

pub(super) async fn download_task(engine: &EngineHandle, handle: &Arc<TaskHandle>) -> TaskOutcome {
    let cancel = handle.current_token();
    let (uri, headers) = {
        let state = handle.state.lock().await;
        (
            state.uris.first().cloned().unwrap_or_default(),
            task_header_map(
                state.options.user_agent.as_deref(),
                state.options.referer.as_deref(),
                &state.options.headers,
            ),
        )
    };

    // 1. 首请求：一次普通 GET，既是探测也是数据流（原版 aria2 的形态）。
    //    绝不能在这里另发 HEAD / Range 探针——一次性签名链接会被白白耗掉。
    let mut cookies = TaskCookies::default();
    let (first, probe) = open_remote(engine, &uri, &headers, &mut cookies).await?;
    let total = probe.total;
    let etag = probe.etag;

    {
        let mut state = handle.state.lock().await;
        state.total = total.unwrap_or(0);
        state.etag = etag.clone();
    }

    // aria2 文件名策略：CD 取名 + 同名自动改名，只在首次开跑时定稿一次。
    // 必须排在 target_path() 之前，也必须在首响应消费之前（headers 还在这里）。
    resolve_target_name(handle, &first, total, &etag).await?;

    // 2. 分段方案：只有站点明确说支持 Range、文件够大、且引擎开了多段才分段。
    //    其余情况（绝大多数插件链接）直接消费首响应，全程只有一个请求。
    let want_split =
        probe.accept_ranges && total.is_some_and(|t| t >= MIN_SPLIT_BYTES) && engine.segments > 1;
    let target = handle.state.lock().await.target_path();
    let file_ready = tokio::fs::metadata(&target)
        .await
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    let mut initial = Some(first);
    let segments: Vec<SegmentState> = {
        let saved = if file_ready {
            load_control(&handle.state.lock().await.control_path()).await
        } else {
            None
        };
        match (total, want_split, saved) {
            (Some(t), true, Some(saved))
                if saved.total == t
                    && saved.etag == etag
                    && !saved.segments.is_empty()
                    && segments_fit(&saved.segments, t) =>
            {
                initial = None; // 续传：另发带 Range 的请求
                saved.segments
            }
            (Some(t), true, _) => {
                initial = None; // 分段：另发带 Range 的请求
                split_segments(t, engine.segments)
            }
            // 单流：不发 Range 头，首响应直接是数据流；长度靠收尾校验
            _ => vec![SegmentState {
                start: 0,
                end: u64::MAX,
                done: 0,
            }],
        }
    };
    let segment_count = segments.len();

    {
        let mut state = handle.state.lock().await;
        state.segments = segments.clone();
        state.status = Status::Active;
        state.connections = segments.len();
    }
    engine
        .events
        .send((handle.state.lock().await.gid.clone(), Event::Start))
        .ok();

    // 3. 分段并发（首段可能直接复用首响应）
    let mut workers = Vec::with_capacity(segment_count);
    for (index, seg) in segments.into_iter().enumerate() {
        let bootstrap = if index == 0 { initial.take() } else { None };
        workers.push(tokio::spawn(download_segment(
            engine.clone(),
            handle.clone(),
            cancel.clone(),
            seg,
            bootstrap,
            cookies.clone(),
        )));
    }
    let mut first_error: Option<FailKind> = None;
    for worker in workers {
        match worker.await {
            Ok(Ok(())) => {}
            Ok(Err(kind)) => {
                // 一个段失败：取消其余段，只保留第一个错误
                if first_error.is_none() {
                    first_error = Some(kind);
                }
                cancel.cancel();
            }
            Err(join_err) => {
                if first_error.is_none() {
                    first_error = Some(FailKind::Failed(1, join_err.to_string()));
                }
                cancel.cancel();
            }
        }
    }
    if let Some(kind) = first_error {
        // 谎报 Accept-Ranges 的 WAF：分段请求被 403/405/501 打回 → 清掉半成品，
        // 退回一个普通 GET 单流再试（对齐 aria2 的兜底形态）。
        if segment_count > 1
            && matches!(&kind, FailKind::Failed(code, _) if matches!(*code, 403 | 405 | 501))
        {
            crate::log_warn!(
                "{uri}: server refused ranged requests; falling back to a single plain GET"
            );
            // 分段失败时各 worker 已经 cancel 过旧令牌，回退这一轮必须换新，
            // 否则单流刚起跑就被自己取消，任务永远悬在 active。
            handle.reset_token();
            let cancel = handle.current_token();
            tokio::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&target)
                .await
                .map_err(|err| FailKind::Failed(1, err.to_string()))?;
            download_segment(
                engine.clone(),
                handle.clone(),
                cancel.clone(),
                SegmentState {
                    start: 0,
                    end: u64::MAX,
                    done: 0,
                },
                None,
                cookies.clone(),
            )
            .await?;
            let mut state = handle.state.lock().await;
            state.segments = vec![SegmentState {
                start: 0,
                end: u64::MAX,
                done: state.total,
            }];
            state.connections = 1;
        } else {
            return Err(kind);
        }
    }

    // 4. 收尾校验
    let (completed, total) = {
        let state = handle.state.lock().await;
        (state.completed(), state.total)
    };
    if total > 0 && completed != total {
        return Err(FailKind::Failed(
            13,
            format!("length mismatch: got {completed}, want {total}"),
        ));
    }
    Ok(())
}

/// 控制文件里的段是否仍与总长吻合（防「换文件后续传」的脏数据）
pub(super) fn segments_fit(segments: &[SegmentState], total: u64) -> bool {
    segments
        .iter()
        .all(|s| s.start < total && (s.end == u64::MAX || s.end < total))
}

/// 单段下载：Range 拉流写文件，带有限重试
pub(super) async fn download_segment(
    engine: EngineHandle,
    handle: Arc<TaskHandle>,
    cancel: CancellationToken,
    mut seg: SegmentState,
    mut initial: Option<reqwest::Response>,
    mut cookies: TaskCookies,
) -> Result<(), FailKind> {
    let (uri, path) = {
        let state = handle.state.lock().await;
        (
            state.uris.first().cloned().unwrap_or_default(),
            state.target_path(),
        )
    };

    // 从头开始的单流：先清空，免得上次失败留下的长文件在尾部残留旧字节。
    let fresh_single = seg.end == u64::MAX && seg.start == 0 && seg.done == 0;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(fresh_single)
        .open(&path)
        .await
        .map_err(|err| FailKind::Failed(1, format!("open {}: {err}", path.display())))?;

    let mut retries = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(FailKind::Cancelled);
        }
        let ranged = seg.end != u64::MAX;
        // 每轮重试都从任务状态现取请求头：changeOption 补的 Cookie 在运行中的任务上也生效
        let headers = {
            let state = handle.state.lock().await;
            task_header_map(
                state.options.user_agent.as_deref(),
                state.options.referer.as_deref(),
                &state.options.headers,
            )
        };
        let range = ranged.then(|| format!("bytes={}-{}", seg.start + seg.done, seg.end));

        // 首段直接复用 open_remote 打开的响应：整条任务只发一次请求。
        // 只有断流重试 / 真正的分段任务才会再发新请求。
        let outcome = match initial.take() {
            Some(response) => Ok(response),
            None => {
                send_following(
                    &engine,
                    reqwest::Method::GET,
                    &uri,
                    &headers,
                    range.as_deref(),
                    &mut cookies,
                )
                .await
            }
        };

        match outcome {
            Ok(resp) if resp.status().is_success() => {
                // 服务器无视 Range 返回 200：多段任务会被写花，直接失败
                if ranged && seg.start + seg.done > 0 && resp.status() == reqwest::StatusCode::OK {
                    return Err(FailKind::Failed(
                        1,
                        "server ignored Range request".to_string(),
                    ));
                }
                let mut stream = resp.bytes_stream();
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(FailKind::Cancelled),
                        chunk = stream.next() => {
                            let Some(chunk) = chunk else { break };
                            let chunk = match chunk {
                                Ok(bytes) => bytes,
                                Err(err) => {
                                    retries += 1;
                                    if retries > 3 {
                                        return Err(FailKind::Failed(1, err.to_string()));
                                    }
                                    tokio::time::sleep(Duration::from_secs(retries as u64)).await;
                                    break; // 重建请求，从 done 处续传
                                }
                            };
                            let offset = seg.start + seg.done;
                            file.seek(std::io::SeekFrom::Start(offset))
                                .await
                                .map_err(|err| FailKind::Failed(1, err.to_string()))?;
                            file.write_all(&chunk)
                                .await
                                .map_err(|err| FailKind::Failed(1, err.to_string()))?;
                            seg.done += chunk.len() as u64;
                            let mut state = handle.state.lock().await;
                            if let Some(recorded) =
                                state.segments.iter_mut().find(|s| s.start == seg.start)
                            {
                                recorded.done = seg.done;
                            }
                        }
                    }
                }
                // 流结束：本段写满即完成
                if !ranged || seg.start + seg.done > seg.end {
                    return Ok(());
                }
                // 服务器提前断流：可重试，从断点继续
                retries += 1;
                if retries > 3 {
                    return Err(FailKind::Failed(
                        1,
                        format!("segment ended early at {}", seg.start + seg.done),
                    ));
                }
            }
            Ok(mut resp) => {
                // 416：续传场景下段已完整，视为成功
                if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                    return Ok(());
                }
                let status = resp.status();
                // 401/403/404/405/501 是确定性拒绝：重试四次只会多挨四次风控，
                // 还会把一次性链接彻底耗死。立刻失败，并把站点原文带回去。
                if (status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS)
                    || status == reqwest::StatusCode::NOT_IMPLEMENTED
                {
                    let detail = reject_detail(&mut resp).await;
                    return Err(http_reject(status, detail.as_ref()));
                }
                retries += 1;
                if retries > 3 {
                    return Err(http_reject(status, None));
                }
                tokio::time::sleep(Duration::from_secs(retries as u64)).await;
            }
            Err(err) => {
                retries += 1;
                if retries > 3 {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_secs(retries as u64)).await;
            }
        }
    }
}

pub(super) async fn load_control(path: &Path) -> Option<SavedControl> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

// ---------------------------------------------------------------------------
// 工具函数
// ---------------------------------------------------------------------------

pub(super) fn new_gid() -> String {
    // aria2 的 GID 是 16 个十六进制字符
    format!("{:016x}", rand::random::<u64>())
}

pub(super) fn normalize(path: &Path) -> PathBuf {
    PathBuf::from(crate::core::fs::normalize_display(path))
}

/// 规范化目标目录：存在的路径直接 canonicalize；不存在的路径沿父级找到最近的
/// 已存在祖先做 canonicalize，再接回尚未创建的剩余段。
///
/// 不能对不存在的路径只做字面 `normalize`：`<root>/link/new` 里 `link` 若是指向
/// 根外的软链接，字符串前缀比对会放行，随后的 `create_dir_all` 就把目录建出去了。
pub(super) fn canonical_or_nearest(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    loop {
        let (Some(parent), Some(name)) = (cursor.parent(), cursor.file_name()) else {
            return normalize(path);
        };
        suffix.push(name.to_os_string());
        cursor = parent;
        if let Ok(mut base) = std::fs::canonicalize(cursor) {
            for part in suffix.iter().rev() {
                base.push(part.as_os_str());
            }
            return normalize(&base);
        }
    }
}

/// 展示用的路径文本：剥掉 Windows canonicalize 的 `\\?\` / `\\?\UNC\` 前缀
/// （verbatim 路径禁用 `/`，混着用会让客户端 open 失败），保留大小写。
pub(super) fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    text.strip_prefix(r"\\?\")
        .map(str::to_string)
        .unwrap_or_else(|| text.into_owned())
}

/// 可比较的路径文本：剥掉 Windows canonicalize 的 `\\?\` / `\\?\UNC\` 前缀，
/// 反斜杠归一成正斜杠，Windows 上再统一小写。
pub(super) fn display_comparable(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('\\', "/");
    if let Some(rest) = text.strip_prefix("//?/UNC/") {
        text = format!("/{rest}");
    } else if let Some(rest) = text.strip_prefix("//?/") {
        text = rest.to_string();
    }
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// root 是否包含 path（应传 canonical 路径；Windows 大小写不敏感）
pub(super) fn path_contains(root: &Path, path: &Path) -> bool {
    let root_text = display_comparable(root);
    let path_text = display_comparable(path);
    let root_text = root_text.trim_end_matches('/');
    if root_text.is_empty() {
        return false;
    }
    path_text == root_text || path_text.starts_with(&format!("{root_text}/"))
}

/// out 文件名白名单：禁路径分隔与 `..`
pub(super) fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.len() < 255
}

/// magnet: 链接，或 40 位十六进制 info hash（aria2 也接受裸 hash）
pub(super) fn is_torrent_uri(uri: &str) -> bool {
    uri.starts_with("magnet:")
        || (uri.len() == 40 && uri.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// aria2 `createSafePath` / `fixTaintedBasename`：把路径成分与控制字符转成 `%XX`。
///
/// 关键在 percent-decode **之后**再净化：`%2F` / `%5C` / `%2E%2E` 解出来是 `/`、
/// `\`、`..`，直接 `dir.join(name)` 就能把文件写到保存目录之外。转成字面 `%2F`
/// 后永远只是一个 basename（与 aria2 的表现一致）。
pub(super) fn safe_basename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        let code = ch as u32;
        // aria2 escapePath 逐字节处理控制字符；Windows 上另有这些非法字符
        let tainted = matches!(ch, '/' | '\\' | '"' | '*' | ':' | '<' | '>' | '?' | '|')
            || code < 0x20
            || code == 0x7f;
        if tainted {
            let buf = ch.to_string();
            for byte in buf.as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        return "index.html".to_string();
    }
    out
}

/// URL → 文件名（去 query/fragment，percent-decode，再净化成 basename）。
/// 空路径回退 `index.html`，对齐 aria2 的 `Request::DEFAULT_FILE`。
pub(super) fn filename_from_url(uri: &str) -> String {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let name = path.rsplit('/').next().unwrap_or("");
    safe_basename(&percent_decode(name))
}

/// `Content-Disposition` → 文件名（aria2 `HttpResponse::determineFilename`）。
///
/// RFC 6266 的扩展形式 `filename*=UTF-8''…` 优先于 `filename=`。名字里带路径
/// 成分、`..` 或控制字符时**整段忽略**（aria2 `getContentDispositionFilename` 的
/// `detectDirTraversal` + `find_first_of("/\\")`），退回 URL 推导名。
pub(super) fn filename_from_disposition(value: &str) -> Option<String> {
    let parts: Vec<&str> = value.split(';').map(str::trim).collect();
    for part in parts.iter().filter(|part| part.starts_with("filename*=")) {
        let rest = &part["filename*=".len()..];
        let after = rest.split("''").nth(1).unwrap_or(rest);
        if let Some(name) = safe_disposition_name(&percent_decode(after.trim_matches('"'))) {
            return Some(name);
        }
    }
    for part in parts.iter().filter(|part| part.starts_with("filename=")) {
        let rest = &part["filename=".len()..];
        if let Some(name) = safe_disposition_name(rest.trim_matches('"')) {
            return Some(name);
        }
    }
    None
}

/// aria2 `iso8859p1ToUtf8` 的口径：默认把 `filename=` 的裸字节当 ISO-8859-1；
/// 开了 `content-disposition-default-utf8` 才按 UTF-8 解（`filename*` 不受影响）。
pub(super) fn decode_disposition_bytes(raw: &[u8], default_utf8: bool) -> String {
    if default_utf8 || raw.is_ascii() {
        String::from_utf8_lossy(raw).into_owned()
    } else {
        raw.iter().map(|byte| char::from(*byte)).collect()
    }
}

pub(super) fn safe_disposition_name(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains("..")
        || raw.chars().any(|ch| (ch as u32) < 0x20 || ch == '\u{7f}')
    {
        return None;
    }
    Some(safe_basename(raw))
}

/// aria2 `tryAutoFileRenaming`：在扩展名前插 `.N`（`file.zip` → `file.1.zip`）。
/// 隐藏文件 `.foo` 不切扩展名（aria2 的 `idx != 0` 规则）。
pub(super) fn renamed_candidate(name: &str, index: usize) -> String {
    let dot = name.rfind('.');
    let slash = name.rfind(['/', '\\']);
    match dot {
        Some(dot) if dot > 0 && slash.is_none_or(|s| s + 1 < dot) => {
            format!("{}.{}{}", &name[..dot], index, &name[dot..])
        }
        _ => format!("{name}.{index}"),
    }
}

/// `TaskOptions::extra` 里的 aria2 布尔选项（默认按 aria2 的出厂值）。
pub(super) fn option_flag(extra: &[(String, String)], key: &str, default: bool) -> bool {
    match extra.iter().find(|(name, _)| name == key) {
        Some((_, value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        None => default,
    }
}

pub(super) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 均分 N 段（每段 [start, end] 闭区间，末段吸收余数）
pub(super) fn split_segments(total: u64, n: usize) -> Vec<SegmentState> {
    let n = n.max(1) as u64;
    let chunk = total / n;
    let mut segments = Vec::new();
    let mut start = 0;
    for i in 0..n {
        if start >= total {
            break;
        }
        let end = if i == n - 1 {
            total - 1
        } else {
            (start + chunk).min(total - 1)
        };
        if end < start {
            break;
        }
        segments.push(SegmentState {
            start,
            end,
            done: 0,
        });
        start = end + 1;
    }
    segments
}

/// tellStatus 的 JSON 快照。`keys` 提供时只保留声明的字段（gid 恒在）。
pub(super) fn task_json(state: &TaskState, keys: Option<&[String]>) -> serde_json::Value {
    let completed = state.completed();
    let is_bt = state.kind == TaskKind::Torrent;
    // BT 是多文件结构：files 必须逐条列出（AriaNg 的「文件选择」直接绑这个数组）；
    // 元信息还没解析出来时退回单文件占位，别让客户端拿到空数组去画空气。
    let files = if is_bt && !state.bt_files.is_empty() {
        Value::Array(
            state
                .bt_files
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    json!({
                        "index": index + 1,
                        "path": display_path(&state.dir.join(&file.relative)),
                        "length": file.length,
                        "completedLength": file.completed,
                        "selected": file.selected,
                        "indexed": true,
                        "uris": [],
                    })
                })
                .collect(),
        )
    } else {
        json!([{
            "index": 1,
            "path": display_path(&state.target_path()),
            "length": state.total,
            "completedLength": completed,
            "selected": true,
            "indexed": true,
            "uris": state
                .uris
                .iter()
                .map(|u| json!({"uri": u, "status": "used"}))
                .collect::<Vec<_>>(),
        }])
    };

    let mut value = json!({
        "gid": state.gid,
        "status": state.status.as_str(),
        "totalLength": state.total.max(completed),
        "completedLength": completed,
        "uploadLength": state.upload_length,
        "bitfield": "",
        "downloadSpeed": state.speed,
        "uploadSpeed": state.upload_speed,
        "infoHash": state.info_hash,
        "numSeeders": 0,
        "seeder": state.seeder,
        "pieceLength": state.piece_length,
        "numPieces": state.num_pieces,
        "connections": state.connections,
        "errorCode": state.error_code,
        "errorMessage": state.error_message,
        "followedBy": [],
        "following": [],
        "belongsTo": "",
        "verifiedLength": if is_bt { state.bt_completed } else { 0 },
        "dir": display_path(&state.dir),
        "files": files,
    });
    // aria2 只给 BT 任务带 bittorrent 键；凭空给 HTTP 任务加会让部分客户端误判类型
    if let Some(bt) = &state.bittorrent
        && let Some(map) = value.as_object_mut()
    {
        map.insert("bittorrent".into(), bt.clone());
    }
    match keys {
        Some(keys) if !keys.is_empty() => {
            let mut filtered = serde_json::Map::new();
            filtered.insert("gid".into(), state.gid.clone().into());
            for key in keys {
                if let Some(field) = value.get(key) {
                    filtered.insert(key.clone(), field.clone());
                }
            }
            serde_json::Value::Object(filtered)
        }
        _ => value,
    }
}
