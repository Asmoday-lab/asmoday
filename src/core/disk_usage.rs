//! 当前目录所在文件系统的容量统计（文件管理底栏）。
//!
//! 口径与 FileBrowser 一致：`used = total - available`，其中 available 是
//! 当前用户实际可写的空间（Unix `f_bavail` / Windows FreeBytesAvailable）。
//! 只做统计，不遍历目录，也不参与缓存淘汰。

use std::path::Path;

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct DiskUsage {
    pub total: u64,
    pub used: u64,
    pub available: u64,
}

/// 查询 `path` 所在文件系统的容量；path 不存在或无权限时返回错误。
pub fn usage(path: &Path) -> Result<DiskUsage, String> {
    platform::usage(path)
}

#[cfg(unix)]
mod platform {
    use super::DiskUsage;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// 把各平台的块计数类型安全地收敛到 u64，避免 Linux/macOS 位宽差异。
    fn bytes<T: TryInto<u64>>(value: T) -> u64 {
        value.try_into().ok().unwrap_or(u64::MAX)
    }

    pub fn usage(path: &Path) -> Result<DiskUsage, String> {
        let raw = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "路径包含 NUL 字节".to_string())?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(raw.as_ptr(), &mut stat) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let frsize = if stat.f_frsize == 0 {
            bytes(stat.f_bsize)
        } else {
            bytes(stat.f_frsize)
        };
        let total = bytes(stat.f_blocks).saturating_mul(frsize);
        let available = bytes(stat.f_bavail).saturating_mul(frsize);
        Ok(DiskUsage {
            total,
            used: total.saturating_sub(available),
            available,
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::DiskUsage;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    pub fn usage(path: &Path) -> Result<DiskUsage, String> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut available = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(DiskUsage {
            total,
            used: total.saturating_sub(available),
            available,
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::DiskUsage;
    use std::path::Path;

    pub fn usage(_path: &Path) -> Result<DiskUsage, String> {
        Err("当前平台不支持磁盘容量统计".to_string())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_positive_total_for_current_dir() {
        let usage = super::usage(&std::env::current_dir().unwrap()).unwrap();
        assert!(usage.total > 0, "total={}", usage.total);
        assert!(usage.available <= usage.total);
        assert_eq!(usage.used, usage.total.saturating_sub(usage.available));
    }
}
