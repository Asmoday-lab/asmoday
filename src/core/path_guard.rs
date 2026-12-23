//! 挂载点与路径守卫（设计文档 3.2.6 / 3.2.7）。
//!
//! 这里是**所有**文件变更接口的唯一入口校验点，规则集中在此处，避免各 handler
//! 各写一套导致某个接口漏校验：
//!
//! 1. 每个挂载点在启动时（以及配置热重载后）`canonicalize` 一次，存为 `root`；
//!    之后所有归属校验都以它为准。
//! 2. 已存在的路径：`canonicalize` 后再判断是否落在 `root` 之下（跟软链接）。
//! 3. 不存在的目标（新建、复制目标）：**只 `canonicalize` 父目录**，名字单独校验。
//!    严禁对不存在的完整路径直接 `canonicalize`（会 ENOENT）。
//! 4. 防覆盖一律靠平台原子 no-replace 原语，不用 `exists()` 再 `rename()`。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::core::config::Config;
use crate::core::fs::FsError;

/// `.asmoday-part` 临时文件保留标记（设计文档 3.2.6.4）
pub const PART_MARK: &str = ".asmoday-part.";
/// 单段文件名字节上限（多数文件系统的硬上限）
pub const MAX_NAME_BYTES: usize = 255;

// ---------------------------------------------------------------------------
// 挂载点
// ---------------------------------------------------------------------------

/// 对外暴露的挂载点（`GET /api/files/mounts` 的形状，设计文档 6.1）。
#[derive(Debug, Clone, Serialize)]
pub struct MountPoint {
    /// 稳定 id：`m0`、`m1`…，按配置顺序；热重载后同一位置仍是同一 id
    pub id: String,
    pub name: String,
    /// 展示路径（未 canonicalize，便于用户识别原配置）
    pub path: String,
    pub readonly: bool,
    /// 未配置挂载点时退化出来的兜底根（二进制所在目录）
    pub implicit: bool,
    /// 目录当前是否存在（关机拔盘 / 路径写错时为 false，前端置灰）
    pub online: bool,
    /// 软链接目标逃出挂载点时是否继续跟随（`[system].follow_symlinks`，
    /// 设计文档 3.2.7）。false = 逃出即按断链/越界拒绝。
    pub follow_symlinks: bool,
}

/// 挂载点 + 已 canonicalize 的根
#[derive(Debug, Clone)]
pub struct MountEntry {
    pub info: MountPoint,
    pub root: Option<PathBuf>,
}

impl MountEntry {
    pub fn canon_root(&self) -> Result<&PathBuf, FsError> {
        self.root
            .as_ref()
            .ok_or_else(|| FsError::NotFound(format!("挂载点 {} 当前不可用", self.info.name)))
    }

    /// 只读挂载点直接拒绝一切写操作（设计文档 3.2.6 通用前提）
    pub fn ensure_writable(&self) -> Result<(), FsError> {
        if self.info.readonly {
            return Err(FsError::Readonly(format!(
                "挂载点 {} 为只读",
                self.info.name
            )));
        }
        Ok(())
    }
}

/// 一次请求可用的挂载点集合。
#[derive(Debug, Clone)]
pub struct MountSet {
    pub mounts: Vec<MountEntry>,
    pub implicit: bool,
}

impl MountSet {
    /// 默认入口：第一个在线的挂载点
    pub fn default_mount(&self) -> Option<&MountEntry> {
        self.mounts.iter().find(|m| m.root.is_some())
    }

    /// 按 `mount_id` 或展示路径查找
    pub fn find(&self, id_or_path: &str) -> Option<&MountEntry> {
        let needle = id_or_path.trim();
        self.mounts
            .iter()
            .find(|m| m.info.id == needle)
            .or_else(|| {
                self.mounts
                    .iter()
                    .find(|m| paths_equal(&m.info.path, needle))
            })
            .or_else(|| self.find_by_path_text(needle))
    }

    /// 用「绝对路径前缀」反查挂载点（前端只传路径、不传 mount_id 时使用）。
    ///
    /// 注意：这是**纯字符串**匹配，只用于定位挂载点；真正的归属校验仍必须走
    /// `resolve_existing` 的 canonicalize 结果。
    pub fn find_by_path_text(&self, raw: &str) -> Option<&MountEntry> {
        let needle = raw.replace('\\', "/").to_lowercase();
        self.mounts
            .iter()
            .filter(|m| {
                let prefix = m.info.path.trim_end_matches('/').to_lowercase();
                !prefix.is_empty()
                    && (needle == prefix
                        || needle.starts_with(&format!("{prefix}/"))
                        // 兜底：canonical 形式与展示形式不一致（如 Windows 盘符大小写）
                        || m.root.as_ref().is_some_and(|root| {
                            let canon = crate::core::fs::normalize_display(root).to_lowercase();
                            needle == canon || needle.starts_with(&format!("{canon}/"))
                        }))
            })
            .max_by_key(|m| m.info.path.len())
    }

    /// 路径归属哪个挂载点（用于把绝对路径反查成 mount_id）
    pub fn mount_of(&self, canon_path: &Path) -> Option<&MountEntry> {
        self.mounts
            .iter()
            .filter(|m| m.root.as_ref().is_some_and(|root| within(canon_path, root)))
            .max_by_key(|m| m.root.as_ref().map(|r| r.as_os_str().len()).unwrap_or(0))
    }

    pub fn is_readonly(&self, canon_path: &Path) -> bool {
        self.mount_of(canon_path)
            .map(|m| m.info.readonly)
            .unwrap_or(false)
    }
}

