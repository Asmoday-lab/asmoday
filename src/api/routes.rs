//! 路由表：公开 / 受保护 / 大请求体 / WebDAV 四类入口与中间件叠放顺序。
//!
//! 从 `main.rs` 抽出，让启动流程只负责装配依赖与监听，路由变更有独立落点。

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{any, delete, get, post};

use crate::AppState;

/// 公开路由（无需登录）
fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(crate::status))
        .route("/api/auth/status", get(crate::api::auth::status))
        .route("/api/auth/login", post(crate::api::auth::login))
        .route("/api/auth/logout", post(crate::api::auth::logout))
        // 公开分享（令牌/口令/有效期/防盗链由处理器自行校验）
        .route("/api/public/share/{token}", get(crate::api::shares::info))
        .route(
            "/api/public/share/{token}/raw",
            get(crate::api::shares::raw),
        )
        .route(
            "/api/public/share/{token}/download",
            get(crate::api::shares::download),
        )
        // aria2 兼容 RPC（v4.9.26）：自带 token:secret 鉴权，不经 Cookie 中间件；
        // [download].enable=false 时不注册（客户端连接即 404，无引擎暴露面）
        .route("/jsonrpc", any(crate::api::aria2_rpc::handle))
        .route(
            "/api/public/share/{token}/list",
            get(crate::api::shares::list_entries),
        )
        .route(
            "/api/public/share/{token}/verify",
            post(crate::api::shares::verify),
        )
}

