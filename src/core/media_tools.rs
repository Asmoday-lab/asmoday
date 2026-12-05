//! 外部媒体工具解析：设置页只有一个「工具路径」，FFmpeg 与 ffmpegthumbnailer 都能填。
//!
//! 规则（与设置页文案一致）：
//! 1. **填了路径就用它** —— 不论是配置文件还是环境变量，显式指定优先；
//! 2. **没填则自动探测** —— 两个都装了优先 ffmpegthumbnailer（封面质量更好），
//!    只装了其中一个就用那个。
//!
//! 两者分工不同：`ffmpegthumbnailer` 只出视频封面，FFmpeg 还要负责 WebP 编码
//! 与封面回退。所以显式指定 thumbnailer 时会再去 `PATH` 里补一个 FFmpeg（找不到
//! 就只出 JPEG 封面）；反过来显式指定 FFmpeg 就**不再**自动接管 PATH 里的
//! thumbnailer —— 否则「配置了路径就优先用路径」会变成空话。
//!
//! 本模块**不执行任何子进程**：`/api/files/thumb` 每个请求都会调用它，探测留给
//! 设置页的状态接口。

use std::path::{Path, PathBuf};

use crate::core::config::MediaConfig;
use crate::core::ffmpeg::{self, FfmpegSource};
use crate::core::ffmpegthumbnailer;

/// 两个工具的身份
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Ffmpeg,
    Thumbnailer,
}

impl ToolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolKind::Ffmpeg => "ffmpeg",
            ToolKind::Thumbnailer => "thumbnailer",
        }
    }
}

/// 显式指定的那一个工具
#[derive(Debug, Clone)]
pub struct ExplicitTool {
    pub path: PathBuf,
    pub source: FfmpegSource,
}

/// 解析结果：谁能干什么
#[derive(Debug, Clone, Default)]
pub struct Tools {
    /// WebP 编码与封面回退用
    pub ffmpeg: Option<PathBuf>,
    /// 视频封面首选
    pub thumbnailer: Option<PathBuf>,
    /// 设置页 / 环境变量显式指定时才有
    pub explicit: Option<ExplicitTool>,
}

impl Tools {
    /// 封面会走哪个工具（thumbnailer 优先）
    pub fn cover(&self) -> Option<(ToolKind, &Path)> {
        match (&self.thumbnailer, &self.ffmpeg) {
            (Some(bin), _) => Some((ToolKind::Thumbnailer, bin.as_path())),
            (None, Some(bin)) => Some((ToolKind::Ffmpeg, bin.as_path())),
            (None, None) => None,
        }
    }

    /// 某个路径的来源：显式指定的那条如实报告，其余都是 PATH 探测到的。
    pub fn source_of(&self, bin: &Path) -> FfmpegSource {
        match &self.explicit {
            Some(tool) if tool.path == bin => tool.source,
            _ => FfmpegSource::Path,
        }
    }
}

/// 按「配置 → 环境变量 → PATH 自动探测」解析两个工具的实际位置。
pub fn resolve(media: &MediaConfig) -> Tools {
    match explicit_input(media) {
        Some((raw, source)) => {
            let path = resolve_input(&raw);
            let kind = guess_kind(&path);
            let explicit = ExplicitTool {
                path: path.clone(),
                source,
            };
            match kind {
                ToolKind::Thumbnailer => Tools {
                    // FFmpeg 仍要留给 WebP 与回退，只能去 PATH 里找
                    ffmpeg: on_path(ffmpeg::binary_name()),
                    thumbnailer: Some(path),
                    explicit: Some(explicit),
                },
                ToolKind::Ffmpeg => Tools {
                    ffmpeg: Some(path),
                    thumbnailer: None,
                    explicit: Some(explicit),
                },
            }
        }
        None => Tools {
            // 两个都在时 thumbnailer 优先，交给 `Tools::cover` 排序
            thumbnailer: on_path(ffmpegthumbnailer::binary_name()),
            ffmpeg: on_path(ffmpeg::binary_name()),
            explicit: None,
        },
    }
}

