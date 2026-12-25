//! 配置管理接口（设计文档 6.2）。
//!
//! - `GET  /api/config`：返回解析后的 JSON 配置
//! - `POST /api/config`：接收 JSON，校验后序列化为 TOML 落盘，并热更新内存中的配置

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::auth::AdminUser;
use crate::AppState;
use crate::core::config::Config;
use crate::core::upload_settings::UploadSettings;

/// GET /api/config
pub async fn get_config(State(state): State<AppState>, _admin: AdminUser) -> Json<Config> {
    let config = state.config.read().await;
    Json(config.clone())
}

/// GET /api/config/safety：危险配置自检结果（设置页警告条，设计文档 3.5 / 9.3）
pub async fn get_safety(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Json<serde_json::Value> {
    let config = state.config.read().await;
    Json(serde_json::json!({ "issues": config.safety_issues() }))
}

/// POST /api/config
pub async fn update_config(
    State(state): State<AppState>,
    _admin: AdminUser,
    payload: Result<Json<Config>, JsonRejection>,
) -> Response {
    let Json(incoming) = match payload {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("请求体不是合法的配置 JSON：{}", rejection.body_text()),
            );
        }
    };

    if let Err(message) = incoming.validate() {
        return error(StatusCode::BAD_REQUEST, message);
    }

    if let Err(message) = incoming.save_to(&state.config_path).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }

    // 落盘成功后再切换内存态，避免保存失败却已生效。
    // v4.9.6：副作用（缩略图策略 / 日志分级 / 挂载点变更）必须在这里也走一遍 ——
    // 以前只有文件热重载做了这件事，从设置页改挂载点等于什么都没发生。
    let previous = state.config.read().await.clone();
    let mut incoming = incoming;
    crate::core::config::apply_side_effects(&state, &previous, &mut incoming);
    {
        let mut guard = state.config.write().await;
        *guard = incoming.clone();
    }
    if let Err(message) =
        crate::core::config::apply_bt_runtime(&state, &previous, &incoming).await
    {
        return error(
            StatusCode::BAD_REQUEST,
            format!("配置已保存，但 BT 会话热更新失败：{message}"),
        );
    }

    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "config_path": state.config_path.display().to_string(),
        })),
    )
        .into_response()
}

/// GET /api/settings/upload：上传运行时设置（分块大小 / 失败重试次数）。
///
/// 值以数据库为准（`settings.upload_settings`），不在 config.toml 里热改。
pub async fn get_upload_settings(
    State(state): State<AppState>,
    _admin: AdminUser,
) -> Json<UploadSettings> {
    Json(*state.upload.read().await)
}

/// PUT /api/settings/upload：修改上传设置，先落库再换内存快照。
pub async fn update_upload_settings(
    State(state): State<AppState>,
    _admin: AdminUser,
    payload: Result<Json<UploadSettings>, JsonRejection>,
) -> Response {
    let Json(incoming) = match payload {
        Ok(value) => value,
        Err(rejection) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("请求体不是合法的上传设置 JSON：{}", rejection.body_text()),
            );
        }
    };
    if let Err(message) = incoming.validate() {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) = crate::core::upload_settings::save(state.auth.as_ref(), &incoming) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("保存上传设置失败：{message}"),
        );
    }
    *state.upload.write().await = incoming;
    Json(json!({
        "status": "ok",
        "chunk_size_mb": incoming.chunk_size_mb,
        "retry_count": incoming.retry_count,
    }))
    .into_response()
}

/// 细节型错误（4xx 参数类）
fn error(status: StatusCode, message: impl Into<String>) -> Response {
    crate::api::error::detail(status, message)
}

/// 带错误码的错误（设计文档 3.8.2）
fn error_code(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    crate::api::error::api_error(status, code, message)
}

/// GET /api/config/raw：返回 config.toml 原文（源码模式）
pub async fn get_config_raw(State(state): State<AppState>, _admin: AdminUser) -> Response {
    match tokio::fs::read_to_string(&state.config_path).await {
        Ok(text) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        Err(err) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("读取配置文件失败：{err}"),
        ),
    }
}

/// POST /api/config/raw：接收 TOML 原文，校验后原子写入并热更新
pub async fn update_config_raw(
    State(state): State<AppState>,
    _admin: AdminUser,
    body: String,
) -> Response {
    let parsed: Config = match toml::from_str(&body) {
        Ok(config) => config,
        Err(err) => {
            return error_code(
                StatusCode::BAD_REQUEST,
                "CONFIG_PARSE",
                format!("TOML syntax error: {err}"),
            );
        }
    };

    if let Err(message) = parsed.validate() {
        return error(StatusCode::BAD_REQUEST, message);
    }

    // 原样落盘（保留用户注释），而不是重新序列化
    // 内容没变就不写盘：既避免无意义 IO，也避免自己触发一次热重载（设计文档 3.5）
    match crate::core::config::write_if_changed(&state.config_path, &body).await {
        Ok(_) => {}
        Err(err) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("写入配置文件失败：{err}"),
            );
        }
    }

    let previous = state.config.read().await.clone();
    let mut parsed = parsed;
    crate::core::config::apply_side_effects(&state, &previous, &mut parsed);
    {
        let mut guard = state.config.write().await;
        *guard = parsed.clone();
    }
    if let Err(message) = crate::core::config::apply_bt_runtime(&state, &previous, &parsed).await {
        return error(
            StatusCode::BAD_REQUEST,
            format!("配置已保存，但 BT 会话热更新失败：{message}"),
        );
    }

    (
        StatusCode::OK,
        Json(json!({ "status": "ok", "config_path": state.config_path.display().to_string() })),
    )
        .into_response()
}