/// 受保护路由（/api/* 与 /proxy/* 全量拦截）
fn protected_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/config",
            get(crate::api::config::get_config).post(crate::api::config::update_config),
        )
        // 危险配置自检结果（设置页警告条，设计文档 3.5 / 9.3）
        .route("/api/config/safety", get(crate::api::config::get_safety))
        .route(
            "/api/config/raw",
            get(crate::api::config::get_config_raw).post(crate::api::config::update_config_raw),
        )
        // 上传运行时设置（数据库权威，v4.9.x）：分块大小 / 分片失败重试次数
        .route(
            "/api/settings/upload",
            get(crate::api::config::get_upload_settings)
                .put(crate::api::config::update_upload_settings),
        )
        // 下载页（v4.9.31，设计文档 3.10）：登录态直接读写任务。
        // 外部客户端仍走 /jsonrpc（token 鉴权、不经 Cookie），两条通道共用同一个管理器。
        .route(
            "/api/downloads",
            get(crate::api::downloads::snapshot).post(crate::api::downloads::add),
        )
        .route("/api/downloads/engine", get(crate::api::downloads::engine))
        .route(
            "/api/downloads/roots",
            post(crate::api::downloads::set_roots),
        )
        .route(
            "/api/downloads/secret",
            post(crate::api::downloads::rotate_secret),
        )
        .route(
            "/api/downloads/trackers",
            post(crate::api::downloads::set_trackers),
        )
        .route(
            "/api/downloads/tracker-sync",
            post(crate::api::downloads::set_tracker_sync),
        )
        .route(
            "/api/downloads/tracker-sync/update",
            post(crate::api::downloads::update_tracker_sync),
        )
        .route(
            "/api/downloads/torrents",
            post(crate::api::downloads::add_torrent),
        )
        .route(
            "/api/downloads/stopped",
            delete(crate::api::downloads::purge),
        )
        .route(
            "/api/downloads/{gid}/pause",
            post(crate::api::downloads::pause),
        )
        .route(
            "/api/downloads/{gid}/unpause",
            post(crate::api::downloads::unpause),
        )
        .route(
            "/api/downloads/{gid}",
            delete(crate::api::downloads::remove),
        )
        .route("/api/auth/me", get(crate::api::auth::me))
        .route("/api/system/health", get(crate::api::system::health))
        // 数据库热备下载（设计文档 4.1）：高敏，需近期验证过密码
        .route("/api/system/backup", post(crate::api::system::backup))
        .route(
            "/api/system/media-tools",
            get(crate::api::system::media_tools_status),
        )
        .route(
            "/api/system/cleanup/thumbnails",
            post(crate::api::system::cleanup_thumbnails),
        )
        .route(
            "/api/system/cleanup/parts",
            post(crate::api::system::cleanup_parts),
        )
        .route(
            "/api/system/cleanup/shares",
            post(crate::api::system::cleanup_shares),
        )
        .route(
            "/api/system/thumbnails/rebuild",
            post(crate::api::system::rebuild_thumbnails),
        )
        .route(
            "/api/system/thumbnails/rebuild/status",
            get(crate::api::system::rebuild_status),
        )
        .route(
            "/api/system/thumbnails/rebuild/stop",
            post(crate::api::system::rebuild_stop),
        )
        // 预生成（v4.9.11）：把最近 N 天的图片提前渲好，浏览时直接命中缓存，
        // 不再每张都从网盘读原图。与「重建」分开：重建是全量重做，预生成是补齐。
        .route(
            "/api/system/preheat-thumbnails",
            post(crate::api::system::preheat_thumbnails),
        )
        .route(
            "/api/system/preheat-thumbnails/status",
            get(crate::api::system::preheat_status),
        )
        .route(
            "/api/system/preheat-thumbnails/stop",
            post(crate::api::system::preheat_stop),
        )
        .route(
            "/api/system/test-media-tool",
            post(crate::api::system::test_media_tool),
        )
        .route(
            "/api/auth/password",
            post(crate::api::auth::change_password),
        )
        // 用户管理（v4.9.24 多用户）：AdminUser 提取器拦非管理员
        .route(
            "/api/auth/verify-password",
            post(crate::api::auth::reverify_password),
        )
        // POST 而非 GET：setup 会生成新密钥并把 is_totp_enabled 置 0（关闭 2FA），
        // 是有写副端的端点。GET 不过 Origin 校验，一次顶级导航即可被 CSRF 静默
        // 关掉受害者的 2FA；改 POST 后自动走 origin_matches_host 同源防线。
        .route("/api/auth/totp/setup", post(crate::api::auth::totp_setup))
        .route("/api/auth/totp/enable", post(crate::api::auth::totp_enable))
        .route(
            "/api/auth/totp/disable",
            post(crate::api::auth::totp_disable),
        )
        .route("/api/files/mounts", get(crate::api::files::mounts))
        .route("/api/files/roots", get(crate::api::files::roots))
        .route("/api/files/list", get(crate::api::files::list))
        // 文件变更（设计文档 6.2）：全部走「归属校验 → 只读拦截 → per-path 锁」
        .route("/api/files/mkdir", post(crate::api::files_mutate::mkdir))
        .route("/api/files/touch", post(crate::api::files_mutate::touch))
        .route(
            "/api/files/extract",
            post(crate::api::files_mutate::extract),
        )
        .route("/api/files/rename", post(crate::api::files_mutate::rename))
        .route(
            "/api/files/move",
            post(crate::api::files_mutate::move_entries),
        )
        .route(
            "/api/files/copy",
            post(crate::api::files_mutate::copy_entries),
        )
        .route(
            "/api/files/delete-token",
            post(crate::api::files_mutate::delete_token),
        )
        .route("/api/files/delete", post(crate::api::files_mutate::delete))
        .route(
            "/api/files/measure",
            post(crate::api::files_mutate::measure),
        )
        .route("/api/files/stat", get(crate::api::files_mutate::stat))
        .route("/api/files/hash", post(crate::api::files_mutate::hash))
        .route("/api/files/text", get(crate::api::files::read_text))
        .route("/api/files/thumb", get(crate::api::media::thumb))
        .route("/api/files/storage", get(crate::api::media::storage))
        .route("/api/files/archive", get(crate::api::files::archive))
        .route("/api/files/search", get(crate::api::files::search))
        .route("/api/files/subtitle", get(crate::api::files::subtitle))
        .route("/api/media/browse", get(crate::api::media::browse))
        .route("/api/media/albums", get(crate::api::media::albums))
        .route("/api/media/cover", get(crate::api::media::cover))
        .route("/api/media/progress", post(crate::api::media::progress))
        .route("/api/media/history", get(crate::api::media::history))
        .route("/api/media/favorite", post(crate::api::media::favorite))
        .route("/api/media/favorites", get(crate::api::media::favorites))
        .route("/api/media/cache", get(crate::api::media::cache_stats))
        .route(
            "/api/media/cache/clear",
            post(crate::api::media::clear_cache),
        )
        .route(
            "/api/shares",
            get(crate::api::shares::list).post(crate::api::shares::create),
        )
        .route(
            "/api/shares/{token}",
            axum::routing::delete(crate::api::shares::delete),
        )
        .route("/api/terminal/ws", get(crate::api::terminal::ws_handler))
        .route(
            "/api/terminal/sessions",
            get(crate::api::terminal::list_sessions),
        )
        .route(
            "/api/terminal/sessions/{id}",
            axum::routing::delete(crate::api::terminal::kill_session),
        )
        .route(
            "/api/tokens",
            get(crate::api::tokens::list).post(crate::api::tokens::create),
        )
        .route(
            "/api/tokens/{id}",
            axum::routing::delete(crate::api::tokens::delete),
        )
}

