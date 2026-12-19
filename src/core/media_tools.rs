//! 外部媒体工具解析：设置页只有一个「工具路径」，填的是 FFmpeg。
//!
//! 规则（与设置页文案一致）：
//! 1. **填了路径就用它** —— 不论是配置文件还是环境变量，显式指定优先；
//! 2. **没填则自动探测** —— 从系统 `PATH` 找 FFmpeg。
//!
//! FFmpeg 负责 WebP 编码与视频封面截取。
//!
//! 本模块**不执行任何子进程**：`/api/files/thumb` 每个请求都会调用它，探测留给
//! 设置页的状态接口（见 `api::system::media_tools_status`）。

use std::path::{Path, PathBuf};

use crate::core::config::MediaConfig;
use crate::core::ffmpeg::{self, FfmpegSource};

/// 显式指定的工具
#[derive(Debug, Clone)]
pub struct ExplicitTool {
    pub path: PathBuf,
    pub source: FfmpegSource,
}

/// 解析结果
#[derive(Debug, Clone, Default)]
pub struct Tools {
    /// WebP 编码与视频封面截取用
    pub ffmpeg: Option<PathBuf>,
    /// 设置页 / 环境变量显式指定时才有
    pub explicit: Option<ExplicitTool>,
}

impl Tools {
    /// 某个路径的来源：显式指定的那条如实报告，其余都是 PATH 探测到的。
    pub fn source_of(&self, bin: &Path) -> FfmpegSource {
        match &self.explicit {
            Some(tool) if tool.path == bin => tool.source,
            _ => FfmpegSource::Path,
        }
    }
}

/// 按「配置 → 环境变量 → PATH 自动探测」解析 FFmpeg 的实际位置。
pub fn resolve(media: &MediaConfig) -> Tools {
    match explicit_input(media) {
        Some((raw, source)) => {
            let path = resolve_input(&raw);
            Tools {
                ffmpeg: Some(path.clone()),
                explicit: Some(ExplicitTool { path, source }),
            }
        }
        None => Tools {
            ffmpeg: on_path(ffmpeg::binary_name()),
            explicit: None,
        },
    }
}

/// 把用户输入规整成可执行文件路径：目录补文件名，裸名字按 PATH 解析。
pub fn resolve_input(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw.trim());
    if path.is_dir() {
        return path.join(ffmpeg::binary_name());
    }
    // `ffmpeg` 这种裸名字交给 PATH，别当成当前目录下的文件
    if !path.is_absolute()
        && path.components().count() == 1
        && let Some(hit) = on_path(&path.to_string_lossy())
    {
        return hit;
    }
    path
}

/// 显式路径的来源：设置页 > 环境变量。
fn explicit_input(media: &MediaConfig) -> Option<(String, FfmpegSource)> {
    fn trimmed(raw: &str) -> Option<String> {
        let raw = raw.trim();
        (!raw.is_empty()).then(|| raw.to_string())
    }

    if let Some(raw) = trimmed(&media.ffmpeg_path) {
        return Some((raw, FfmpegSource::Config));
    }
    if let Ok(value) = std::env::var(ffmpeg::ENV_FFMPEG_PATH)
        && let Some(raw) = trimmed(&value)
    {
        return Some((raw, FfmpegSource::Env));
    }
    None
}

/// 遍历 PATH 找可执行文件（不引入 `which` 依赖）
pub fn on_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&raw) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(ffmpeg: &str) -> MediaConfig {
        MediaConfig {
            ffmpeg_path: ffmpeg.to_string(),
            ..MediaConfig::default()
        }
    }

    #[test]
    fn explicit_path_is_used() {
        let tools = resolve(&media("C:/tools/ffmpeg.exe"));
        assert_eq!(
            tools.ffmpeg.as_deref(),
            Some(Path::new("C:/tools/ffmpeg.exe"))
        );
        assert!(tools.explicit.is_some());
        let explicit = tools.explicit.as_ref().expect("显式路径应被记录");
        assert_eq!(explicit.path, Path::new("C:/tools/ffmpeg.exe"));
        assert_eq!(explicit.source, FfmpegSource::Config);
    }

    #[test]
    fn empty_config_leaves_explicit_none() {
        let tools = resolve(&media(""));
        assert!(tools.explicit.is_none());
    }

    #[test]
    fn directory_input_picks_binary_inside() {
        let dir = std::env::temp_dir().join("asmoday-media-tools-test");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(ffmpeg::binary_name());
        std::fs::write(&bin, b"x").unwrap();
        assert_eq!(resolve_input(&dir.to_string_lossy()), bin);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_name_goes_through_path() {
        // 裸名字且 PATH 里没有时原样返回，不会被当成当前目录的文件
        assert_eq!(
            resolve_input("definitely-not-a-tool"),
            PathBuf::from("definitely-not-a-tool")
        );
    }
}
