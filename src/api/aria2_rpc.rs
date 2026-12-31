//! aria2 兼容 JSON-RPC 端点（v4.9.26，设计文档 3.10）。
//!
//! `POST /jsonrpc`（JSON-RPC 2.0，支持批量数组）、`GET /jsonrpc?method=…&params=…`
//! 与 `WS /jsonrpc`（双向：请求 + `aria2.on*` 通知推送）。
//!
//! 鉴权：每个请求的 `params` 第一项必须是 `token:<rpc_secret>`——密钥存在数据库
//! （`settings`，v4.9.36），前端下载页可查看与刷新；进程内是可变值，
//! 刷新后旧密钥下一次请求即失效。校验失败统一返回 aria2 语义的
//! `{"code":1,"message":"Unauthorized"}`。
//!
//! WS 连接建立时拿不到密钥（AriaNg 的 WS URL 不带 token，密钥放在每条请求的
//! `params[0]`），因此握手不拒绝匿名连接，但**未通过鉴权的连接收不到任何
//! `aria2.on*` 通知**——必须先发来一条携带有效 token 的请求帧，才开始订阅推送；
//! 刷新密钥后旧连接的推送立即停止；未鉴权连接 60 秒宽限期后断开，全局并发上限 64。
//!
//! 兼容面刻意收窄并**诚实声明**：`getVersion.enabledFeatures` 不含
//! BitTorrent / Metalink / FTP，客户端会自动隐藏对应 UI，不留假入口。

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::AppState;
use crate::core::download::{RpcError, WindowList};

/// 方法清单（system.listMethods；通知另列）
const METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.addTorrent",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.unpause",
    "aria2.tellStatus",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.getOption",
    "aria2.changeOption",
    "aria2.getGlobalOption",
    "aria2.changeGlobalOption",
    "aria2.getGlobalStat",
    "aria2.purgeDownloadResult",
    "aria2.removeDownloadResult",
    "aria2.getFiles",
    "aria2.getPeers",
    "aria2.getServers",
    "aria2.getUris",
    "aria2.changeUri",
    "aria2.saveSession",
    "aria2.getVersion",
    "aria2.getSessionInfo",
    "aria2.shutdown",
    "aria2.forceShutdown",
    "system.multicall",
    "system.listMethods",
    "system.listNotifications",
];

const NOTIFICATIONS: &[&str] = &[
    "aria2.onDownloadStart",
    "aria2.onDownloadPause",
    "aria2.onDownloadStop",
    "aria2.onDownloadComplete",
    "aria2.onDownloadError",
    "aria2.onBtDownloadComplete",
];

/// 统一入口（`any("/jsonrpc")`）：WS 升级 / GET 参数式 / POST JSON-RPC。
/// `[download].enable=false` 时整个端点 404（无引擎暴露面）。
pub async fn handle(State(state): State<AppState>, request: Request) -> Response {
    if !state.downloads.enabled() {
        return plain_error(StatusCode::NOT_FOUND, "download engine is disabled");
    }
    let is_ws = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws {
        return websocket(state, request).await;
    }
    match *request.method() {
        axum::http::Method::GET => get_call(&state, request).await,
        axum::http::Method::POST => post_call(&state, request).await,
        _ => plain_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

// ---------------------------------------------------------------------------
// HTTP 入口
// ---------------------------------------------------------------------------

async fn post_call(state: &AppState, request: Request) -> Response {
    let body = match axum::body::to_bytes(
        request.into_body(),
        4 * 1024 * 1024, // RPC 请求都是 KB 级；4 MiB 覆盖极端批量
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(_) => return plain_error(StatusCode::PAYLOAD_TOO_LARGE, "body too large"),
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => return rpc_fault_json_response(Value::Null, 2, format!("parse error: {err}")),
    };
    let response = dispatch_value(state, parsed).await;
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&response).unwrap_or_else(|_| "{}".into()),
    )
        .into_response()
}

