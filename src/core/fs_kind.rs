//! 文件系统类型判定：一条路径落在本机磁盘上，还是落在网络 / 用户态挂载上。
//!
//! 软链接本身没有「远程 / 本地」属性，能判定的是它**指向的路径**位于哪个挂载点。
//! 这件事只对媒体库有意义：媒体库是**主动遍历**，跟随一条指向 rclone / NFS / SMB
//! 的链接会把整棵远程树拖进索引 —— NAS 上单次 readdir 数百毫秒、对象存储按请求
//! 计费、离线目标还会把扫描卡在超时上。文件管理不受影响：那是用户显式点击，
//! 跟随远程链接正是那里的需求（见 `[system].follow_symlinks`）。
//!
//! 判定按平台分级：
//!
//! - Linux / Android：解析 `/proc/self/mountinfo`，取最长前缀挂载点的 fstype；
//! - macOS：`statfs` 的 `f_fstypename`；
//! - Windows：`GetDriveTypeW`，WinFsp 这类伪装成固定盘的用户态文件系统再用
//!   卷文件系统名补判。
//!
//! 两条保守原则：**探测不到挂载信息时按远程处理**（`probe` 返回 `None`）；拿到的
//! fstype 不认识时按本地处理（未知类型绝大多数是本地块设备，网络文件系统种类有限
//! 且都已在名单里）。前者防的是「权限/环境异常时乱穿」，后者防的是「陌生分区上的
//! 本地链接莫名其妙失效」。

use std::path::{Component, Path, PathBuf};

/// `path` 是否位于远程（网络 / 用户态）文件系统上。探测失败时保守返回 `true`。
pub fn is_remote_path(path: &Path) -> bool {
    probe(path).unwrap_or(true)
}

/// 挂载点按文件系统类型判远程。`fstype` 为空（解析异常）时也按远程处理。
fn is_remote_fstype(raw: &str) -> bool {
    let kind = raw.trim().to_ascii_lowercase();
    if kind.is_empty() {
        return true;
    }
    // 走 FUSE 但属于本地磁盘 / 本地会话的几种，先摘出来：
    // fuseblk 是 ntfs-3g、VeraCrypt 这类块设备驱动；gvfsd-fuse / portal 是桌面
    // 文件选择器，lxcfs 是容器信息视图 —— 都不含需要排除的远程内容。
    if matches!(
        kind.as_str(),
        "fuseblk" | "fuse.gvfsd-fuse" | "fuse.portal" | "fuse.lxcfs"
    ) {
        return false;
    }
    // 其余 fuse.* 一律当远程：rclone / sshfs / s3fs / gcsfuse / davfs2 都长这样，
    // 白名单会永远漏掉下一个。
    if kind.starts_with("fuse.") {
        return true;
    }
    matches!(
        kind.as_str(),
        "nfs"
            | "nfs4"
            | "cifs"
            | "smb"
            | "smb3"
            | "smbfs"
            | "davfs"
            | "davfs2"
            | "webdav"
            | "webdavs"
            | "9p"
            | "ceph"
            | "glusterfs"
            | "afs"
            | "afpfs"
            | "s3fs"
            | "gcsfuse"
            | "sshfs"
            | "rclone"
            | "winfsp"
            | "macfuse"
            | "osxfuse"
            | "drvfs"
            | "virtiofs"
            | "lustre"
            | "beegfs"
            | "gpfs"
    )
}

/// 词法绝对化 + 折叠 `.` / `..`。**不做 canonicalize**：那会解析整条路径上的
/// 链接，可能正好踩进要避开的远程目录。
pub(crate) fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                // 根与盘符是锚点，不能被 `..` 顶掉
                Some(Component::RootDir) | Some(Component::Prefix(_)) | None => {}
                Some(_) => {
                    parts.pop();
                }
            },
            other => parts.push(other),
        }
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part.as_os_str());
    }
    Some(out)
}