/// 依据配置构建挂载点集合。
///
/// - 配置了 `[[system.mounts]]`：只用这些目录；
/// - 未配置（或全部不存在）：退化到二进制所在目录，`implicit = true`。
pub fn load(config: &Config, cwd: &Path) -> MountSet {
    let mut mounts = Vec::new();
    let mut online_any = false;
    // 全局开关（`[system].follow_symlinks`），每个挂载点各存一份，
    // 便于将来按挂载点覆盖时只改这一处取值。
    let follow_symlinks = config.system.follow_symlinks;

    for (index, mount) in config.system.mounts.iter().enumerate() {
        let raw = PathBuf::from(&mount.path);
        // 启动时对每个挂载点根 canonicalize 一次，之后所有校验都以后者为准
        // （设计文档 3.2.6「挂载点根」）；对外也回绝对路径，前端才能直接拿来当 path 用。
        let canonical = std::fs::canonicalize(&raw).ok().filter(|p| p.is_dir());
        if canonical.is_some() {
            online_any = true;
        }
        let display = match &canonical {
            Some(path) => crate::core::fs::normalize_display(path),
            None => crate::core::fs::normalize_display(&raw),
        };
        mounts.push(MountEntry {
            info: MountPoint {
                id: format!("m{index}"),
                name: mount_name(mount.name.as_deref(), &display),
                path: display,
                readonly: mount.readonly,
                implicit: false,
                online: canonical.is_some(),
                follow_symlinks,
            },
            root: canonical,
        });
    }

    // 派生名可能撞车（`D:/Media/电影` 与 `E:/Media/电影`），补序号区分；
    // 显式名在配置校验里已保证唯一，这里只兜派生结果。
    dedupe_mount_names(&mut mounts);

    if !online_any {
        let canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        mounts.push(MountEntry {
            info: MountPoint {
                id: "m0".to_string(),
                name: "Program Directory".to_string(),
                path: crate::core::fs::normalize_display(&canon),
                readonly: false,
                implicit: true,
                online: true,
                follow_symlinks,
            },
            root: Some(canon),
        });
        return MountSet {
            mounts,
            implicit: true,
        };
    }

    MountSet {
        mounts,
        implicit: false,
    }
}

/// 挂载点展示名：显式填了就用，否则从路径末段派生（设计文档 6.1）。
///
/// 用 canonicalize 之后的展示路径，`D:/Media` 与 `d:/media/` 得到同一个名字。
/// 根路径（`/`、`C:/`）没有末段：盘符根保留盘符，其余回退 `Root`；
/// UNC 路径经 `normalize_display` 后是 `UNC/server/share`，末段正好是共享名。
fn mount_name(explicit: Option<&str>, display: &str) -> String {
    if let Some(name) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        return name.to_string();
    }
    let trimmed = display.trim_end_matches('/');
    let tail = trimmed.rsplit('/').next().unwrap_or_default();
    if !tail.is_empty() {
        return tail.to_string();
    }
    if trimmed.ends_with(':') && trimmed.len() <= 3 {
        return trimmed.to_string();
    }
    "Root".to_string()
}

/// 同名挂载点补序号：第二个起叫 `名字 (2)`、`名字 (3)`。
///
/// 只在派生名上生效——显式重名会被配置校验直接拒绝，不会走到这里。
fn dedupe_mount_names(mounts: &mut [MountEntry]) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for mount in mounts.iter_mut() {
        let base = mount.info.name.clone();
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            mount.info.name = format!("{base} ({count})");
        }
    }
}

fn paths_equal(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_lowercase();
    norm(a) == norm(b)
}

// ---------------------------------------------------------------------------
// 路径解析
// ---------------------------------------------------------------------------

/// 允许「经由挂载点内软链接」逃逸时，是否应当放行这次解析。
///
/// 只认一种入口：**用户给的路径字面上就在挂载点内**，且沿途（挂载点根之下）
/// 至少有一段是软链接。直接传挂载点外的绝对路径（`/etc/passwd`、
/// `D:/其他盘/x`）永远不满足前半条，因此配置再宽也进不来 ——
/// 配置放开的仅仅是「链接解析」，不是「任意路径」。
pub fn escaped_via_symlink(candidate: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| escaped_via_symlink_in(candidate, root))
}

/// 单根版本（已持有 `canonical_root` 的调用点用这个，省一次切片构造）。
pub fn escaped_via_symlink_in(candidate: &Path, root: &Path) -> bool {
    lexical_inside(candidate, root) && has_symlink_component(candidate, root)
}

/// 把路径切成「归一化后的段」：统一分隔符、剥掉 Windows 的 `\\?\` 前缀、丢掉空段与 `.`。
///
/// 只做字面比较用，不碰磁盘；段内原始大小写保留，比较时按平台规则处理。
fn path_segments(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text).to_string();
    text.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_string)
        .collect()
}

/// 归一化后的段（就地折叠 `..`）：链接目标里带 `..` 时，字面前缀比较会被骗过，
/// `D:/root/sub/../../../etc` 逐段比前缀仍然是 `D:/root`，必须先折叠再比。
fn folded_segments(path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for segment in path_segments(path) {
        if segment == ".." {
            // 绝对路径的锚（盘符 / 根）不可上跳
            if out.len() > 1 {
                out.pop();
            }
        } else {
            out.push(segment);
        }
    }
    out
}