/// 把用户输入规整成可执行文件路径：目录补文件名，裸名字按 PATH 解析。
pub fn resolve_input(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw.trim());
    if path.is_dir() {
        // 目录里两个工具都可能存在，thumbnailer 优先（与自动探测同序）
        let thumb = path.join(ffmpegthumbnailer::binary_name());
        if thumb.is_file() {
            return thumb;
        }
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

/// 探测一个可执行文件到底是哪个工具；都不是（或不可执行）返回 `None`。
///
/// 会启动子进程，只允许在状态 / 测试接口里调用，别放进缩略图热路径。
pub fn detect(bin: &Path) -> Option<ToolKind> {
    if !bin.is_file() {
        return None;
    }
    // FFmpeg 认 `-version`；ffmpegthumbnailer 认 `-v`。两者互不支持，可以这样区分。
    if ffmpeg::probe_version(bin).is_some() {
        return Some(ToolKind::Ffmpeg);
    }
    if ffmpegthumbnailer::probe_version(bin).is_some() {
        return Some(ToolKind::Thumbnailer);
    }
    None
}

/// 显式路径的来源：设置页 > 环境变量。
fn explicit_input(media: &MediaConfig) -> Option<(String, FfmpegSource)> {
    fn trimmed(raw: &str) -> Option<String> {
        let raw = raw.trim();
        (!raw.is_empty()).then(|| raw.to_string())
    }

    // 设置页现在只有一个输入框，写进 `ffmpeg_path`；老配置里的
    // `ffmpegthumbnailer_path` 继续认，避免升级后丢用户填过的路径。
    if let Some(raw) = trimmed(&media.ffmpeg_path) {
        return Some((raw, FfmpegSource::Config));
    }
    if let Some(raw) = trimmed(&media.ffmpegthumbnailer_path) {
        return Some((raw, FfmpegSource::Config));
    }
    if let Ok(value) = std::env::var(ffmpeg::ENV_FFMPEG_PATH)
        && let Some(raw) = trimmed(&value)
    {
        return Some((raw, FfmpegSource::Env));
    }
    if let Ok(value) = std::env::var(ffmpegthumbnailer::ENV_FFMPEGTHUMBNAILER_PATH)
        && let Some(raw) = trimmed(&value)
    {
        return Some((raw, FfmpegSource::Env));
    }
    None
}

/// 文件名里带 `thumbnailer` 就当封面工具，其余按 FFmpeg 处理。
/// 不做执行探测：这条路径每个缩略图请求都会走。
fn guess_kind(path: &Path) -> ToolKind {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.contains("thumbnailer") {
        ToolKind::Thumbnailer
    } else {
        ToolKind::Ffmpeg
    }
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

    fn media(ffmpeg: &str, thumbnailer: &str) -> MediaConfig {
        MediaConfig {
            ffmpeg_path: ffmpeg.to_string(),
            ffmpegthumbnailer_path: thumbnailer.to_string(),
            ..MediaConfig::default()
        }
    }

    #[test]
    fn explicit_ffmpeg_wins_over_path_thumbnailer() {
        let tools = resolve(&media("C:/tools/ffmpeg.exe", ""));
        assert_eq!(
            tools.ffmpeg.as_deref(),
            Some(Path::new("C:/tools/ffmpeg.exe"))
        );
        // 显式指定 FFmpeg 后不再自动接管 PATH 里的 thumbnailer
        assert!(tools.thumbnailer.is_none());
        assert!(tools.explicit.is_some());
    }

    #[test]
    fn explicit_thumbnailer_keeps_ffmpeg_from_path() {
        let tools = resolve(&media("", "C:/tools/ffmpegthumbnailer.exe"));
        assert_eq!(
            tools.thumbnailer.as_deref(),
            Some(Path::new("C:/tools/ffmpegthumbnailer.exe"))
        );
        assert!(tools.explicit.is_some());
        // cover 一定优先 thumbnailer
        assert_eq!(
            tools.cover().map(|(kind, _)| kind),
            Some(ToolKind::Thumbnailer)
        );
    }

    #[test]
    fn legacy_thumbnailer_field_still_honoured() {
        let tools = resolve(&media("", "/opt/bin/ffmpegthumbnailer"));
        assert_eq!(
            tools.explicit.map(|tool| tool.source),
            Some(FfmpegSource::Config)
        );
    }

    #[test]
    fn directory_input_picks_binary_inside() {
        let dir = std::env::temp_dir().join("asmoday-media-tools-test");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(ffmpegthumbnailer::binary_name());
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