// ==========================================
// Linux / Android
// ==========================================

#[cfg(any(target_os = "linux", target_os = "android"))]
struct MountEntry {
    point: PathBuf,
    fstype: String,
}

/// `/proc/self/mountinfo` 的一行：字段以空格分隔，`-` 之后才是 fstype / source。
///
/// 形如：
/// `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext4 /dev/root rw`
///
/// 挂载点里的空格等字符被转义成 `\040` 这类八进制，必须还原后才能做前缀匹配。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() < 6 {
            continue;
        }
        let Some(sep) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if sep + 1 >= fields.len() {
            continue;
        }
        out.push(MountEntry {
            point: PathBuf::from(unescape_mount_field(fields[4])),
            fstype: fields[sep + 1].to_string(),
        });
    }
    out
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn unescape_mount_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // 只处理内核约定的三个八进制转义：空格 / 制表 / 换行 / 反斜杠
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let digits = &raw[i + 1..i + 4];
            if let Ok(code) = u8::from_str_radix(digits, 8) {
                out.push(code);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn mount_table() -> std::sync::Arc<Vec<MountEntry>> {
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::{Duration, Instant};

    /// 挂载表变化很慢，30 秒足够新挂上的 rclone 被识别到，又不至于每个链接都读一次
    const TTL: Duration = Duration::from_secs(30);

    /// 缓存单元：`(读取时刻, 表)`
    type MountCacheCell = Mutex<Option<(Instant, Arc<Vec<MountEntry>>)>>;

    static CACHE: LazyLock<MountCacheCell> = LazyLock::new(|| Mutex::new(None));

    let mut guard = CACHE.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((at, table)) = guard.as_ref()
        && at.elapsed() < TTL
    {
        return Arc::clone(table);
    }
    let table = Arc::new(
        std::fs::read_to_string("/proc/self/mountinfo")
            .map(|text| parse_mountinfo(&text))
            .unwrap_or_default(),
    );
    *guard = Some((Instant::now(), Arc::clone(&table)));
    table
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn probe(path: &Path) -> Option<bool> {
    let abs = lexical_absolute(path)?;
    let table = mount_table();
    if table.is_empty() {
        return None;
    }
    // 最长前缀匹配：嵌套挂载（挂载点里再挂一个）必须取里面那一层
    let mut best: Option<&MountEntry> = None;
    for entry in table.iter() {
        if !abs.starts_with(&entry.point) {
            continue;
        }
        let deeper = best
            .is_none_or(|cur| entry.point.components().count() > cur.point.components().count());
        if deeper {
            best = Some(entry);
        }
    }
    best.map(|entry| is_remote_fstype(&entry.fstype))
}

// ==========================================
// macOS
// ==========================================

#[cfg(target_os = "macos")]
fn probe(path: &Path) -> Option<bool> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs 只写 buf，路径以 NUL 结尾；失败返回非 0，此时不读 buf
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    // SAFETY: 内核保证 f_fstypename 以 NUL 结尾
    let kind = unsafe { CStr::from_ptr(buf.f_fstypename.as_ptr()) };
    Some(is_remote_fstype(&kind.to_string_lossy()))
}

// ==========================================
// Windows
// ==========================================

#[cfg(windows)]
fn probe(path: &Path) -> Option<bool> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;

    let text = path.to_string_lossy();
    // canonicalize 给的是 `\\?\C:\…` 或 `\\?\UNC\server\share`，先剥掉前缀
    let trimmed = text.strip_prefix(r"\\?\").unwrap_or(&text);
    // UNC 本身就是网络路径，不必问盘符
    if trimmed.starts_with(r"\\") {
        return Some(true);
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    // GetDriveTypeW 只认盘符根（`D:\`）
    let root: Vec<u16> = vec![bytes[0] as u16, b':' as u16, b'\\' as u16, 0];

    match unsafe { GetDriveTypeW(root.as_ptr()) } {
        DRIVE_REMOTE => Some(true),
        DRIVE_REMOVABLE | DRIVE_FIXED => {
            // WinFsp（rclone / sshfs-win）默认伪装成固定盘，盘符类型看不出来，
            // 退回卷的文件系统名：`WinFsp`、`FUSE`、`rclone` 都算远程
            let mut name = [0u16; 64];
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    name.as_mut_ptr(),
                    name.len() as u32,
                )
            };
            if ok == 0 {
                return Some(false);
            }
            let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            Some(is_remote_fstype(&String::from_utf16_lossy(&name[..end])))
        }
        _ => None,
    }
}

