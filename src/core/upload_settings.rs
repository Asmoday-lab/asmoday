//! 上传运行时设置（数据库权威）：分块大小与分片失败重试次数。
//!
//! 对齐 FileBrowser 的 `settings.Tus`：值存 `settings` KV 表（JSON），启动时
//! 若库里没有才把 `[media].upload_chunk_size_mb / upload_retry_count` 当一次性
//! 种子导入；之后一律以数据库为准（设置页经 `/api/settings/upload` 修改）。
//! 这样热改上传参数不再需要重写 config.toml，也不会出现「文件与内存两份真相」。

use serde::{Deserialize, Serialize};

use crate::core::auth::AuthStore;
use crate::core::config::{
    DEFAULT_UPLOAD_CHUNK_SIZE_MB, DEFAULT_UPLOAD_RETRY_COUNT, MAX_UPLOAD_RETRY_COUNT, MediaConfig,
};

/// `settings` KV 表里的键名
pub const SETTING_KEY: &str = "upload_settings";

/// 上传运行时设置（同时作为 `/api/settings/upload` 的请求/响应体）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadSettings {
    /// 分片大小（MiB）。0 = 关闭分块，整包 PUT
    pub chunk_size_mb: u64,
    /// 分片失败自动重试次数（0 = 不重试）
    pub retry_count: u64,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            chunk_size_mb: DEFAULT_UPLOAD_CHUNK_SIZE_MB,
            retry_count: DEFAULT_UPLOAD_RETRY_COUNT,
        }
    }
}

impl UploadSettings {
    /// 结构校验：任何写入路径（设置页 API / 落盘前）都先过这一道。
    pub fn validate(&self) -> Result<(), String> {
        if self.retry_count > MAX_UPLOAD_RETRY_COUNT {
            return Err(format!(
                "upload.retry_count 不能大于 {MAX_UPLOAD_RETRY_COUNT}（当前 {}）",
                self.retry_count
            ));
        }
        Ok(())
    }
}

/// 从数据库读取上传设置；库里还没有值时用 `[media]` 字段当一次性种子导入。
///
/// 与下载 RPC 密钥 / 目录 / tracker 的口径一致：种子导入后配置里的同名字段
/// 不再生效（只保留兼容旧 config.toml 与首次升级迁移）。
pub fn load_or_seed(auth: &AuthStore, media: &MediaConfig) -> Result<UploadSettings, String> {
    if let Some(stored) = auth
        .setting(SETTING_KEY)
        .map_err(|e| format!("read upload settings failed: {e}"))?
        .filter(|value| !value.trim().is_empty())
    {
        let settings: UploadSettings = serde_json::from_str(&stored)
            .map_err(|e| format!("stored {SETTING_KEY} is not valid JSON: {e}"))?;
        settings.validate()?;
        return Ok(settings);
    }

    let seeded = UploadSettings {
        chunk_size_mb: media.upload_chunk_size_mb,
        retry_count: media.upload_retry_count,
    };
    seeded.validate()?;
    let json = serde_json::to_string(&seeded)
        .map_err(|e| format!("encode upload settings failed: {e}"))?;
    auth.put_setting(SETTING_KEY, &json)
        .map_err(|e| format!("persist upload settings failed: {e}"))?;
    if seeded != UploadSettings::default() {
        crate::log_warn!(
            "[media].upload_chunk_size_mb / upload_retry_count imported into the database \
             once; change upload settings under Settings -> Media from now on"
        );
    }
    crate::log_info!(
        "upload settings loaded from database (chunk={} MiB, retry={})",
        seeded.chunk_size_mb,
        seeded.retry_count
    );
    Ok(seeded)
}

/// 写回数据库（校验后覆盖 KV）。
pub fn save(auth: &AuthStore, settings: &UploadSettings) -> Result<(), String> {
    settings.validate()?;
    let json = serde_json::to_string(settings)
        .map_err(|e| format!("encode upload settings failed: {e}"))?;
    auth.put_setting(SETTING_KEY, &json)
        .map_err(|e| format!("persist upload settings failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_excessive_retry_count() {
        let settings = UploadSettings {
            chunk_size_mb: 10,
            retry_count: MAX_UPLOAD_RETRY_COUNT + 1,
        };
        assert!(settings.validate().is_err());
        let okay = UploadSettings {
            retry_count: MAX_UPLOAD_RETRY_COUNT,
            ..settings
        };
        assert!(okay.validate().is_ok());
    }

    #[test]
    fn json_roundtrip_keeps_values() {
        let settings = UploadSettings {
            chunk_size_mb: 32,
            retry_count: 0,
        };
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: UploadSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, settings);
    }
}
