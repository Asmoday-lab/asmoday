//! 服务端解压（仅 zip / tar / tar.gz）：把压缩包展开到目标目录。
//!
//! 支持范围与 FileBrowser Quantum 对齐：`.zip`、`.tar`、`.tar.gz` / `.tgz`；
//! 不引 bzip2 / xz / zstd / 7z / rar（保持单二进制体积与 musl 交叉编译可控）。
//!
//! 安全红线：
//! - 条目路径逐段校验（`path_guard::validate_name`）：绝对路径、盘符、`..`
//!   直接拒绝整个包；单段名称不合规的条目跳过并计数；
//! - 符号链接、硬链接、设备/FIFO 等非普通条目一律跳过，不创建链接
//!   （防「先建链接再写穿」）；目标目录里已有的软链接同样拒绝穿越；
//! - 先写同目录的 `.asmoday-part` 临时文件，再走 `rename_no_replace` /
//!   `rename_replace` 原子落盘；任一条目失败即中止并清理本次新建的文件与目录
//!   （覆盖既有文件的不回滚，保留已替换的新内容）；
//! - 条目数、单文件大小、解压后总大小都有上限；zip 先按中央目录声明的大小
//!   预检磁盘空间，tar 流式写入时按实际字节累计。
//!
//! 另外：不支持加密压缩包、分卷、嵌套压缩；zip 文件名无 UTF-8 标志位时
//! 按 GBK/GB18030 兜底解码（Windows 下打包的中文 zip 几乎都是这种）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::core::fs::{FsError, map_io_error, normalize_display};
use crate::core::fs_ops::{self, MAX_NUMBER, OnConflict};
use crate::core::path_guard::{
    numbered_name, part_name, rename_no_replace, rename_replace, split_name, validate_name,
};

/// 单次解压的条目数上限
pub const MAX_ENTRIES: usize = 100_000;
/// 单个文件解压后的上限：16 GiB
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// 单次解压所有文件的总大小上限：32 GiB
pub const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// 可解压的压缩包类型（按扩展名 + 魔数判定）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
}

/// 解压结果汇总
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExtractSummary {
    /// 成功写出的文件数
    pub files: u64,
    /// 新建的目录数（含条目自带的父目录）
    pub dirs: u64,
    /// 跳过的条目数（链接/特殊文件/非法名称/冲突跳过）
    pub skipped: u64,
    /// 写出的总字节数
    pub bytes: u64,
}

/// 打开压缩包并按「扩展名 + 文件头魔数」判定类型。
fn detect_kind(path: &Path) -> Result<ArchiveKind, FsError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file = File::open(path).map_err(|err| map_io_error(&err, "打开压缩包失败"))?;
    let mut head = Vec::with_capacity(512);
    let mut limited = (&file).take(512);
    limited
        .read_to_end(&mut head)
        .map_err(|err| map_io_error(&err, "读取压缩包失败"))?;
    let zip_magic = head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"PK\x07\x08");
    let gzip_magic = head.starts_with(&[0x1f, 0x8b]);

    if name.ends_with(".zip") {
        if zip_magic {
            return Ok(ArchiveKind::Zip);
        }
        return Err(FsError::BadRequest(
            "文件内容不是有效的 zip 压缩包".to_string(),
        ));
    }
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        if gzip_magic {
            return Ok(ArchiveKind::TarGz);
        }
        return Err(FsError::BadRequest(
            "文件内容不是有效的 tar.gz 压缩包".to_string(),
        ));
    }
    if name.ends_with(".tar") {
        // 扩展名是 .tar 但文件头是 gzip：按 tar.gz 解，免得误报「损坏」
        if gzip_magic {
            return Ok(ArchiveKind::TarGz);
        }
        return Ok(ArchiveKind::Tar);
    }
    Err(FsError::BadRequest(
        "仅支持解压 .zip、.tar、.tar.gz / .tgz 压缩包".to_string(),
    ))
}

/// 把压缩包条目名转成挂载点内的相对路径。
///
/// `Ok(None)` 表示条目应跳过（空路径或单段名称不合规）；
/// `Err` 表示出现路径穿越 / 绝对路径 / 盘符，整包拒绝。
fn entry_rel_path(raw: &str) -> Result<Option<PathBuf>, String> {
    if raw.contains('\0') {
        return Err("压缩包条目名含 NUL 字节".to_string());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(format!("压缩包包含绝对路径条目：{raw}"));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(format!("压缩包条目包含盘符：{raw}"));
    }
    let mut rel = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(format!("压缩包条目包含路径穿越：{raw}"));
        }
        if validate_name(part).is_err() {
            return Ok(None);
        }
        rel.push(part);
    }
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(rel))
}