/// WebDAV：独立入口，用 App Token 做 Basic 认证，不走 Cookie 中间件。
///
/// 用 `nest` 而不是 `route("/dav") + route("/dav/{*rest}")`：后者在 matchit 里
/// 匹配不到 `/dav` 与 `/dav/`（catch-all 段不能为空），而客户端添加服务器时
/// 第一个请求恰恰就是打到这两个地址的 `OPTIONS` / `PROPFIND`——404 就是
/// 「在客户端里加不上」的直接原因。`nest` 保证 `/dav`、`/dav/`、`/dav/x` 全进处理器。
fn dav_routes() -> Router<AppState> {
    Router::new()
        .route("/dav/", any(crate::api::webdav::handle))
        .nest(
            "/dav",
            Router::new().fallback(any(crate::api::webdav::handle)),
        )
}

/// 大请求体路由（2026-11-04 审查）：上传 / tus 分块 / 编辑器保存 / 代理转发。
///
/// 全局默认上限收紧到 2 MiB（见 `build_router`）后，这几类是仅有的合法大 body
/// 消费者，单独挂在 `upload_limit_mb` 的上限下——登录、配置、媒体收藏这类
/// JSON 接口从此与「4 GiB 请求」绝缘。
fn big_body_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/files/raw",
            get(crate::api::files::raw)
                .put(crate::api::files::write_text)
                .delete(crate::api::files::delete),
        )
        .route(
            "/api/files/upload",
            axum::routing::put(crate::api::files::upload),
        )
        // tus 1.0.0 子集：分块上传与断点续传（设计文档 3.2.3.1）
        .route(
            "/api/files/upload/tus",
            axum::routing::post(crate::api::upload_tus::tus_init),
        )
        .route(
            "/api/files/upload/tus/{id}",
            axum::routing::head(crate::api::upload_tus::tus_head)
                .patch(crate::api::upload_tus::tus_patch)
                .delete(crate::api::upload_tus::tus_delete),
        )
        .route("/proxy/{service_id}", any(crate::api::proxy::handle_root))
        .route("/proxy/{service_id}/", any(crate::api::proxy::handle_root))
        .route(
            "/proxy/{service_id}/{*rest}",
            any(crate::api::proxy::handle_rest),
        )
}

pub(crate) async fn build_router(state: AppState) -> Router {
    // 请求体上限跟 `[media].upload_max_size_mb` 对齐（安全审查 2026-11-02）：
    // 「0 = 不限制」不再被写死的 64 MiB 卡住；未配置时维持 64 MiB。
    // 上传是流式落盘的，放大上限不会放大内存占用。
    let upload_limit_mb = state.config.read().await.media.upload_max_size_mb;
    let body_limit: usize = if upload_limit_mb == 0 {
        4 * 1024 * 1024 * 1024
    } else {
        upload_limit_mb
            .saturating_mul(1024 * 1024)
            .min(usize::MAX as u64) as usize
    };
    let protected = protected_routes().route_layer(middleware::from_fn_with_state(
        state.clone(),
        crate::api::auth::require_auth,
    ));
    // 大 body 路由同样要过鉴权，只是限额不同（安全审查 2026-11-04：
    // 全局 4 GiB 曾对未登录接口敞开——登录/配置这类接口现在被默认 2 MiB 罩住）。
    // 内层 limit 会覆盖外层：axum 的 DefaultBodyLimit 只往 extensions 插值，
    // 谁后插入谁生效，所以这里的大上限能压过下面的全局 2 MiB。
    let big_body = big_body_routes()
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::auth::require_auth,
        ))
        .layer(DefaultBodyLimit::max(body_limit));

    public_routes()
        .merge(protected)
        .merge(big_body)
        // WebDAV 自带 Basic 认证，不经 Cookie 中间件；PUT/PROPPATCH 是真大 body
        .merge(dav_routes().layer(DefaultBodyLimit::max(body_limit)))
        // 其余接口（登录 / 配置 / 媒体收藏……）的 body 都是 KB 级 JSON：
        // 2 MiB 足够宽裕，但足以让「4 GiB 打内存」这类请求在进入 handler 前被拒
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .fallback(crate::api::static_files::serve)
        // HTTP 访问日志（设计文档 3.7：独立 api_level 通道，只记方法/路径/状态码/耗时/IP）
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::access::track,
        ))
        // 默认安全响应头（设计文档 3.1.9）：放在最外层，index.html 回落也要带上
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::security::security_headers,
        ))
        // 传输层压缩（设计文档 2.4）：最外层，前端产物 / JSON / SVG 都压。
        // 必须包在路由之后、安全头之外，才能把 index.html 回落也覆盖到。
        .layer(crate::api::compress::layer())
        // panic 隔离（2026-11-04 审查）：最外层兜底，单个 handler / 中间件
        // panic 只影响当前连接（500），不再随 panic=unwind 波及进程。
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(
            |_: Box<dyn std::any::Any + Send>| {
                crate::api::error::detail(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error, check server logs",
                )
            },
        ))
        .with_state(state)
}
