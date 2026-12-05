//! 可选外部 `ffmpegthumbnailer` 探测与视频截帧。
//!
//! 它只负责「视频封面」这一件事：优先 seek 到 10%、能读内嵌封面，
//! 失败时由 `core::thumbnail` 回退到现有 FFmpeg 链路。
//!
//! 优先级与 FFmpeg 一致：配置路径 → `ASMODAY_FFMPEGTHUMBNAILER_PATH` → `PATH`。
//! 只在命令行调用外部二进制，不链接它的 C++ 库。

use std::path::Path;

use crate::core::ffmpeg::{self, PosterFormat};

/// 环境变量名（优先级 2）
pub const ENV_FFMPEGTHUMBNAILER_PATH: &str = "ASMODAY_FFMPEGTHUMBNAILER_PATH";

/// 可执行文件名：Windows 需要补 `.exe`
pub fn binary_name() -> &'static str {
    if cfg!(windows) {
        "ffmpegthumbnailer.exe"
    } else {
        "ffmpegthumbnailer"
    }
}

/// 跑 `ffmpegthumbnailer -v` 取版本号；失败返回 `None`。
pub fn probe_version(bin: &Path) -> Option<String> {
    if !bin.is_file() {
        return None;
    }
    let output = ffmpeg::run_with_timeout(ffmpeg::command(bin).arg("-v"), ffmpeg::PROBE_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    parse_version(&text)
}

/// `ffmpegthumbnailer version: 2.4.2` / `2.4.2` 都取最后一个版本样式的 token。
fn parse_version(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|token| token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.'))
        .rfind(|token| {
            !token.is_empty()
                && token.contains('.')
                && token.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map(str::to_string)
}

/// 用 ffmpegthumbnailer 生成一张封面。
///
/// - 只接受 JPEG / PNG：WebP 不是它的输出格式，交给 FFmpeg 分支处理
/// - `-t 10%` 与工具默认一致，显式写出来避免版本差异
/// - `-P file,pipe` 限制输入协议，防止不可信媒体通过 playlist 打开网络地址
pub fn extract_poster(
    bin: &Path,
    input: &Path,
    output: &Path,
    width: u32,
    format: PosterFormat,
) -> bool {
    if !matches!(format, PosterFormat::Jpeg | PosterFormat::Png) {
        return false;
    }
    if let Some(parent) = output.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }

    let mut cmd = ffmpeg::command(bin);
    cmd.arg("-i")
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("-s")
        .arg(width.to_string())
        .arg("-q")
        .arg("8")
        .arg("-t")
        .arg("10%")
        .arg("-P")
        .arg("file,pipe");

    match ffmpeg::run_with_timeout(&mut cmd, ffmpeg::POSTER_TIMEOUT) {
        Some(out) if out.status.success() => std::fs::metadata(output)
            .map(|m| m.len() > 0)
            .unwrap_or(false),
        _ => {
            let _ = std::fs::remove_file(output);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_from_banner() {
        assert_eq!(
            parse_version("ffmpegthumbnailer version: 2.4.2\n").as_deref(),
            Some("2.4.2")
        );
        assert_eq!(parse_version("2.3.0").as_deref(), Some("2.3.0"));
        assert_eq!(parse_version("no version"), None);
    }

    // 目录 → 可执行文件的补全已收敛到 `core::media_tools::resolve_input`，
    // 这里只保留版本号解析的用例。

}