/// 段的相等判定：Windows 大小写不敏感（`D:/Media` 与 `d:/media` 是同一条），
/// 其它平台按字节比较。
fn same_segment(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// 字面归属判定（不碰磁盘）：`candidate` 是否落在 `root` 之下。
///
/// 不能直接用 `Path::starts_with`：`std::fs::canonicalize` 在 Windows 上回
/// `\\?\C:\...` 前缀形式，而用户/前端传来的是 `C:/...`，逐组件比较必然不匹配。
fn lexical_inside(candidate: &Path, root: &Path) -> bool {
    let cand = folded_segments(candidate);
    let base = folded_segments(root);
    !base.is_empty()
        && cand.len() >= base.len()
        && base
            .iter()
            .zip(cand.iter())
            .all(|(a, b)| same_segment(a, b))
}

/// 归属判定：`candidate` 是否落在 `root` 之下（两者都应是 `canonicalize` 的结果）。
///
/// **不能只用 `Path::starts_with`**：UNC 路径在 Windows 上有两种组件形态 ——
/// `\\?\UNC\srv\share\`（Prefix + RootDir）与 `\\?\UNC\srv\share`（只有 Prefix），
/// 取决于 canonicalize 拿到的是「带尾分隔符的根」还是「字面 UNC 路径」。
/// 只差一个 RootDir 组件，`starts_with` 就会把**同一共享下的所有子路径**判成越权
/// （整棵树点不开、报「路径不在挂载点内」）。段比较会丢掉空段，两种形态都认。
pub fn within(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root) || lexical_inside(candidate, root)
}

/// 沿软链接链走到尽头（最多 32 跳），返回它**本应指向**的字面路径。
///
/// 断链（终点不存在）时同样返回那个字面路径 —— 这正是用来堵「顺着悬空链接
/// 把新文件写到挂载点外」的关键：FileBrowser 的 `within()` 对悬空链接也逐跳
/// 跟随，按它指向的位置判定归属，而不是「解析失败就放行」。
fn resolve_link_chain(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        let Ok(target) = std::fs::read_link(&current) else {
            return current;
        };
        current = if target.is_absolute() {
            target
        } else {
            match current.parent() {
                Some(parent) => parent.join(&target),
                None => target,
            }
        };
    }
    current
}

/// 从挂载点根开始逐段下探，任一段是链接即返回 true。
///
/// 用于区分「链接逃逸」与「路径穿越」：只有前者在 `follow_symlinks` 打开时放行。
fn has_symlink_component(candidate: &Path, root: &Path) -> bool {
    let cand = path_segments(candidate);
    let base = path_segments(root);
    if base.is_empty() || cand.len() <= base.len() {
        return false;
    }
    let mut cursor = root.to_path_buf();
    for segment in &cand[base.len()..] {
        cursor.push(segment);
        if std::fs::symlink_metadata(&cursor)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// 解析一个**已存在**的路径（绝对路径或相对挂载点根的相对路径），
/// 返回 canonicalize 后的真实路径。
///
/// `[system].follow_symlinks = true` 时，经由挂载点内软链接逃出去的路径不再报错，
/// 但**保留链接前缀**返回（不返回目标真实路径）—— 前端后续请求仍以链接路径寻址，
/// 否则下一次请求会带着挂载点外的绝对路径回来，被第一道闸直接拒掉。
/// canonicalize 失败时区分「不存在」与「无权限」：后者必须报 403，
/// 不能因为一律映射成 NotFound 而误导用户以为目录被删了。
fn canonicalize_or_err(path: &Path, raw: &str, label: &str) -> Result<PathBuf, FsError> {
    std::fs::canonicalize(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            FsError::Forbidden(format!("{label}：{raw}（权限不足，拒绝访问）"))
        } else {
            FsError::NotFound(format!("{label}：{raw}"))
        }
    })
}

pub fn resolve_existing(mount: &MountEntry, raw: &str) -> Result<PathBuf, FsError> {
    let root = mount.canon_root()?;
    let candidate = absolute(mount, raw)?;
    let canon = canonicalize_or_err(&candidate, raw, "路径不存在")?;
    if within(&canon, root) {
        return Ok(canon);
    }
    if mount.info.follow_symlinks && escaped_via_symlink_in(&candidate, root) {
        return Ok(candidate);
    }
    // 区分两种逃逸：本身是软链接（目标在挂载点外）单独报 E_SYMLINK_ESCAPE，
    // 其余（含中间路径段是软链接）统一按 ../ 穿越处理（设计文档 3.2.7 / 6.6）。
    let via_symlink = std::fs::symlink_metadata(&candidate)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false);
    Err(if via_symlink {
        FsError::SymlinkEscape("软链接指向挂载点外".to_string())
    } else {
        FsError::PathTraversal("该路径不在挂载点内（可能经软链接逃逸）".to_string())
    })
}

/// 解析一个存在的路径，但**不跟随最后一段**（属性页 / 列表用 lstat，设计文档 3.2.7）。
///
/// 只 canonicalize 父目录，最后一段原样保留 —— 这样软链接本身能被 lstat 看到，
/// 断链也能查询属性（普通 `canonicalize` 会直接 ENOENT）。
pub fn resolve_existing_nofollow(mount: &MountEntry, raw: &str) -> Result<PathBuf, FsError> {
    let root = mount.canon_root()?;
    let candidate = absolute(mount, raw)?;
    let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name()) else {
        return Err(FsError::BadRequest("path 缺少文件名".to_string()));
    };
    let parent_canon = canonicalize_or_err(parent, raw, "路径不存在")?;
    if !within(&parent_canon, root) {
        // 父目录经软链接逃出挂载点：配置允许时继续按**链接前缀**寻址
        // （最后一段仍不跟随，删除/重命名作用于链接路径本身指向的条目）。
        if mount.info.follow_symlinks && escaped_via_symlink_in(parent, root) {
            std::fs::symlink_metadata(&candidate)
                .map_err(|_| FsError::NotFound(format!("路径不存在：{raw}")))?;
            return Ok(candidate);
        }
        return Err(FsError::PathTraversal("该路径不在挂载点内".to_string()));
    }
    let path = parent_canon.join(name);
    std::fs::symlink_metadata(&path)
        .map_err(|_| FsError::NotFound(format!("路径不存在：{raw}")))?;
    Ok(path)
}