/// zip 条目名解码：UTF-8 优先，失败再按 GBK/GB18030 兜底；仍解不出则跳过
fn decode_zip_name(raw: &[u8]) -> Option<String> {
    if let Ok(name) = std::str::from_utf8(raw) {
        return Some(name.to_string());
    }
    let (decoded, had_errors) = encoding_rs::GBK.decode_without_bom_handling(raw);
    if had_errors {
        None
    } else {
        Some(decoded.into_owned())
    }
}

fn map_zip_error(err: zip::result::ZipError) -> FsError {
    use zip::result::ZipError;
    match err {
        ZipError::UnsupportedArchive(message) => {
            if message.to_ascii_lowercase().contains("password") {
                FsError::BadRequest("不支持加密的 zip 压缩包，请先解密后再解压".to_string())
            } else {
                FsError::BadRequest(format!("不支持的 zip 压缩包：{message}"))
            }
        }
        ZipError::InvalidArchive(message) => {
            FsError::BadRequest(format!("无效的 zip 压缩包：{message}"))
        }
        ZipError::Io(err) => FsError::Io(format!("读取 zip 压缩包失败：{err}")),
        other => FsError::Io(format!("读取 zip 压缩包失败：{other}")),
    }
}

/// 确认目标目录存在且不是软链接；返回是否是本次新建的。
fn prepare_dest(dest: &Path) -> Result<bool, FsError> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(FsError::SymlinkEscape(
                    "目标目录是软链接，已拒绝解压".to_string(),
                ));
            }
            if !meta.is_dir() {
                return Err(FsError::DirConflict(format!(
                    "目标路径已存在且不是目录：{}",
                    normalize_display(dest)
                )));
            }
            Ok(false)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(dest).map_err(|err| map_io_error(&err, "创建解压目录失败"))?;
            Ok(true)
        }
        Err(err) => Err(map_io_error(&err, "读取解压目录失败")),
    }
}

struct Extractor<'a> {
    dest: &'a Path,
    conflict: OnConflict,
    summary: ExtractSummary,
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

impl<'a> Extractor<'a> {
    fn new(dest: &'a Path, conflict: OnConflict) -> Self {
        Extractor {
            dest,
            conflict,
            summary: ExtractSummary::default(),
            created_files: Vec::new(),
            created_dirs: Vec::new(),
        }
    }