async fn get_call(state: &AppState, request: Request) -> Response {
    // aria2 的 GET 形态：?method=aria2.tellActive&params=(percent-encoded JSON array)
    let query = request.uri().query().unwrap_or_default();
    let mut method = None;
    let mut params = Vec::<Value>::new();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "method" => method = Some(percent_decode(value)),
            "params" => {
                params = serde_json::from_str(&percent_decode(value)).unwrap_or_default();
            }
            _ => {}
        }
    }
    let Some(method) = method else {
        return plain_error(StatusCode::BAD_REQUEST, "missing method");
    };
    let id = Value::String("get".into());
    let response = call(state, &method, params, &id).await;
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&response).unwrap_or_else(|_| "{}".into()),
    )
        .into_response()
}

fn plain_error(status: StatusCode, message: &str) -> Response {
    (status, message.to_string()).into_response()
}

// ---------------------------------------------------------------------------
// WebSocket：请求 + 通知推送
// ---------------------------------------------------------------------------

/// 并发 WS 连接上限：aria2 客户端通常只开 1~2 条；上限用于防止匿名连接
/// 把文件描述符与内存堆满。
const MAX_WS_CONNECTIONS: usize = 64;

/// 未鉴权连接的宽限期：合法客户端连上后立刻会发首条带 token 的请求，
/// 60 秒还没鉴权的一律断开，避免匿名长连接占住名额。
const WS_AUTH_GRACE: Duration = Duration::from_secs(60);

static WS_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

/// 连接槽位守卫：Drop 时归还计数，异常断开也不会泄漏名额。
struct WsConnectionGuard;