/// 解析「父目录已存在 + 子名待创建」的目标（新建 / 复制目标）。
///
/// 只 canonicalize 父目录；名字做纯字符串校验，不碰磁盘。
pub fn resolve_child(mount: &MountEntry, parent: &str, name: &str) -> Result<PathBuf, FsError> {
    let root = mount.canon_root()?;
    validate_name(name)?;

    let parent_raw = absolute(mount, parent)?;
    let parent_canon = canonicalize_or_err(&parent_raw, parent, "目录不存在")?;
    if !within(&parent_canon, root) {
        if mount.info.follow_symlinks
            && escaped_via_symlink_in(&parent_raw, root)
            && parent_canon.is_dir()
        {
            // 目标目录经软链接逃出挂载点：仍以链接前缀拼出待创建路径
            return Ok(parent_raw.join(name));
        }
        return Err(FsError::PathTraversal("目标目录不在挂载点内".to_string()));
    }
    if !parent_canon.is_dir() {
        return Err(FsError::BadRequest(
            "目标是文件，不能作为父目录".to_string(),
        ));
    }
    let target = parent_canon.join(name);
    ensure_child_link_safe(&target, root)?;
    Ok(target)
}

/// 待创建路径的最后一段若**已经存在且是软链接**，必须再判一次归属。
///
/// `resolve_child` 只 canonicalize 了父目录，名字本身不碰磁盘。父目录在挂载点内、
/// 名字恰好是一个指向外面的链接（尤其是**悬空**链接，`canonicalize` 会直接
/// ENOENT 被当成「新建」）时，`touch` / 上传 / 覆盖写会顺着链接落到挂载点外。
/// 这一条与 `follow_symlinks` 无关：配置放开的是「读链接」，不是「借链接写到外面」
/// —— 无论配置如何，链接目标不在本挂载点内一律拒绝写入。
fn ensure_child_link_safe(target: &Path, root: &Path) -> Result<(), FsError> {
    let Ok(meta) = std::fs::symlink_metadata(target) else {
        // 不存在：正常新建，没有链接可跟
        return Ok(());
    };
    if !meta.file_type().is_symlink() {
        return Ok(());
    }
    let resolved = resolve_link_chain(target);
    // `follow_symlinks` 只放开「读链接」，不放行「借链接写到外面」：
    // 最后一段是软链接时，写入一律要求链接目标仍在本挂载点内，
    // 否则 touch / 上传 / WebDAV PUT 会顺着指向外部的链接落盘越界。
    if lexical_inside(&resolved, root) {
        return Ok(());
    }
    Err(FsError::SymlinkEscape(
        "目标是一个指向挂载点外的软链接，已拒绝写入".to_string(),
    ))
}

/// 把用户传入的路径变成绝对路径：绝对路径原样，相对路径按挂载点根拼接。
fn absolute(mount: &MountEntry, raw: &str) -> Result<PathBuf, FsError> {
    let trimmed = raw.trim();
    if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(FsError::BadRequest("path 含非法字符".to_string()));
    }

    // 第一道闸：显式拒绝任何 ../ 上跳
    for component in Path::new(trimmed).components() {
        if matches!(component, Component::ParentDir) {
            return Err(FsError::PathTraversal(
                "禁止使用 ../ 进行路径穿越".to_string(),
            ));
        }
    }

    if trimmed.is_empty() {
        return mount.canon_root().cloned();
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        return Ok(path);
    }
    // 相对路径：既可能是「挂载点内的相对段」，也可能是「展示路径的前缀形式」，
    // 统一按挂载点根拼接（前端一律传绝对路径，这里只是兜底）
    Ok(mount.canon_root()?.join(path))
}

// ---------------------------------------------------------------------------
// 名称校验（设计文档 3.2.6.1）
// ---------------------------------------------------------------------------

/// 单段文件名校验。任何一条不满足都直接拒绝，不做「自动纠正」。
pub fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() {
        return Err(FsError::BadRequest("名称不能为空".to_string()));
    }
    if name == "." || name == ".." {
        return Err(FsError::BadRequest("名称不能是 . 或 ..".to_string()));
    }
    if name.contains('\0') || name.chars().any(|c| c.is_control()) {
        return Err(FsError::BadRequest("名称含控制字符".to_string()));
    }
    if name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(FsError::BadRequest(
            "名称不能包含 / \\ : * ? \" < > |".to_string(),
        ));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(FsError::BadRequest(
            "名称不能以空格或点结尾（Windows 会静默截断）".to_string(),
        ));
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(FsError::BadRequest(format!(
            "名称超过 {MAX_NAME_BYTES} 字节"
        )));
    }
    if is_reserved_device_name(name) {
        return Err(FsError::BadRequest(
            "该名称是 Windows 保留设备名".to_string(),
        ));
    }
    if name.contains(PART_MARK) {
        return Err(FsError::BadRequest(
            "包含保留标记 .asmoday-part".to_string(),
        ));
    }
    Ok(())
}