    /// 逐级创建目标目录，返回完整目录路径；不跟随任何已有软链接
    fn ensure_dirs(&mut self, rel: &Path) -> Result<PathBuf, FsError> {
        let mut current = self.dest.to_path_buf();
        for component in rel.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(FsError::SymlinkEscape(format!(
                            "目标目录包含软链接，已拒绝解压：{}",
                            normalize_display(&current)
                        )));
                    }
                    if !meta.is_dir() {
                        return Err(FsError::Conflict(format!(
                            "目标路径已存在同名文件：{}",
                            normalize_display(&current)
                        )));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    match fs::create_dir(&current) {
                        Ok(()) => {
                            self.created_dirs.push(current.clone());
                            self.summary.dirs += 1;
                        }
                        Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                            // 并发创建：按已存在重新校验，仍是软链接 / 文件就拒绝
                            let meta = fs::symlink_metadata(&current)
                                .map_err(|err| map_io_error(&err, "读取目标路径失败"))?;
                            if meta.file_type().is_symlink() || !meta.is_dir() {
                                return Err(FsError::Conflict(format!(
                                    "目标路径被其他操作占用：{}",
                                    normalize_display(&current)
                                )));
                            }
                        }
                        Err(create_err) => {
                            return Err(map_io_error(&create_err, "创建解压目录失败"));
                        }
                    }
                }
                Err(err) => return Err(map_io_error(&err, "读取目标路径失败")),
            }
        }
        Ok(current)
    }

    fn add_dir(&mut self, rel: &Path) -> Result<(), FsError> {
        self.ensure_dirs(rel)?;
        Ok(())
    }

    /// 选定落盘目标：`Ok(None)` 表示因冲突策略跳过；`(path, existed)` 表示是否覆盖既有文件
    fn pick_target(
        &self,
        parent: &Path,
        file_name: &str,
    ) -> Result<Option<(PathBuf, bool)>, FsError> {
        let base = parent.join(file_name);
        let Ok(meta) = fs::symlink_metadata(&base) else {
            return Ok(Some((base, false)));
        };
        match self.conflict {
            OnConflict::Skip => Ok(None),
            OnConflict::Overwrite => {
                if meta.is_dir() {
                    return Err(FsError::DirConflict(format!(
                        "目标位置已存在同名目录：{}",
                        normalize_display(&base)
                    )));
                }
                Ok(Some((base, true)))
            }
            OnConflict::Rename => {
                let (stem, ext) = split_name(file_name);
                for index in 1..=MAX_NUMBER {
                    let candidate = parent.join(numbered_name(&stem, &ext, index));
                    if fs::symlink_metadata(&candidate).is_err() {
                        return Ok(Some((candidate, false)));
                    }
                }
                Err(FsError::RetryExhausted(format!(
                    "同名文件过多，无法为 {file_name} 自动命名"
                )))
            }
        }
    }

    fn add_file<R: Read + ?Sized>(
        &mut self,
        rel: &Path,
        declared_size: u64,
        mode: Option<u32>,
        reader: &mut R,
    ) -> Result<(), FsError> {
        if declared_size > MAX_FILE_BYTES {
            return Err(FsError::TooLarge(format!(
                "压缩包内单个文件超过 {} GiB 上限",
                MAX_FILE_BYTES / (1024 * 1024 * 1024)
            )));
        }
        self.summary
            .bytes
            .checked_add(declared_size)
            .filter(|total| *total <= MAX_TOTAL_BYTES)
            .ok_or_else(|| {
                FsError::TooLarge(format!(
                    "解压后总大小超过 {} GiB 上限",
                    MAX_TOTAL_BYTES / (1024 * 1024 * 1024)
                ))
            })?;
        let parent_rel = rel.parent().unwrap_or(Path::new(""));
        let parent = self.ensure_dirs(parent_rel)?;
        let file_name = rel
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| FsError::BadRequest("压缩包条目缺少有效文件名".to_string()))?;
        let Some((target, existed)) = self.pick_target(&parent, file_name)? else {
            self.summary.skipped += 1;
            return Ok(());
        };

        let temp_path = unique_temp_path(&parent)?;
        let written = match write_archive_file(reader, &temp_path, declared_size, mode) {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = fs::remove_file(&temp_path);
                return Err(err);
            }
        };
        let rename_result = if existed {
            rename_replace(&temp_path, &target)
        } else {
            rename_no_replace(&temp_path, &target)
        };
        if let Err(err) = rename_result {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        if !existed {
            self.created_files.push(target);
        }
        self.summary.files += 1;
        self.summary.bytes = self.summary.bytes.saturating_add(written);
        Ok(())
    }

    /// 失败清理：只删本次新建的东西；既有文件/目录保持原样
    fn cleanup(&mut self) {
        for path in self.created_files.drain(..).rev() {
            let _ = fs::remove_file(&path);
        }
        for path in self.created_dirs.drain(..).rev() {
            let _ = fs::remove_dir(&path);
        }
    }
}

fn unique_temp_path(parent: &Path) -> Result<PathBuf, FsError> {
    for _ in 0..16 {
        let candidate = parent.join(part_name(".asmoday-extract"));
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(FsError::Io("无法创建解压临时文件".to_string()))
}

/// 写出一个条目到临时文件：逐块读并校验实际字节数不超过声明大小
fn write_archive_file<R: Read + ?Sized>(
    reader: &mut R,
    temp_path: &Path,
    declared_size: u64,
    mode: Option<u32>,
) -> Result<u64, FsError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .map_err(|err| map_io_error(&err, "创建临时文件失败"))?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|err| map_io_error(&err, "读取压缩包条目失败"))?;
        if read == 0 {
            break;
        }
        written = written
            .checked_add(read as u64)
            .ok_or_else(|| FsError::TooLarge("解压数据量异常".to_string()))?;
        if written > declared_size {
            return Err(FsError::BadRequest("压缩包条目大小与声明不符".to_string()));
        }
        writer
            .write_all(&buf[..read])
            .map_err(|err| map_io_error(&err, "写入解压文件失败"))?;
    }
    if written != declared_size {
        return Err(FsError::BadRequest("压缩包条目数据不完整".to_string()));
    }
    writer
        .flush()
        .map_err(|err| map_io_error(&err, "写入解压文件失败"))?;
    let file = writer
        .into_inner()
        .map_err(|err| map_io_error(err.error(), "写入解压文件失败"))?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let mode = mode & 0o777;
        if mode != 0 {
            file.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|err| map_io_error(&err, "设置解压文件权限失败"))?;
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    drop(file);
    Ok(written)
}