// ==========================================
// 其它平台
// ==========================================

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn probe(_path: &Path) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_filesystems_are_recognized() {
        for kind in [
            "fuse.rclone",
            "fuse.sshfs",
            "fuse.s3fs",
            "fuse.gcsfuse",
            "nfs",
            "nfs4",
            "cifs",
            "smb3",
            "smbfs",
            "davfs2",
            "9p",
            "ceph",
            "glusterfs",
            "WinFsp",
            "macfuse",
        ] {
            assert!(is_remote_fstype(kind), "{kind} 应判为远程");
        }
    }

    #[test]
    fn local_filesystems_are_not_flagged() {
        for kind in [
            "ext4",
            "xfs",
            "btrfs",
            "zfs",
            "f2fs",
            "vfat",
            "exfat",
            "ntfs3",
            "fuseblk",
            "apfs",
            "tmpfs",
            "overlay",
            "squashfs",
            "fuse.gvfsd-fuse",
        ] {
            assert!(!is_remote_fstype(kind), "{kind} 应判为本地");
        }
    }

    #[test]
    fn unknown_kind_is_treated_as_local_but_empty_is_remote() {
        // 名单外的类型多半是本地区块设备：按本地处理，避免陌生分区上的链接失效
        assert!(!is_remote_fstype("some-new-local-fs"));
        // 空值只可能是解析异常，按远程保守处理
        assert!(is_remote_fstype(""));
        assert!(is_remote_fstype("   "));
    }

    #[cfg(unix)]
    #[test]
    fn lexical_folding_keeps_anchor() {
        let folded = lexical_absolute(&PathBuf::from("/mnt/media/./sub/../photo")).expect("可归一");
        assert_eq!(folded, PathBuf::from("/mnt/media/photo"));
        // `..` 不允许顶掉根
        let folded = lexical_absolute(&PathBuf::from("/../../etc")).expect("可归一");
        assert_eq!(folded, PathBuf::from("/etc"));
    }

    #[cfg(windows)]
    #[test]
    fn lexical_folding_keeps_drive_anchor() {
        let folded =
            lexical_absolute(&PathBuf::from(r"C:\mnt\media\.\sub\..\photo")).expect("可归一");
        assert_eq!(folded, PathBuf::from(r"C:\mnt\media\photo"));
        // `..` 不允许顶掉盘符根
        let folded = lexical_absolute(&PathBuf::from(r"C:\..\..\Windows")).expect("可归一");
        assert_eq!(folded, PathBuf::from(r"C:\Windows"));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn mountinfo_parsing_handles_escapes_and_nesting() {
        let text = concat!(
            "36 35 98:0 / /mnt/my\\040disk rw,noatime master:1 - ext4 /dev/sda1 rw\n",
            "37 36 0:52 / /mnt/rclone rw,nosuid - fuse.rclone rclone: rw\n",
            "38 37 0:53 / /mnt/rclone/inner rw - cifs //nas/share rw\n",
        );
        let table = parse_mountinfo(text);
        assert_eq!(table.len(), 3);
        assert_eq!(table[0].point, PathBuf::from("/mnt/my disk"));
        assert_eq!(table[0].fstype, "ext4");
        assert_eq!(table[1].fstype, "fuse.rclone");
        assert_eq!(table[2].fstype, "cifs");
    }
}