/// Windows 保留设备名（带扩展名同样保留：`CON.txt` 也不可创建）
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

/// 是否为运行期生成的 `.asmoday-part` 临时文件（列表过滤 + 启动清理共用）
pub fn is_part_file(name: &str) -> bool {
    let Some(index) = name.rfind(PART_MARK) else {
        return false;
    };
    let suffix = &name[index + PART_MARK.len()..];
    suffix.len() == 8
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 整条路径的最后一段是否为临时文件。
///
/// 设计文档 3.2.6.4（v3.4.0）：临时文件除列表过滤外，**不可预览/下载**——
/// raw / text / thumb 三个字节出口都要在解析完路径后拦一道。
pub fn is_part_path(path: &Path) -> bool {
    path.file_name()
        .map(|name| is_part_file(&name.to_string_lossy()))
        .unwrap_or(false)
}

/// 生成 `.asmoday-part` 临时文件名（8 位 CSPRNG 随机码）
pub fn part_name(original: &str) -> String {
    use rand::Rng as _;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    let mut suffix = String::with_capacity(8);
    for _ in 0..8 {
        suffix.push(ALPHABET[rng.random_range(0..ALPHABET.len())] as char);
    }
    format!("{original}{PART_MARK}{suffix}")
}

// ---------------------------------------------------------------------------
// 原子落盘原语（设计文档 1.4 第 4 条）
// ---------------------------------------------------------------------------

/// 移动并**保证不覆盖**：目标已存在时返回 `FsError::Conflict`。
///
/// - Windows：`MoveFileExW` 不带 `MOVEFILE_REPLACE_EXISTING`；
/// - Linux：`renameat2(RENAME_NOREPLACE)`，内核不支持时退化为硬链接占位；
/// - 其它平台：先 `symlink_metadata` 检查再 `rename`（非原子，已在文档标注）。
pub fn rename_no_replace(from: &Path, to: &Path) -> Result<(), FsError> {
    if symlink_exists(to) {
        return Err(FsError::Conflict(format!(
            "目标已存在：{}",
            crate::core::fs::normalize_display(to)
        )));
    }

    match platform_rename_no_replace(from, to) {
        Ok(()) => Ok(()),
        Err(err) if is_already_exists(&err) => Err(FsError::Conflict(format!(
            "目标已存在：{}",
            crate::core::fs::normalize_display(to)
        ))),
        Err(err) => Err(crate::core::fs::map_io_error(&err, "重命名失败")),
    }
}

/// 覆盖式移动（仅在 `on_conflict=overwrite` 且目标确为文件时使用）
pub fn rename_replace(from: &Path, to: &Path) -> Result<(), FsError> {
    std::fs::rename(from, to).map_err(|e| crate::core::fs::map_io_error(&e, "替换失败"))
}

/// 用 `lstat` 判断是否存在（不跟随软链接）
pub fn symlink_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn is_already_exists(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    // Windows 目标存在时返回 ERROR_ALREADY_EXISTS(183) / ERROR_FILE_EXISTS(80)
    matches!(err.raw_os_error(), Some(80) | Some(183) | Some(17))
}

#[cfg(windows)]
fn platform_rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // MOVEFILE_WRITE_THROUGH = 0x8；刻意不带 MOVEFILE_REPLACE_EXISTING
    let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x8) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn platform_rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const AT_FDCWD: i64 = -100;
    const RENAME_NOREPLACE: i64 = 1;

    // musl 不导出 renameat2 包装函数（glibc 才有），改走 syscall(2)——
    // musl 与 glibc 都导出 syscall。系统调用号按内核 ABI 取：
    // x86_64=316、aarch64/riscv64=276。
    unsafe extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }

    #[cfg(target_arch = "x86_64")]
    const SYS_RENAMEAT2: i64 = 316;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SYS_RENAMEAT2: i64 = 276;

    let from_c = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let to_c = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;

    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ))]
    let rc = unsafe {
        syscall(
            SYS_RENAMEAT2,
            AT_FDCWD,
            from_c.as_ptr(),
            AT_FDCWD,
            to_c.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    // 未知架构：直接走 ENOSYS 降级路径
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )))]
    let rc: i64 = {
        let _ = (&from_c, &to_c);
        -1
    };

    if rc == 0 {
        return Ok(());
    }
    // 未知架构时未真正发起系统调用，直接按 ENOSYS 处理；
    // 已知架构时取真实 errno。
    let err = if cfg!(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )) {
        std::io::Error::last_os_error()
    } else {
        std::io::Error::from_raw_os_error(38) // ENOSYS
    };
    // 老内核 / 不支持的 FS：退回「硬链接占位 + 删除源」，链接本身是原子的
    if matches!(
        err.raw_os_error(),
        Some(38) /* ENOSYS */ | Some(22) /* EINVAL */
    ) {
        return hard_link_or_rename(from, to);
    }
    Err(err)
}

/// `renameat2(RENAME_NOREPLACE)` 不可用时的降级链。
///
/// 1. 优先「硬链接占位 + 删源」（链接本身原子，不覆盖已有目标）；
/// 2. 文件系统不支持硬链接时（Android 共享存储 sdcardfs / FUSE / FAT 等，
///    实测 sdcardfs 上 `link` 返回 `EPERM`），退回「存在性预检 + 普通
///    `rename`」——与 FileBrowser 的改名策略一致（先查目标再 `os.Rename`）。
///    单管理员场景下预检与改名之间的极小竞态窗口可接受（设计文档「已知限制」）。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn hard_link_or_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    hard_link_or_rename_with(from, to, fs_hard_link)
}