fn open_archive(path: &Path) -> Result<File, FsError> {
    File::open(path).map_err(|err| map_io_error(&err, "打开压缩包失败"))
}

fn extract_zip(archive_path: &Path, extractor: &mut Extractor<'_>) -> Result<(), FsError> {
    let file = open_archive(archive_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(map_zip_error)?;
    let entry_count = archive.len();
    if entry_count > MAX_ENTRIES {
        return Err(FsError::TooMany(format!(
            "压缩包条目数超过上限 {MAX_ENTRIES}"
        )));
    }

    // 先按中央目录声明的大小做总量与磁盘空间预检（加密/不支持的压缩方法也会在这里暴露）
    let mut declared_total: u64 = 0;
    for index in 0..entry_count {
        let entry = archive.by_index(index).map_err(map_zip_error)?;
        let size = entry.size();
        if size > MAX_FILE_BYTES {
            return Err(FsError::TooLarge(format!(
                "压缩包内单个文件超过 {} GiB 上限",
                MAX_FILE_BYTES / (1024 * 1024 * 1024)
            )));
        }
        declared_total = declared_total
            .checked_add(size)
            .filter(|total| *total <= MAX_TOTAL_BYTES)
            .ok_or_else(|| {
                FsError::TooLarge(format!(
                    "解压后总大小超过 {} GiB 上限",
                    MAX_TOTAL_BYTES / (1024 * 1024 * 1024)
                ))
            })?;
    }
    fs_ops::ensure_space(extractor.dest, declared_total)?;

    for index in 0..entry_count {
        let mut entry = archive.by_index(index).map_err(map_zip_error)?;
        let Some(raw_name) = decode_zip_name(entry.name_raw()) else {
            extractor.summary.skipped += 1;
            continue;
        };
        let rel = match entry_rel_path(&raw_name) {
            Ok(Some(rel)) => rel,
            Ok(None) => {
                extractor.summary.skipped += 1;
                continue;
            }
            Err(message) => return Err(FsError::BadRequest(message)),
        };
        let unix_mode = entry.unix_mode();
        if entry.is_dir() {
            extractor.add_dir(&rel)?;
            continue;
        }
        if let Some(mode) = unix_mode {
            let kind = mode & 0o170000;
            if kind == 0o040000 {
                extractor.add_dir(&rel)?;
                continue;
            }
            // 只接受普通文件；软链接 / 设备 / FIFO / socket 一律跳过
            if kind != 0 && kind != 0o100000 {
                extractor.summary.skipped += 1;
                continue;
            }
        }
        let size = entry.size();
        extractor.add_file(&rel, size, unix_mode, &mut entry)?;
    }
    Ok(())
}

fn extract_tar<R: Read>(reader: R, extractor: &mut Extractor<'_>) -> Result<(), FsError> {
    fs_ops::ensure_space(extractor.dest, 0)?;
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|err| map_io_error(&err, "读取压缩包失败"))?;
    let mut count: usize = 0;
    for entry in entries {
        count += 1;
        if count > MAX_ENTRIES {
            return Err(FsError::TooMany(format!(
                "压缩包条目数超过上限 {MAX_ENTRIES}"
            )));
        }
        let mut entry = entry.map_err(|err| map_io_error(&err, "读取压缩包条目失败"))?;
        let entry_type = entry.header().entry_type();
        // PAX / GNU 扩展头不是真实条目，静默略过，不计入 skipped
        if entry_type.is_pax_global_extensions()
            || entry_type.is_pax_local_extensions()
            || entry_type.is_gnu_longname()
        {
            continue;
        }
        if !entry_type.is_file() && !entry_type.is_contiguous() && !entry_type.is_dir() {
            // 符号链接 / 硬链接 / 设备 / FIFO：一律不落盘
            extractor.summary.skipped += 1;
            continue;
        }
        // 统一按 UTF-8 字节解码条目名：非 UTF-8 直接跳过（不依赖平台路径转换，
        // Windows 上 invalid Unicode 的 `entry.path()` 会整条报错）
        let raw_name = {
            let bytes = entry.path_bytes();
            match std::str::from_utf8(&bytes) {
                Ok(name) => name.to_string(),
                Err(_) => {
                    extractor.summary.skipped += 1;
                    continue;
                }
            }
        };
        let rel = match entry_rel_path(&raw_name) {
            Ok(Some(rel)) => rel,
            Ok(None) => {
                extractor.summary.skipped += 1;
                continue;
            }
            Err(message) => return Err(FsError::BadRequest(message)),
        };
        if entry_type.is_dir() {
            extractor.add_dir(&rel)?;
            continue;
        }
        let size = entry.size();
        let mode = entry.header().mode().ok().map(|mode| mode & 0o777);
        extractor.add_file(&rel, size, mode, &mut entry)?;
    }
    Ok(())
}