impl WsConnectionGuard {
    fn acquire() -> Option<Self> {
        WS_CONNECTIONS
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                (current < MAX_WS_CONNECTIONS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        WS_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn websocket(state: AppState, request: Request) -> Response {
    let Some(guard) = WsConnectionGuard::acquire() else {
        return plain_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many websocket connections",
        );
    };
    let (mut parts, _body) = request.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade,
        Err(_) => return plain_error(StatusCode::BAD_REQUEST, "expected websocket upgrade"),
    };
    upgrade.on_upgrade(move |socket| async move {
        let _guard = guard;
        ws_loop(state, socket).await;
    })
}

async fn ws_loop(state: AppState, mut socket: WebSocket) {
    let mut events = state.downloads.subscribe();
    // 通知订阅与鉴权绑定：握手阶段拿不到密钥，只有发出过一条携带有效 token 的
    // 请求帧之后才开始推送 aria2.on* 通知；未鉴权连接只会收到请求的响应。
    // 同时记下认证时的密钥，管理员刷新密钥后旧连接的通知立即停止。
    let mut authorized_secret: Option<String> = None;
    let auth_deadline = tokio::time::Instant::now() + WS_AUTH_GRACE;
    loop {
        tokio::select! {
            // 任务事件 → aria2.on* 通知
            notification = events.recv() => {
                match notification {
                    Ok((gid, event)) => {
                        let still_authorized = authorized_secret
                            .as_deref()
                            .is_some_and(|secret| secret == state.downloads.secret());
                        if !still_authorized {
                            continue;
                        }
                        let payload = json!({
                            "jsonrpc": "2.0",
                            "method": event.method(),
                            "params": [gid],
                        });
                        if socket
                            .send(Message::Text(payload.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            // 客户端请求（与 POST 同一套分派）
            frame = socket.recv() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        let parsed: Value = match serde_json::from_str(&text) {
                            Ok(value) => value,
                            Err(err) => {
                                let fault = rpc_fault_json(Value::Null, 2, format!("parse error: {err}"));
                                if socket.send(Message::Text(fault.to_string().into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        };
                        // 分派会消费 parsed，先判定本帧是否携带有效 token
                        let authenticated = frame_authorized(&state, &parsed);
                        let response = dispatch_value(&state, parsed).await;
                        if authenticated {
                            authorized_secret = Some(state.downloads.secret());
                        }
                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {} // 二进制帧不是本协议的一部分
                    Some(Err(_)) => break,
                }
            }
            // 未鉴权连接超过宽限期直接断开（鉴权后本分支禁用）
            _ = tokio::time::sleep_until(auth_deadline), if authorized_secret.is_none() => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC 分派
// ---------------------------------------------------------------------------

/// 顶层分派：单个请求 / 批量数组
async fn dispatch_value(state: &AppState, value: Value) -> Value {
    match value {
        Value::Array(batch) => {
            let results = futures_util::future::join_all(
                batch.into_iter().map(|item| dispatch_single(state, item)),
            )
            .await;
            Value::Array(results)
        }
        single => dispatch_single(state, single).await,
    }
}

async fn dispatch_single(state: &AppState, request: Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let params = request
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    call(state, &method, params, &id).await
}

/// 单方法调用 → JSON-RPC 响应
async fn call(state: &AppState, method: &str, params: Vec<Value>, id: &Value) -> Value {
    // 鉴权：aria2 的 token 有两种摆放方式，都得认（v4.9.58）。
    //   (1) 普通方法 / 手写 multicall：params[0] = "token:<secret>"；
    //   (2) AriaNg（Aria2 Explorer 内置的就是它）的 system.multicall：外层
    //       params[0] 是**方法数组**，token 放在每个子调用各自的 params[0]。
    //       这时要求每个子调用都带有效 token，杜绝「无凭证批量调用」。
    // 只认外层 token 会让整个任务列表查询返回 Unauthorized —— 而左侧计数
    // 来自独立的 getGlobalStat（它带 token），于是表现为「有数量、没列表」。
    let outer_token = params.first().and_then(Value::as_str);
    let authorized = match authorized_tokens(method, &params) {
        Some(tokens) => tokens
            .iter()
            .all(|token| state.downloads.secret_matches(token)),
        None => false,
    };
    if !authorized {
        return rpc_fault_json(id.clone(), 1, "Unauthorized".to_string());
    }
    // 外层带 token 时剥掉它；AriaNg 形态外层是方法数组，整体留给 multicall 处理
    let args: &[Value] = if outer_token.is_some() {
        &params[1..]
    } else {
        &params[..]
    };
    match run_method(state, method, args).await {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(err) => rpc_fault_json(id.clone(), err.code, err.message),
    }
}

fn rpc_fault_json(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

/// 请求体都没解析出来时的 fault 响应（id = null）
fn rpc_fault_json_response(id: Value, code: i64, message: String) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&rpc_fault_json(id, code, message)).unwrap_or_else(|_| "{}".into()),
    )
        .into_response()
}

async fn run_method(state: &AppState, method: &str, args: &[Value]) -> Result<Value, RpcError> {
    let manager = &state.downloads;
    match method {
        // -- 任务创建 -------------------------------------------------------
        "aria2.addUri" => {
            let uris = string_list(
                args.first()
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::new(2, "uris is required"))?,
            );
            let options = args.get(1).cloned().unwrap_or(Value::Null);
            let dir = option_str(&options, "dir");
            let out = option_str(&options, "out");
            let user_agent = option_str(&options, "user-agent");
            // `referer` 是独立选项（Aria2 Explorer 就发这个键，不往 header 里塞）；
            // 连接数两种写法都收：`max-connection-per-server` 与 `split`
            let referer = option_str(&options, "referer");
            let segments = option_str(&options, "max-connection-per-server")
                .or_else(|| option_str(&options, "split"))
                .and_then(|v| v.parse::<usize>().ok());
            let headers = option_header_list(&options);
            // aria2 的文件名策略开关（默认 allow-overwrite=false / auto-file-renaming=true）
            let flags = option_flags(&options);
            let pause = option_bool(&options, "pause");
            // magnet 走 BT 分支时把 select-file 一起带过去（0 基）
            let only_files = option_select_files(&options);
            if let Some(first) = uris.first()
                && (first.starts_with("magnet:") || is_bare_info_hash(first))
            {
                let gid = manager
                    .add_torrent(
                        crate::core::bt::TorrentSource::Magnet(first.clone()),
                        dir,
                        out,
                        only_files,
                        pause,
                    )
                    .await?;
                return Ok(Value::String(gid));
            }
            let gid = manager
                .add_uri(
                    uris,
                    crate::core::download::UriOptions {
                        dir,
                        out,
                        user_agent,
                        referer,
                        headers,
                        segments,
                        extra: flags,
                    },
                )
                .await?;
            // aria2 的 `pause=true`：加进列表但不起跑（AriaNg / Aria2 Explorer 的
            // 「添加后暂停」都走这个键，忽略它就会「点了暂停还是立刻开始下」）
            if pause {
                manager.pause(&gid).await?;
            }
            Ok(Value::String(gid))
        }
        "aria2.addTorrent" => {
            // aria2: addTorrent(token, base64(.torrent), uris?, options?)
            let encoded = args
                .first()
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(2, "torrent (base64) is required"))?;
            let bytes = data_encoding::BASE64
                .decode(encoded.trim().as_bytes())
                .map_err(|err| RpcError::new(2, format!("invalid base64 torrent: {err}")))?;
            let options = args.get(2).cloned().unwrap_or(Value::Null);
            let dir = option_str(&options, "dir");
            let out = option_str(&options, "out");
            let only_files = option_select_files(&options);
            let gid = manager
                .add_torrent(
                    crate::core::bt::TorrentSource::Bytes(bytes),
                    dir,
                    out,
                    only_files,
                    false,
                )
                .await?;
            Ok(Value::String(gid))
        }

        // -- 任务控制 -------------------------------------------------------
        "aria2.remove" | "aria2.forceRemove" => {
            let gid = arg_str(args, 0, "gid")?;
            manager.remove(&gid).await.map(Value::String)
        }
        "aria2.pause" => {
            let gid = arg_str(args, 0, "gid")?;
            manager.pause(&gid).await.map(Value::String)
        }
        "aria2.forcePause" => {
            let gid = arg_str(args, 0, "gid")?;
            // force 语义：不可暂停的状态不报错
            match manager.pause(&gid).await {
                Ok(gid) => Ok(Value::String(gid)),
                Err(_) => Ok(Value::String(gid)),
            }
        }
        "aria2.unpause" => {
            let gid = arg_str(args, 0, "gid")?;
            manager.unpause(&gid).await.map(Value::String)
        }

        // -- 查询 -----------------------------------------------------------
        "aria2.tellStatus" => {
            let gid = arg_str(args, 0, "gid")?;
            let keys = args.get(1).and_then(Value::as_array).map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            });
            manager
                .status_with_keys(&gid, keys.as_deref())
                .await
                .ok_or_else(|| unknown_gid(&gid))
        }
        "aria2.tellActive" => {
            let keys = args_key_filter(args);
            let list = manager.tell_active().await;
            Ok(filter_keys(list, keys))
        }
        "aria2.tellWaiting" => {
            let offset = arg_i64(args, 0)?;
            let num = arg_usize(args, 1)?;
            let keys = args_key_filter(args.get(2..).unwrap_or(&[]));
            let list = manager.window(WindowList::Waiting, offset, num).await;
            Ok(filter_keys(list, keys))
        }
        "aria2.tellStopped" => {
            // AriaNg 默认就发 offset=-1（取最近 num 条、结果倒序）；
            // 只收无符号整数会让整个「已完成 / 已停止」页永远空白。
            let offset = arg_i64(args, 0)?;
            let num = arg_usize(args, 1)?;
            let keys = args_key_filter(args.get(2..).unwrap_or(&[]));
            let list = manager.window(WindowList::Stopped, offset, num).await;
            Ok(filter_keys(list, keys))
        }
        "aria2.getGlobalStat" => Ok(manager.global_stat().await),

        // -- 文件 / 连接信息（AriaNg 的文件页与连接页） ---------------------
        "aria2.getFiles" => {
            let gid = arg_str(args, 0, "gid")?;
            let status = manager
                .status_with_keys(&gid, Some(&["files".to_string()]))
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            Ok(status.get("files").cloned().unwrap_or_else(|| json!([])))
        }
        "aria2.getUris" => {
            let gid = arg_str(args, 0, "gid")?;
            let status = manager
                .status_with_keys(&gid, Some(&["files".to_string()]))
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            let uris = status
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
                .and_then(|file| file.get("uris"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            Ok(uris)
        }
        "aria2.getPeers" => {
            // librqbit 不暴露 peer 明细列表；返回空数组比伪造地址诚实，
            // 客户端（AriaNg 的连接页）显示「无连接」而不是报错。
            let gid = arg_str(args, 0, "gid")?;
            manager
                .status_with_keys(&gid, Some(&["gid".to_string()]))
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            Ok(json!([]))
        }
        "aria2.getServers" => {
            let gid = arg_str(args, 0, "gid")?;
            let status = manager
                .status_with_keys(&gid, Some(&["files".to_string()]))
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            let uris = status
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
                .and_then(|file| file.get("uris"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let servers: Vec<Value> = uris
                .iter()
                .filter_map(|entry| entry.get("uri").and_then(Value::as_str))
                .map(|uri| {
                    json!({
                        "uri": uri,
                        "currentUri": uri,
                        "downloadSpeed": "0",
                    })
                })
                .collect();
            if servers.is_empty() {
                Ok(json!([]))
            } else {
                Ok(json!([{"index": "1", "servers": servers}]))
            }
        }
        "aria2.changeUri" => {
            // 不改地址：返回 OK，避免客户端把「不支持」当成失败反复重试
            let gid = arg_str(args, 0, "gid")?;
            manager
                .status_with_keys(&gid, Some(&["gid".to_string()]))
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            Ok(Value::Array(vec![]))
        }
        "aria2.saveSession" => Ok(Value::String("OK".into())),

        // -- 选项 -----------------------------------------------------------
        "aria2.getOption" => {
            let gid = arg_str(args, 0, "gid")?;
            manager
                .option_of(&gid)
                .await
                .ok_or_else(|| unknown_gid(&gid))
        }
        "aria2.changeOption" => {
            let gid = arg_str(args, 0, "gid")?;
            let options = args.get(1).cloned().unwrap_or(Value::Null);
            manager
                .change_option(&gid, &options)
                .await
                .ok_or_else(|| unknown_gid(&gid))?;
            Ok(Value::String("OK".into()))
        }
        "aria2.getGlobalOption" => Ok(manager.global_options()),
        "aria2.changeGlobalOption" => {
            // 只兑现真正支持的那一个键：`bt-tracker`（v4.9.39）。
            // 其余键保持 aria2 的 OK 语义（客户端会据此判定「已保存」），
            // 但逐条 WARN —— 假装成功比报错更难排查。
            let options = args.first().cloned().unwrap_or(Value::Null);
            if let Some(list) = option_str(&options, "bt-tracker") {
                let update = crate::api::downloads::save_manual_trackers(state, &[list])
                    .map_err(|e| RpcError::new(1, format!("persist trackers failed: {e}")))?;
                for rejected in &update.rejected {
                    crate::log_warn!("bt-tracker: dropped {rejected}");
                }
                crate::log_info!(
                    "bt-tracker updated over RPC ({} manual entries, {} effective, applies to new torrents)",
                    update.trackers.len(),
                    state.downloads.trackers().len()
                );
            }
            if let Some(map) = options.as_object() {
                let ignored: Vec<&str> = map
                    .keys()
                    .map(String::as_str)
                    .filter(|key| *key != "bt-tracker")
                    .collect();
                if !ignored.is_empty() {
                    crate::log_warn!(
                        "changeGlobalOption ignored unsupported keys: {}",
                        ignored.join(", ")
                    );
                }
            }
            Ok(Value::String("OK".into()))
        }

        // -- 结果维护 -------------------------------------------------------
        "aria2.purgeDownloadResult" => {
            manager.purge().await;
            Ok(Value::String("OK".into()))
        }
        "aria2.removeDownloadResult" => {
            let gid = arg_str(args, 0, "gid")?;
            manager.remove_result(&gid).await?;
            Ok(Value::String("OK".into()))
        }

        // -- 元信息 ---------------------------------------------------------
        "aria2.getVersion" => {
            let mut features = vec![
                "Asmoday",
                "Async DNS",
                "GZip",
                "HTTPS",
                "Message Digest",
                "Multi-Connection",
                "Resumable",
            ];
            // 只有真起来了 BT 会话才声明：客户端据此显示/隐藏 magnet 与种子入口
            if manager.bt_enabled() {
                features.push("BitTorrent");
            }
            Ok(json!({
                // 对外报告 aria2 稳定版语义版本；能力差异由 enabledFeatures 声明
                "version": "1.37.0",
                "enabledFeatures": features,
            }))
        }
        "aria2.getSessionInfo" => Ok(json!({"sessionId": session_id()})),
        "aria2.shutdown" | "aria2.forceShutdown" => {
            // 引擎不随 RPC 关停进程——下载任务无损，进程管理走系统服务
            Ok(Value::String("OK".into()))
        }

        "system.multicall" => {
            let calls = args
                .first()
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::new(2, "multicall expects an array"))?;
            let mut results = Vec::with_capacity(calls.len());
            for call_item in calls {
                let name = call_item
                    .get("methodName")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut call_params = call_item
                    .get("params")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                // 内层 token 两种形态都要吃：手写客户端把它留在外层（内层干净），
                // AriaNg 则把 token 塞进每个子调用的 params[0]（外层没有）。
                // 不剥掉的话 tellStopped 会把 "token:xxx" 当成 offset 解析而失败。
                strip_nested_token(&mut call_params);
                let outcome = match Box::pin(run_method(state, &name, &call_params)).await {
                    Ok(result) => json!([result]),
                    Err(err) => json!({
                        "faultCode": err.code,
                        "faultString": err.message,
                    }),
                };
                results.push(outcome);
            }
            Ok(Value::Array(results))
        }
        "system.listMethods" => Ok(Value::Array(METHODS.iter().map(|m| json!(m)).collect())),
        "system.listNotifications" => Ok(Value::Array(
            NOTIFICATIONS.iter().map(|m| json!(m)).collect(),
        )),

        other => Err(RpcError::new(2, format!("method {other} is not available"))),
    }
}

fn unknown_gid(gid: &str) -> RpcError {
    RpcError::new(2, format!("Cannot get download information: GID {gid}"))
}

// ---------------------------------------------------------------------------
// 参数解析小工具
// ---------------------------------------------------------------------------

/// 一条请求携带的 token 候选（外层 `params[0]` 优先；AriaNg 的 `system.multicall`
/// 把 token 放在每个子调用的 `params[0]`）。`None` 表示请求里没有可校验的 token。
/// `call` 与 WS 通知鉴权共用这一份判定，避免两处口径漂移。
fn authorized_tokens<'a>(method: &str, params: &'a [Value]) -> Option<Vec<&'a str>> {
    if let Some(token) = params.first().and_then(Value::as_str) {
        return Some(vec![token]);
    }
    if method == "system.multicall" {
        return params
            .first()
            .and_then(Value::as_array)
            .and_then(|calls| nested_tokens(calls));
    }
    None
}

/// 一帧 WebSocket 请求（单个请求或批量数组）里是否至少有一条携带有效 token 的
/// 请求。只有通过这条判定的连接才会开启 `aria2.on*` 通知推送。
fn frame_authorized(state: &AppState, value: &Value) -> bool {
    match value {
        Value::Array(batch) => batch.iter().any(|item| request_authorized(state, item)),
        single => request_authorized(state, single),
    }
}

fn request_authorized(state: &AppState, request: &Value) -> bool {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = request
        .get("params")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    match authorized_tokens(method, params) {
        Some(tokens) => tokens
            .iter()
            .all(|token| state.downloads.secret_matches(token)),
        None => false,
    }
}

/// AriaNg 形态的 multicall：token 在每个子调用的 params[0]。
/// 只有「非空且每个子调用都有字符串首项」才算形态合法；token 本身是否有效
/// 由调用方逐个交给 `secret_matches` 校验。
fn nested_tokens(calls: &[Value]) -> Option<Vec<&str>> {
    if calls.is_empty() {
        return None;
    }
    calls
        .iter()
        .map(|item| {
            item.get("params")
                .and_then(Value::as_array)
                .and_then(|nested| nested.first())
                .and_then(Value::as_str)
        })
        .collect()
}

/// 子调用的首项若是 `token:...` 就剥掉——外层已鉴过权，剩给子方法的才是
/// gid / offset。不是 token 的首项（例如 tellStatus 的 gid）必须原样保留。
fn strip_nested_token(params: &mut Vec<Value>) {
    if params
        .first()
        .and_then(Value::as_str)
        .is_some_and(|value| value.starts_with("token:"))
    {
        params.remove(0);
    }
}

fn arg_str(args: &[Value], index: usize, name: &str) -> Result<String, RpcError> {
    args.get(index)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError::new(2, format!("{name} is required")))
}

fn arg_usize(args: &[Value], index: usize) -> Result<usize, RpcError> {
    args.get(index)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .ok_or_else(|| RpcError::new(2, "expected a non-negative integer"))
}

/// tellWaiting / tellStopped 的 offset 允许负数（aria2 语义：-1 指队尾）。
/// 参数可能是 JSON 正整数或负整数，serde_json 的 `as_i64` 两种都能收。
fn arg_i64(args: &[Value], index: usize) -> Result<i64, RpcError> {
    args.get(index)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::new(2, "expected an integer offset"))
}

/// tellActive(secret, keys?) 的 keys 在第 1 位
fn args_key_filter(args: &[Value]) -> Option<Vec<String>> {
    args.first().and_then(Value::as_array).map(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

fn filter_keys(list: Vec<Value>, keys: Option<Vec<String>>) -> Value {
    let Some(keys) = keys.filter(|k| !k.is_empty()) else {
        return Value::Array(list);
    };
    Value::Array(
        list.into_iter()
            .map(|item| {
                let mut filtered = serde_json::Map::new();
                if let Some(gid) = item.get("gid") {
                    filtered.insert("gid".into(), gid.clone());
                }
                for key in &keys {
                    if let Some(field) = item.get(key) {
                        filtered.insert(key.clone(), field.clone());
                    }
                }
                Value::Object(filtered)
            })
            .collect(),
    )
}

fn string_list(list: &[Value]) -> Vec<String> {
    list.iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn option_str(options: &Value, key: &str) -> Option<String> {
    options.get(key).and_then(Value::as_str).map(str::to_string)
}

/// 裸 info hash（40 位十六进制）：aria2 的 addUri 也接受这种写法
fn is_bare_info_hash(uri: &str) -> bool {
    uri.len() == 40 && uri.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `select-file` 选项："1,3-5" → `[0, 2, 3, 4]`
///
/// aria2 用 1 基下标，librqbit 的 `only_files` 用 0 基。非法片段直接跳过
/// （aria2 自身对这个选项也是宽松解析），整串解析不出东西时返回 None
/// 表示「全选」，而不是空集 —— 空集会一个文件都不下。
fn option_select_files(options: &Value) -> Option<Vec<usize>> {
    let raw = options.get("select-file").and_then(Value::as_str)?;
    let mut files = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((start, end)) => {
                let (Ok(start), Ok(end)) =
                    (start.trim().parse::<usize>(), end.trim().parse::<usize>())
                else {
                    continue;
                };
                if start == 0 || end < start {
                    continue;
                }
                // end 来自客户端字符串，可被填成 usize::MAX；不设上限时
                // `start..=end` 会尝试 push 约 2^64 个元素，单请求 OOM 打挂进程。
                // 种子文件数远超 10 万的场景不现实，超限直接跳过这一段。
                const MAX_SELECT_RANGE: usize = 100_000;
                if end.saturating_sub(start).saturating_add(1) > MAX_SELECT_RANGE {
                    continue;
                }
                for index in start..=end {
                    files.push(index - 1);
                }
            }
            None => {
                if let Ok(index) = part.parse::<usize>()
                    && index > 0
                {
                    files.push(index - 1);
                }
            }
        }
    }
    if files.is_empty() { None } else { Some(files) }
}

/// `header` 选项：["Name: value", ...] → (name, value) 列表
fn option_header_list(options: &Value) -> Vec<(String, String)> {
    options
        .get("header")
        .and_then(crate::core::download::parse_header_option)
        .unwrap_or_default()
}

/// 布尔型选项：aria2 的 RPC 客户端两种写法都有（`true` 与 `"true"`）
/// aria2 的文件名策略开关：`allow-overwrite` / `auto-file-renaming`。
/// 字符串、JSON 布尔、数字三种写法都收，统一存成文本，引擎按 bool 解析，
/// `getOption` 也能原样回显（aria2 的 getOption 会回显这两个键）。
fn option_flags(options: &Value) -> Vec<(String, String)> {
    [
        "allow-overwrite",
        "auto-file-renaming",
        "content-disposition-default-utf8",
    ]
    .iter()
    .filter_map(|key| {
        let text = match options.get(*key)? {
            Value::String(text) => text.clone(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            _ => return None,
        };
        Some(((*key).to_string(), text))
    })
    .collect()
}

fn option_bool(options: &Value, key: &str) -> bool {
    match options.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(text.trim(), "true" | "1" | "yes"),
        _ => false,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // '+' 在 query 串里是空格（aria2 客户端按 URL 编码发送）
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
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

/// 会话标识（aria2.getSessionInfo 的 sessionId）：进程启动即固定
fn session_id() -> String {
    use std::sync::OnceLock;
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| format!("{:016x}", rand::random::<u64>()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_file_parses_ranges() {
        // 1 基输入 → 0 基输出；区间闭合
        assert_eq!(
            option_select_files(&json!({"select-file": "1,3-5"})),
            Some(vec![0, 2, 3, 4])
        );
        assert_eq!(
            option_select_files(&json!({"select-file": "2"})),
            Some(vec![1])
        );
        // 非法片段跳过；整串无效 = None（全选，不是空集）
        assert_eq!(option_select_files(&json!({"select-file": "0,x,3-"})), None);
        assert_eq!(option_select_files(&json!({"select-file": ""})), None);
        assert_eq!(option_select_files(&json!({})), None);
    }

    #[test]
    fn bare_info_hash_detection() {
        assert!(is_bare_info_hash(
            "cab507494d02ebb1178b38f2e9d7be299c86b862"
        ));
        assert!(!is_bare_info_hash("magnet:?xt=urn:btih:abc"));
        assert!(!is_bare_info_hash(
            "cab507494d02ebb1178b38f2e9d7be299c86b86"
        ));
    }

    /// AriaNg 的 multicall：token 在内层、offset 是 -1（v4.9.58）。
    /// 这两点任一处理错，插件就只剩左侧计数、右侧列表全空。
    #[test]
    fn nested_multicall_tokens_and_negative_offset() {
        let calls = vec![
            json!({"methodName": "aria2.tellActive", "params": ["token:s1", ["gid"]]}),
            json!({"methodName": "aria2.tellStopped", "params": ["token:s1", -1, 1000]}),
        ];
        assert_eq!(nested_tokens(&calls), Some(vec!["token:s1", "token:s1"]));
        assert_eq!(nested_tokens(&[]), None);
        // 缺 token 的子调用不能让整批「无凭证」放行
        assert_eq!(
            nested_tokens(&[json!({"methodName": "system.listMethods", "params": []})]),
            None
        );

        let mut params = vec![json!("token:s1"), json!(-1), json!(1000)];
        strip_nested_token(&mut params);
        assert_eq!(params, vec![json!(-1), json!(1000)]);
        // 普通 gid 不是 token，不能被误剥
        let mut gid_first = vec![json!("2089b05ecca3d829")];
        strip_nested_token(&mut gid_first);
        assert_eq!(gid_first, vec![json!("2089b05ecca3d829")]);

        assert_eq!(arg_i64(&[json!(-1), json!(1000)], 0).unwrap(), -1);
        assert_eq!(arg_i64(&[json!(0), json!(1000)], 0).unwrap(), 0);
        assert!(arg_i64(&[json!("token:s1")], 0).is_err());
    }

    /// WS 通知鉴权与 `call` 共用 `authorized_tokens`：外层 token 与 AriaNg 的
    /// 内层 multicall token 都要认；缺 token 的请求不给出候选。
    #[test]
    fn authorized_tokens_cover_outer_and_multicall() {
        let outer = [json!("token:s1")];
        assert_eq!(
            authorized_tokens("aria2.tellActive", &outer),
            Some(vec!["token:s1"])
        );
        let gid_only = [json!(["gid"])];
        assert_eq!(authorized_tokens("aria2.tellActive", &gid_only), None);
        assert_eq!(authorized_tokens("aria2.tellActive", &[]), None);

        let calls = [
            json!({"methodName": "aria2.tellActive", "params": ["token:s1"]}),
            json!({"methodName": "aria2.tellStopped", "params": ["token:s1", -1, 1000]}),
        ];
        assert_eq!(
            authorized_tokens("system.multicall", &[json!(calls)]),
            Some(vec!["token:s1", "token:s1"])
        );

        // 任一子调用缺 token：整批不算已鉴权
        let mixed = [
            json!({"methodName": "aria2.tellActive", "params": ["token:s1"]}),
            json!({"methodName": "system.listMethods", "params": []}),
        ];
        assert_eq!(authorized_tokens("system.multicall", &[json!(mixed)]), None);
        // 只有 multicall 形态才看内层，普通方法不会把方法数组当 token
        let nested = [json!([{"methodName": "aria2.tellActive"}])];
        assert_eq!(authorized_tokens("aria2.tellActive", &nested), None);
    }
}