/// 普通硬链接的一层函数指针包装：直接把 `std::fs::hard_link` 当高阶函数
/// 传入泛型会触发 `FnOnce is not general enough` 编译错误。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn fs_hard_link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

/// 可注入 `link` 实现的核心逻辑，便于单测模拟「文件系统拒绝硬链接」。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn hard_link_or_rename_with(
    from: &Path,
    to: &Path,
    link: fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match link(from, to) {
        Ok(()) => std::fs::remove_file(from),
        Err(err) if is_already_exists(&err) => Err(err),
        // 链接被拒（不支持硬链接）：先查目标是否已存在，再走普通 rename。
        // 预检若发现已存在仍报冲突；其余错误交给 rename 如实报出。
        Err(_) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            std::fs::rename(from, to)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn platform_rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    // macOS / 其它：RENAME_EXCL 未逐个平台声明，先做存在性检查再改名。
    // 单管理员场景下这个竞态窗口可以接受（已写入文档「已知限制」）。
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(from, to)
}

// ---------------------------------------------------------------------------
// 自动命名（`on_conflict=rename`，设计文档 3.2.6.3）
// ---------------------------------------------------------------------------

/// 把名字拆成「基础名 + 扩展名」。
///
/// - `file.tar.gz` → (`file.tar`, `.gz`)
/// - `.env` → (`.env`, "")（隐藏文件视为无扩展名，不产生尾部点）
/// - `README` → (`README`, "")
pub fn split_name(name: &str) -> (String, String) {
    if name.starts_with('.') && !name[1..].contains('.') {
        return (name.to_string(), String::new());
    }
    match name.rfind('.') {
        Some(index) if index > 0 => (name[..index].to_string(), name[index..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

/// 生成带序号的名字：`基础名 (n).扩展名`，n 从 1 开始。
///
/// 结果按 UTF-8 字符边界截断基础名，保证单段不超过 `MAX_NAME_BYTES`。
pub fn numbered_name(base: &str, ext: &str, n: usize) -> String {
    let suffix = format!(" ({n}){ext}");
    let budget = MAX_NAME_BYTES.saturating_sub(suffix.len());
    let mut stem = base.to_string();
    if stem.len() > budget {
        stem = truncate_utf8(&stem, budget);
    }
    format!("{stem}{suffix}")
}

/// 按字符边界截断到最多 `bytes` 字节
fn truncate_utf8(input: &str, bytes: usize) -> String {
    if input.len() <= bytes {
        return input.to_string();
    }
    let mut end = bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub(id: &str, name: &str) -> MountEntry {
        MountEntry {
            info: MountPoint {
                id: id.to_string(),
                name: name.to_string(),
                path: String::new(),
                readonly: false,
                implicit: false,
                online: true,
                follow_symlinks: true,
            },
            root: None,
        }
    }

    #[test]
    fn mount_name_falls_back_to_last_segment() {
        assert_eq!(mount_name(None, "/mnt/nas"), "nas");
        assert_eq!(mount_name(None, "/mnt/nas/"), "nas");
        assert_eq!(mount_name(None, "D:/Media"), "Media");
        assert_eq!(mount_name(None, "D:/"), "D:");
        assert_eq!(mount_name(None, "/"), "Root");
        assert_eq!(mount_name(None, "//server/share"), "share");
        assert_eq!(mount_name(Some(" 我的电影 "), "/mnt/nas"), "我的电影");
        // 空白等同未填，不写进 UI
        assert_eq!(mount_name(Some("   "), "/mnt/nas"), "nas");
    }

    /// UNC 共享根的两种组件形态（带 / 不带尾分隔符）必须都认子路径。
    ///
    /// Windows 实测：`canonicalize("Z:/")` → `\\?\UNC\srv\share\`（Prefix + RootDir），
    /// 而 `canonicalize("\\srv\share")` → `\\?\UNC\srv\share`（只有 Prefix）。
    /// 后者配 `Path::starts_with` 会把共享下**每个**子目录判成越权。
    #[test]
    fn within_accepts_both_unc_root_shapes() {
        let with_root = Path::new(r"\\?\UNC\srv\share\");
        let bare_root = Path::new(r"\\?\UNC\srv\share");
        let child = Path::new(r"\\?\UNC\srv\share\dir\file.txt");

        assert!(within(child, with_root));
        assert!(within(child, bare_root));

        // 只按段比较，不能放松到「同名前缀」或「同服务器其它共享」
        assert!(!within(Path::new(r"\\?\UNC\srv\share2\dir"), bare_root));
        assert!(!within(Path::new(r"\\?\UNC\srv\other\dir"), bare_root));
        assert!(!within(Path::new(r"\\?\UNC\srv"), bare_root));
        assert!(!within(bare_root, child));
    }

    #[test]
    fn duplicate_derived_names_get_a_suffix() {
        let mut mounts = vec![stub("m0", "电影"), stub("m1", "电影"), stub("m2", "电影")];
        dedupe_mount_names(&mut mounts);
        assert_eq!(mounts[0].info.name, "电影");
        assert_eq!(mounts[1].info.name, "电影 (2)");
        assert_eq!(mounts[2].info.name, "电影 (3)");
    }

    #[test]
    fn rejects_dangerous_names() {
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "C:x",
            "a*b",
            "a?b",
            "a|b",
            "a\"b",
            "a<b",
            "a>b",
            "trail ",
            "trail.",
            "CON",
            "con.txt",
            "LPT1",
            "a\0b",
            "x.asmoday-part.abc12345",
        ] {
            assert!(validate_name(name).is_err(), "{name} 应被拒绝");
        }
    }

    #[test]
    fn accepts_normal_names() {
        for name in [
            "a.txt",
            "照片 2024",
            ".env",
            "归档.tar.gz",
            "a..b",
            "COM10",
            "NULx",
        ] {
            assert!(validate_name(name).is_ok(), "{name} 应被接受");
        }
    }

    #[test]
    fn splits_names_without_trailing_dot() {
        assert_eq!(split_name("file.tar.gz"), ("file.tar".into(), ".gz".into()));
        assert_eq!(split_name(".env"), (".env".into(), "".into()));
        assert_eq!(split_name("README"), ("README".into(), "".into()));
        assert_eq!(split_name("a.txt"), ("a".into(), ".txt".into()));
    }

    #[test]
    fn numbered_names_keep_extension() {
        assert_eq!(numbered_name("file.tar", ".gz", 1), "file.tar (1).gz");
        assert_eq!(numbered_name(".env", "", 2), ".env (2)");
        let long = "汉".repeat(200);
        let result = numbered_name(&long, ".mp4", 999);
        assert!(result.len() <= MAX_NAME_BYTES, "超长名必须被截断");
        assert!(result.ends_with(" (999).mp4"));
        // 不能截出半个多字节字符
        assert!(result.chars().all(|c| c == '汉' || c.is_ascii()));
    }

    #[test]
    fn detects_part_files() {
        assert!(is_part_file("movie.mp4.asmoday-part.a1b2c3d4"));
        assert!(!is_part_file("movie.mp4.asmoday-part.A1B2C3D4"));
        assert!(!is_part_file("movie.mp4.asmoday-part.a1b2c3d"));
        assert!(!is_part_file("movie.mp4"));
    }

    #[test]
    fn part_path_checks_last_segment() {
        // 整条路径只看最后一段：临时文件不可预览/下载（设计文档 3.2.6.4，v3.4.0）
        assert!(is_part_path(Path::new(
            "/mnt/a/movie.mp4.asmoday-part.a1b2c3d4"
        )));
        assert!(is_part_path(Path::new("movie.mp4.asmoday-part.a1b2c3d4")));
        assert!(!is_part_path(Path::new("/mnt/a/movie.mp4")));
        // 临时文件所在目录本身不受影响
        assert!(!is_part_path(Path::new(
            "/mnt/x.asmoday-part.a1b2c3d4/movie.mp4"
        )));
    }

    #[test]
    fn part_name_is_random_and_marked() {
        let a = part_name("x.bin");
        let b = part_name("x.bin");
        assert!(is_part_file(&a) && is_part_file(&b));
        assert_ne!(a, b);
    }
}

/// 软链接逃逸放行（`[system].follow_symlinks`）的行为测试。
///
/// 需要真实的目录链接：Windows 上优先建符号链接（要特权），失败退回 junction
/// （junction 在 Rust 里同样被识别为 reparse point / 链接）；两者都建不出来时
/// 直接跳过，避免在没有权限的 CI 上假失败。
#[cfg(test)]
mod symlink_escape_tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("asmoday-pg-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建立测试目录");
        std::fs::canonicalize(&dir).expect("canonicalize 测试目录")
    }

    /// 建目录链接；返回是否成功（失败视为环境不支持，测试跳过）
    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            // 符号链接要 SeCreateSymbolicLink 特权；建不出来就退回 junction
            std::os::windows::fs::symlink_dir(target, link).is_ok()
                || std::process::Command::new("cmd")
                    .arg("/C")
                    .arg("mklink")
                    .arg("/J")
                    .arg(link)
                    .arg(target)
                    .output()
                    .map(|out| out.status.success())
                    .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    fn mount_at(root: &Path, follow: bool) -> MountEntry {
        MountEntry {
            info: MountPoint {
                id: "m0".to_string(),
                name: "test".to_string(),
                path: crate::core::fs::normalize_display(root),
                readonly: false,
                implicit: false,
                online: true,
                follow_symlinks: follow,
            },
            root: Some(root.to_path_buf()),
        }
    }

    #[test]
    fn direct_outside_path_is_always_rejected() {
        let root = unique_dir("direct");
        let mount = mount_at(&root, true);
        let outside = if cfg!(windows) {
            "C:/Windows/System32"
        } else {
            "/etc"
        };
        let err = resolve_existing(&mount, outside).unwrap_err();
        assert!(
            matches!(err, FsError::PathTraversal(_) | FsError::SymlinkEscape(_)),
            "直接传挂载点外的绝对路径必须拒绝，实得 {err:?}"
        );
        // 放宽开关也不能靠「父目录 + 名字」的口子溜进去
        let child = resolve_child(&mount, outside, "evil.txt");
        assert!(child.is_err(), "外部绝对路径不能当父目录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn escape_followed_only_when_enabled() {
        let base = unique_dir("escape");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("note.txt"), b"hi").unwrap();
        let link = root.join("link");
        if !link_dir(&outside, &link) {
            eprintln!("skipping: this environment cannot create directory links");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let raw = format!(
            "{}/link/note.txt",
            crate::core::fs::normalize_display(&root)
        );

        // 放宽：保留链接前缀返回，后续请求才不会带着挂载点外的真实路径回来
        let open = mount_at(&root, true);
        let resolved = resolve_existing(&open, &raw).expect("follow_symlinks=true 应放行");
        assert_eq!(
            crate::core::fs::normalize_display(&resolved),
            raw,
            "必须保留链接前缀寻址（不能返回挂载点外的真实路径）"
        );

        // 严格：维持旧边界
        let strict = mount_at(&root, false);
        let err = resolve_existing(&strict, &raw).unwrap_err();
        assert!(
            matches!(err, FsError::PathTraversal(_) | FsError::SymlinkEscape(_)),
            "follow_symlinks=false 必须拒绝，实得 {err:?}"
        );

        // 链接本身：两种模式都能 lstat（删除/重命名作用于链接）
        let link_raw = format!("{}/link", crate::core::fs::normalize_display(&root));
        assert_eq!(
            crate::core::fs::normalize_display(
                &resolve_existing_nofollow(&strict, &link_raw).unwrap()
            ),
            link_raw,
            "链接本身按 lstat 解析：删除/重命名作用于链接"
        );

        // 逃逸目录内新建：放宽时给「链接前缀 + 名字」，严格时拒绝
        let link_dir_raw = format!("{}/link", crate::core::fs::normalize_display(&root));
        assert_eq!(
            crate::core::fs::normalize_display(
                &resolve_child(&open, &link_dir_raw, "new.txt").unwrap()
            ),
            format!("{link_dir_raw}/new.txt")
        );
        assert!(resolve_child(&strict, &link_dir_raw, "new.txt").is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 最后一段本身是逃逸链接：新建 / 覆盖写必须按链接目标判归属，不能只看父目录。
    #[test]
    fn child_that_is_an_escaping_link_is_rejected_for_writes() {
        let base = unique_dir("child-link");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.join("link");
        if !link_dir(&outside, &link) {
            eprintln!("skipping: this environment cannot create directory links");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let root_raw = crate::core::fs::normalize_display(&root);
        let strict = mount_at(&root, false);
        let err = resolve_child(&strict, &root_raw, "link").unwrap_err();
        assert!(
            matches!(err, FsError::SymlinkEscape(_)),
            "同名的逃逸链接必须拒绝写入，实得 {err:?}"
        );

        // 普通新名字不受影响
        assert!(resolve_child(&strict, &root_raw, "fresh.txt").is_ok());
        // 放宽模式同样拒绝：follow_symlinks 放开的是「读链接」，
        // 不放行「借链接写到外面」（安全审查 2026-11-02 收紧）
        let open = mount_at(&root, true);
        let err = resolve_child(&open, &root_raw, "link").unwrap_err();
        assert!(
            matches!(err, FsError::SymlinkEscape(_)),
            "放宽模式也必须拒绝借逃逸链接写入，实得 {err:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 悬空链接（终点不存在）同样要按它**指向的位置**判定，否则新建会写到外面。
    #[cfg(not(windows))]
    #[test]
    fn dangling_link_cannot_be_a_write_target() {
        let base = unique_dir("dangling");
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let link = root.join("escape.txt");
        // 相对目标 + `..`：字面前缀比较会被骗过，必须先折叠
        std::os::unix::fs::symlink("../../etc/asmoday-escape.txt", &link).unwrap();

        let strict = mount_at(&root, false);
        let err = resolve_child(
            &strict,
            &crate::core::fs::normalize_display(&root),
            "escape.txt",
        )
        .unwrap_err();
        assert!(
            matches!(err, FsError::SymlinkEscape(_)),
            "悬空的外向链接必须拒绝写入，实得 {err:?}"
        );

        // 指向挂载点内部的悬空链接仍可写（链接本身合法）
        let inner = root.join("inner.txt");
        std::os::unix::fs::symlink("inside-not-created-yet.txt", &inner).unwrap();
        assert!(
            resolve_child(
                &strict,
                &crate::core::fs::normalize_display(&root),
                "inner.txt"
            )
            .is_ok()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

/// `renameat2` 不可用时的降级链测试（仅 Linux）。
#[cfg(all(test, target_os = "linux"))]
mod rename_fallback_tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("asmoday-rf-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建立测试目录");
        dir
    }

    /// EPERM：模拟 Android sdcardfs / FUSE / FAT 拒绝硬链接
    fn link_unsupported(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(1))
    }

    #[test]
    fn unsupported_hard_link_falls_back_to_plain_rename() {
        let dir = unique_dir("fallback");
        let from = dir.join("src.aac");
        let to = dir.join("dst.aac");
        std::fs::write(&from, b"audio").unwrap();

        hard_link_or_rename_with(&from, &to, link_unsupported).unwrap();

        assert!(!from.exists(), "普通 rename 后源文件应不存在");
        assert_eq!(std::fs::read(&to).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_still_refuses_to_overwrite_existing_target() {
        let dir = unique_dir("conflict");
        let from = dir.join("src.aac");
        let to = dir.join("dst.aac");
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();

        let err = hard_link_or_rename_with(&from, &to, link_unsupported).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&from).unwrap(), b"new");
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn available_hard_link_keeps_atomic_placeholder_path() {
        let dir = unique_dir("link");
        let from = dir.join("src.aac");
        let to = dir.join("dst.aac");
        std::fs::write(&from, b"audio").unwrap();

        hard_link_or_rename_with(&from, &to, fs_hard_link).unwrap();

        assert!(!from.exists(), "占位成功后应删除源");
        assert_eq!(std::fs::read(&to).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_renames_directories_when_hard_link_unsupported() {
        let dir = unique_dir("dir");
        let from = dir.join("album-old");
        let to = dir.join("album-new");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("track.aac"), b"audio").unwrap();

        hard_link_or_rename_with(&from, &to, link_unsupported).unwrap();

        assert!(!from.exists());
        assert_eq!(std::fs::read(to.join("track.aac")).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