/// 解压 `archive_path` 到 `dest`（调用方负责 `dest` 已落在可写挂载点内）。
///
/// `dest` 不存在时创建；失败时清理本次新建的文件、目录与临时文件。
pub fn extract(
    archive_path: &Path,
    dest: &Path,
    conflict: OnConflict,
) -> Result<ExtractSummary, FsError> {
    let kind = detect_kind(archive_path)?;
    let dest_created = prepare_dest(dest)?;
    let mut extractor = Extractor::new(dest, conflict);
    let result = match kind {
        ArchiveKind::Zip => extract_zip(archive_path, &mut extractor),
        ArchiveKind::Tar => {
            let file = open_archive(archive_path)?;
            extract_tar(BufReader::new(file), &mut extractor)
        }
        ArchiveKind::TarGz => {
            let file = open_archive(archive_path)?;
            let decoder = flate2::read::MultiGzDecoder::new(BufReader::new(file));
            extract_tar(decoder, &mut extractor)
        }
    };
    match result {
        Ok(()) => Ok(std::mem::take(&mut extractor.summary)),
        Err(err) => {
            extractor.cleanup();
            if dest_created {
                let _ = fs::remove_dir(dest);
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_paths_reject_escape() {
        assert!(entry_rel_path("/etc/passwd").is_err());
        assert!(entry_rel_path("../evil").is_err());
        assert!(entry_rel_path("a/../../evil").is_err());
        assert!(entry_rel_path("C:/Windows/evil").is_err());
        assert!(entry_rel_path("\\\\server\\share\\x").is_err());
    }

    #[test]
    fn entry_paths_normalize_and_skip_invalid() {
        assert_eq!(
            entry_rel_path("dir\\file.txt").unwrap(),
            Some(PathBuf::from("dir").join("file.txt"))
        );
        assert_eq!(
            entry_rel_path("./a//b.txt").unwrap(),
            Some(PathBuf::from("a").join("b.txt"))
        );
        assert_eq!(entry_rel_path(".").unwrap(), None);
        assert_eq!(entry_rel_path("bad:name.txt").unwrap(), None);
        assert_eq!(entry_rel_path("CON").unwrap(), None);
    }

    #[test]
    fn zip_names_decode_gbk_fallback() {
        // "测试.txt" 的 GBK 字节（没有 UTF-8 标志位的 Windows zip）
        let raw = [0xB2, 0xE2, 0xCA, 0xD4, b'.', b't', b'x', b't'];
        assert_eq!(decode_zip_name(&raw).as_deref(), Some("测试.txt"));
        assert_eq!(
            decode_zip_name("ok.txt".as_bytes()).as_deref(),
            Some("ok.txt")
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("asmoday-extract-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut writer = zip::write::ZipWriter::new(File::create(path).unwrap());
        let options =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }

    fn tar_bytes(append: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        append(&mut builder);
        builder.into_inner().unwrap()
    }

    fn tar_file(builder: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8], mode: u32) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    }

    /// 手工拼一个 ustar 条目：`tar::Builder` 拒绝写入含 `..` 的路径，穿越用例只能自己造包
    fn raw_tar_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        let cksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(cksum.as_bytes());
        let mut out = header.to_vec();
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.resize(out.len() + pad, 0);
        out
    }

    #[test]
    fn zip_extract_roundtrip_and_conflict_modes() {
        let root = scratch("zip");
        let zip_path = root.join("pack.zip");
        write_zip(
            &zip_path,
            &[
                ("dir/a.txt", b"hello".as_slice()),
                ("dir/sub/b.txt", b"world".as_slice()),
            ],
        );

        // 默认自动重命名：不覆盖已有文件，新文件落到带序号的名称
        let dest = root.join("out");
        std::fs::create_dir_all(dest.join("dir")).unwrap();
        std::fs::write(dest.join("dir/a.txt"), b"old").unwrap();
        let summary = extract(&zip_path, &dest, OnConflict::Rename).unwrap();
        assert_eq!(summary.files, 2);
        assert_eq!(summary.dirs, 1, "dir 已存在，只新建 sub");
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.bytes, 10);
        assert_eq!(std::fs::read(dest.join("dir/a.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(dest.join("dir/a (1).txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dest.join("dir/sub/b.txt")).unwrap(), b"world");
        let leftover = std::fs::read_dir(dest.join("dir"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry.file_name().to_string_lossy().contains("asmoday-part"));
        assert!(!leftover, "临时文件必须清理干净");

        // 跳过：同名文件保持原样，计入 skipped
        let skip_dest = root.join("skip");
        std::fs::create_dir_all(skip_dest.join("dir")).unwrap();
        std::fs::write(skip_dest.join("dir/a.txt"), b"old").unwrap();
        let summary = extract(&zip_path, &skip_dest, OnConflict::Skip).unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(std::fs::read(skip_dest.join("dir/a.txt")).unwrap(), b"old");

        // 覆盖：同名文件被替换
        let overwrite_dest = root.join("overwrite");
        std::fs::create_dir_all(overwrite_dest.join("dir")).unwrap();
        std::fs::write(overwrite_dest.join("dir/a.txt"), b"old").unwrap();
        let summary = extract(&zip_path, &overwrite_dest, OnConflict::Overwrite).unwrap();
        assert_eq!(summary.files, 2);
        assert_eq!(
            std::fs::read(overwrite_dest.join("dir/a.txt")).unwrap(),
            b"hello"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tar_skips_links_and_cleans_up_on_traversal() {
        let root = scratch("tar");
        let tar_path = root.join("pack.tar");
        let bytes = tar_bytes(|builder| {
            let mut dir_header = tar::Header::new_gnu();
            dir_header.set_entry_type(tar::EntryType::Directory);
            dir_header.set_size(0);
            dir_header.set_mode(0o755);
            dir_header.set_cksum();
            builder
                .append_data(&mut dir_header, "dir/", std::io::empty())
                .unwrap();
            tar_file(builder, "dir/ok.txt", b"hi", 0o644);

            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_link_name("ok.txt").unwrap();
            link_header.set_size(0);
            link_header.set_mode(0o777);
            link_header.set_cksum();
            builder
                .append_data(&mut link_header, "dir/link", std::io::empty())
                .unwrap();
        });
        std::fs::write(&tar_path, bytes).unwrap();

        let dest = root.join("out");
        let summary = extract(&tar_path, &dest, OnConflict::Rename).unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.dirs, 1, "dir 目录条目只建一次");
        assert_eq!(summary.skipped, 1, "符号链接跳过");
        assert_eq!(std::fs::read(dest.join("dir/ok.txt")).unwrap(), b"hi");
        assert!(
            std::fs::symlink_metadata(dest.join("dir/link")).is_err(),
            "符号链接不能落盘"
        );

        // 路径穿越整包拒绝，并且把这次已经写出的文件/目录清掉
        // （tar::Builder 会拒绝 `..` 路径，这里直接用 ustar 头拼一个恶意包）
        let bad_path = root.join("bad.tar");
        let mut bad = raw_tar_entry("first.txt", b"x");
        bad.extend_from_slice(&raw_tar_entry("../evil.txt", b"boom"));
        bad.extend_from_slice(&[0u8; 1024]);
        std::fs::write(&bad_path, bad).unwrap();
        let bad_dest = root.join("bad-out");
        let err = extract(&bad_path, &bad_dest, OnConflict::Rename).unwrap_err();
        assert!(matches!(err, FsError::BadRequest(_)), "实际：{err:?}");
        assert!(!bad_dest.exists(), "本次新建的目标目录要回收");
        assert!(!root.join("evil.txt").exists());

        // tar.gz 走 gzip 解码路径
        let gz_path = root.join("pack.tar.gz");
        let raw = tar_bytes(|builder| tar_file(builder, "gz.txt", b"ok", 0o644));
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw).unwrap();
        std::fs::write(&gz_path, encoder.finish().unwrap()).unwrap();
        let gz_dest = root.join("gz-out");
        let summary = extract(&gz_path, &gz_dest, OnConflict::Rename).unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(std::fs::read(gz_dest.join("gz.txt")).unwrap(), b"ok");

        let _ = std::fs::remove_dir_all(&root);
    }
}
