//! 文件系统核心逻辑：根目录解析、路径穿越防护、目录列表、Range 解析。
//!
//! 安全模型：
//! 1. 所有访问都必须落在「允许的根」之内（配置里的挂载点；未配置时退化为二进制所在目录）；
//! 2. 先显式拒绝任何 `..` 组件（第一道闸），再 `canonicalize` 解析软链接后做包含性校验（第二道闸）；
//! 3. 对外一律输出 POSIX 风格路径字符串。

use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::core::config::Config;

/// 单页条目数：目录条目超过该值时强制分页（设计文档 3.2）。
///
/// v4.6.23 从 1000 降到 200：一次回 1000 条 EntryInfo（含路径/大小/时间）在
/// 万张图的目录里就是几百 KB 的 JSON + 一轮长列表渲染，首屏出图被硬生生拖慢。
/// 分页本身是游标续接，降页大小不改变「能看到最后一条」的性质。
pub const PAGE_SIZE: usize = 200;

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum FsError {
    /// 路径越界（不在挂载点内 / 无权限）
    Forbidden(String),
    /// 显式检测到 `../` 或软链接逃逸（设计文档 6.6 的 E_PATH_TRAVERSAL / E_SYMLINK_ESCAPE）
    PathTraversal(String),
    /// 软链接目标跑出了挂载点
    SymlinkEscape(String),
    /// 不存在
    NotFound(String),
    /// 请求参数不合法
    BadRequest(String),
    /// 只读挂载点
    Readonly(String),
    /// 目标已存在（原子 no-replace 失败）
    Conflict(String),
    /// 目录 overwrite 被拒（设计文档 3.2.6.2）
    DirConflict(String),
    /// 自动命名重试次数用尽
    RetryExhausted(String),
    /// 数量 / 体积超限（设计文档 1.3 第 7 条）
    TooMany(String),
    TooLarge(String),
    /// 目标磁盘空间不足
    NoSpace(String),
    /// 路径被并发操作占用（per-path 锁）
    Busy(String),
    /// 删除确认名不匹配
    NameMismatch(String),
    /// 删除令牌过期 / 与 paths 不匹配
    TokenExpired(String),
    TokenMismatch(String),
    /// 服务端 IO 失败
    Io(String),
    /// 跨挂载点移动：复制已成功写入目标，但删除源文件失败（设计文档 3.2.6）。
    ///
    /// 必须与普通失败区分开：数据**已经在目标位置**，用户看到的不能是
    /// 「移动失败」（否则会去目标目录再确认一遍、甚至重复复制）。
    SourceDeleteFailed(String),
}

impl FsError {
    /// 细节文本（错误码与状态码的映射在 `api::error`，避免两处各写一套）
    pub fn message(&self) -> String {
        match self {
            FsError::Forbidden(m)
            | FsError::PathTraversal(m)
            | FsError::SymlinkEscape(m)
            | FsError::NotFound(m)
            | FsError::BadRequest(m)
            | FsError::Readonly(m)
            | FsError::Conflict(m)
            | FsError::DirConflict(m)
            | FsError::RetryExhausted(m)
            | FsError::TooMany(m)
            | FsError::TooLarge(m)
            | FsError::NoSpace(m)
            | FsError::Busy(m)
            | FsError::NameMismatch(m)
            | FsError::TokenExpired(m)
            | FsError::TokenMismatch(m)
            | FsError::SourceDeleteFailed(m)
            | FsError::Io(m) => m.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// 根目录
// ---------------------------------------------------------------------------

/// 对外暴露的根（挂载点）。
#[derive(Debug, Clone, Serialize)]
pub struct RootEntry {
    pub name: String,
    /// 展示用路径（未 canonicalize，便于用户识别）
    pub path: String,
    /// 是否真实存在
    pub exists: bool,
    /// 是否为「未配置挂载点时」的兜底根
    pub implicit: bool,
}

/// 一次请求可用的根集合。
#[derive(Debug, Clone)]
pub struct RootSet {
    pub roots: Vec<RootEntry>,
    /// 已 canonicalize 的允许根，用于包含性校验
    pub allowed: Vec<PathBuf>,
    pub implicit: bool,
    /// `[system].follow_symlinks`：是否允许经由挂载点内软链接访问挂载点外的目标
    pub follow_symlinks: bool,
}

impl RootSet {
    /// 默认入口：第一个存在的根。
    pub fn default_root(&self) -> Option<&RootEntry> {
        self.roots.iter().find(|r| r.exists)
    }
}

/// 依据配置构建根集合。
///
/// 真正的挂载点扫描在 `core::path_guard::load`（唯一真源，带 `readonly` 与 `online`），
/// 这里只是把它投影成旧接口用的形状，避免两处各写一套扫描逻辑。
pub fn load_roots(config: &Config, cwd: &Path) -> RootSet {
    let set = crate::core::path_guard::load(config, cwd);
    root_set_from_mounts(&set, config.system.follow_symlinks)
}

/// 由已扫描好的挂载点集合投影出 `RootSet`（v4.9.22）。
///
/// 拆出来是为了让调用方复用 `MountsCache`：`path_guard::load` 对每个挂载点做一次
/// `canonicalize` + `is_dir`，离线 SMB 上单次可达 10~30 秒。以前缩略图、封面、
/// 播放进度这些**每请求**都走一遍，一个挂载点掉线就会把 worker 全部占死。
pub fn root_set_from_mounts(
    set: &crate::core::path_guard::MountSet,
    follow_symlinks: bool,
) -> RootSet {
    let roots: Vec<RootEntry> = set
        .mounts
        .iter()
        .map(|mount| RootEntry {
            name: mount.info.name.clone(),
            path: mount.info.path.clone(),
            exists: mount.info.online,
            implicit: mount.info.implicit,
        })
        .collect();
    let allowed: Vec<PathBuf> = set.mounts.iter().filter_map(|m| m.root.clone()).collect();

    RootSet {
        roots,
        allowed,
        implicit: set.implicit,
        follow_symlinks,
    }
}

/// 把原生路径转成展示用字符串（Windows 反斜杠统一成 `/`，去掉 `\\?\` 前缀）。
///
/// 逐字（verbatim）UNC 必须还原成 `//server/share`：`\\?\UNC\srv\share` 直接
/// 剥前缀会得到 `UNC/srv/share` —— 丢了 `//` 锚点就成了**相对路径**，前端拿它
/// 回传（列表、缩略图、下载全靠这个字符串）必然 404。网络驱动器挂上之后
/// 「能进挂载点、点任何目录都报路径不存在」就是这个形态造成的（2026-11-03）。
pub fn normalize_display(path: &Path) -> String {
    let raw = path.to_string_lossy().to_string();
    let Some(rest) = raw.strip_prefix(r"\\?\") else {
        return raw.replace('\\', "/");
    };
    // `\\?\UNC\` 换成 `//`，其余（`\\?\C:\`）照旧只换分隔符
    match rest.strip_prefix(r"UNC\") {
        Some(tail) => format!("//{}", tail.replace('\\', "/")),
        None => rest.replace('\\', "/"),
    }
}

// ---------------------------------------------------------------------------
// 路径解析与安全校验
// ---------------------------------------------------------------------------

/// 校验并解析用户传入的路径，返回可用的真实路径。
///
/// `follow_symlinks = true` 时，经由**挂载点内软链接**逃出允许根的目标不再拒绝，
/// 但保留链接前缀返回（理由见 `path_guard::resolve_existing` 的注释）；
/// 直接传挂载点外的绝对路径依旧 403。
/// `canonicalize` 失败的错误归码：权限不足必须是 403 `E_FORBIDDEN`，不能和
/// 「路径不存在」混成同一个 404——无权限目录在页面上要提示去查权限，而不是
/// 让用户以为目录被删了（与 `path_guard::canonicalize_or_err` 同口径）。
fn map_canonicalize_error(err: &std::io::Error, raw: &str) -> FsError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        FsError::Forbidden(format!("无法访问路径：{raw}（权限不足，拒绝访问）"))
    } else {
        FsError::NotFound(format!("路径不存在：{raw}"))
    }
}

pub fn resolve_existing(
    raw: &str,
    allowed: &[PathBuf],
    follow_symlinks: bool,
) -> Result<PathBuf, FsError> {
    let candidate = parse_candidate(raw)?;
    let canon =
        std::fs::canonicalize(&candidate).map_err(|err| map_canonicalize_error(&err, raw))?;
    if ensure_within(&canon, allowed).is_ok() {
        return Ok(canon);
    }
    if follow_symlinks && crate::core::path_guard::escaped_via_symlink(&candidate, allowed) {
        return Ok(candidate);
    }
    Err(FsError::Forbidden("该路径不在已授权的挂载点内".to_string()))
}

/// 只做字符串层面的合法性检查 + 拼接，不要求存在（写入前再校验父目录）。
fn parse_candidate(raw: &str) -> Result<PathBuf, FsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FsError::BadRequest("path 不能为空".to_string()));
    }
    if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(FsError::BadRequest("path 含非法字符".to_string()));
    }

    let path = Path::new(trimmed);

    // 第一道闸：显式拒绝任何 ../ 上跳
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(FsError::Forbidden("禁止使用 ../ 进行路径穿越".to_string()));
        }
    }

    Ok(path.to_path_buf())
}

/// 第二道闸：真实路径必须落在允许根之内。
fn ensure_within(canon: &Path, allowed: &[PathBuf]) -> Result<(), FsError> {
    if allowed
        .iter()
        .any(|root| crate::core::path_guard::within(canon, root))
    {
        Ok(())
    } else {
        Err(FsError::Forbidden("该路径不在已授权的挂载点内".to_string()))
    }
}

// ---------------------------------------------------------------------------
// 目录列表
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct EntryInfo {
    pub name: String,
    /// POSIX 风格绝对路径
    pub path: String,
    pub is_dir: bool,
    /// 软链接按 lstat 处理，单独标记（设计文档 3.2.7）
    pub is_symlink: bool,
    pub size: u64,
    /// Unix 时间戳（秒）
    pub modified: Option<u64>,
    /// dir / image / video / audio / text / archive / other
    pub kind: &'static str,
    pub ext: String,
    /// 是否可用内置编辑器打开
    pub editable: bool,
    /// 单项 stat 失败：不让整页 500，标记后由前端显示占位（设计文档 3.2.4）
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stat_error: bool,
    /// 软链接目标的原始写法（`read_link` 原样返回，相对 / 绝对都可能是）。
    /// 仅软链接条目携带；前端悬停展示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    /// 跟随链接后目标是否为目录。
    /// `None` = 断链、无法解析或目标逃出挂载点（前端标记为断链并置灰）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_is_dir: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub path: String,
    pub parent: Option<String>,
    pub page: usize,
    pub page_size: usize,
    pub total: usize,
    pub has_more: bool,
    /// 下一页游标（设计文档 3.2.4：固定排序 + 游标分页，不用 offset）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// 所在挂载点是否只读：前端据此置灰全部变更入口
    pub readonly: bool,
    pub entries: Vec<EntryInfo>,
}

/// 目录扫描阶段的轻量条目：只保留排序需要的东西。
///
/// 旧实现直接存 `std::fs::Metadata`（Windows 上接近 160 字节），十万条的目录
/// 光排序容器就要十几 MB；排序键其实只有一个 `i64`，拆开存能省下大部分内存。
/// `key` 的取值口径同时被比较、游标、游标解码共用，三处必须一致。
struct RawEntry {
    name: String,
    is_dir: bool,
    /// name 排序固定 0；size 用字节数；mtime 用 Unix 秒；拿不到元数据用 -1
    key: i64,
}

/// 排序键补全的并发度。
///
/// 目录里每个条目一次 stat 是纯 IO 等待，串行做两万次在 Windows 上要好几秒；
/// 这也是旧实现不得不设「单目录扫一万条」上限的直接原因。并发 24 路之后
/// 同样的目录压到百毫秒级，上限就可以拿掉了。
const META_CONCURRENCY: usize = 24;

/// 单页条目组装（lstat + 软链接解析）的并发度
const PAGE_CONCURRENCY: usize = 16;

/// 列表排序键（设计文档 v2.7.0 3.2.1：名称 / 修改时间 / 大小）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListSort {
    #[default]
    Name,
    Mtime,
    Size,
}

impl ListSort {
    /// `?sort=` 参数解析；非法值回落默认（不报错，前端永远拿得到列表）
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("").to_ascii_lowercase().as_str() {
            "mtime" => Self::Mtime,
            "size" => Self::Size,
            _ => Self::Name,
        }
    }
}

/// 升 / 降序
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListOrder {
    #[default]
    Asc,
    Desc,
}

impl ListOrder {
    /// `?order=` 参数解析
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("").to_ascii_lowercase().as_str() {
            "desc" => Self::Desc,
            _ => Self::Asc,
        }
    }
}

// ---------------------------------------------------------------------------
// 游标分页（设计文档 3.2.4：强制固定排序 + 游标分页，禁止 offset 分页）
// ---------------------------------------------------------------------------

/// 游标内容：上一页最后一条的 `(是否目录, 排序键, 小写名)`，外加排序口径。
///
/// 带上 `sort/order` 是为了「换了排序却拿旧游标」时直接退回第一页，
/// 而不是按旧键在新排序里乱切片。游标不透明（base64url），前端只负责原样带回。
#[derive(Debug, Serialize, Deserialize)]
struct Cursor {
    sort: String,
    order: String,
    is_dir: bool,
    /// name 排序固定 0；size 用字节数；mtime 用 Unix 秒；拿不到元数据用 -1
    key: i64,
    name: String,
}

fn sort_name(sort: ListSort) -> &'static str {
    match sort {
        ListSort::Name => "name",
        ListSort::Mtime => "mtime",
        ListSort::Size => "size",
    }
}

fn order_name(order: ListOrder) -> &'static str {
    match order {
        ListOrder::Asc => "asc",
        ListOrder::Desc => "desc",
    }
}

/// 取排序键的数值形式（与 `list_dir` 里的比较逻辑一一对应）
fn sort_key_of(meta: &std::fs::Metadata, sort: ListSort) -> i64 {
    match sort {
        ListSort::Name => 0,
        ListSort::Size => meta.len() as i64,
        ListSort::Mtime => meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(-1),
    }
}

fn encode_cursor(sort: ListSort, order: ListOrder, item: &RawEntry) -> String {
    let cursor = Cursor {
        sort: sort_name(sort).to_string(),
        order: order_name(order).to_string(),
        is_dir: item.is_dir,
        key: item.key,
        // 存原名（v4.9.22）：小写名不足以区分 `A.txt` / `a.txt`
        name: item.name.clone(),
    };
    let json = serde_json::to_vec(&cursor).unwrap_or_default();
    data_encoding::BASE64URL_NOPAD.encode(&json)
}

fn decode_cursor(raw: &str, sort: ListSort, order: ListOrder) -> Option<Cursor> {
    let bytes = data_encoding::BASE64URL_NOPAD.decode(raw.as_bytes()).ok()?;
    let cursor: Cursor = serde_json::from_slice(&bytes).ok()?;
    // 排序口径变了就当游标作废（退回第一页），绝不拿旧键去比新序
    if cursor.sort != sort_name(sort) || cursor.order != order_name(order) {
        return None;
    }
    Some(cursor)
}

/// 条目相对游标的位置：`Greater` 表示它在游标之后（下一页从这里开始）
fn cursor_cmp(item: &RawEntry, order: ListOrder, cursor: &Cursor) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (item.is_dir, cursor.is_dir) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }
    let key_cmp = item.key.cmp(&cursor.key);
    let key_cmp = if order == ListOrder::Desc {
        key_cmp.reverse()
    } else {
        key_cmp
    };
    if key_cmp != Ordering::Equal {
        return key_cmp;
    }
    // 与排序键同构：先比小写名，再用原名决出仅大小写不同的两条（v4.9.22）
    let by_lower = item.name.to_lowercase().cmp(&cursor.name.to_lowercase());
    if by_lower != Ordering::Equal {
        return by_lower;
    }
    item.name.cmp(&cursor.name)
}

/// 并发补全排序键（`size` / `mtime` 排序才需要；`name` 排序不 stat，省一次遍历）。
///
/// 分批 `join_all` 而不是把整目录的 future 一次摊开：十万条目录一次摊开会瞬间
/// 把 tokio 的 blocking 线程池塞满，反而比串行更慢（调度开销远大于 syscall）。
async fn fill_sort_keys(dir: &Path, sort: ListSort, items: &mut [RawEntry]) {
    for chunk in items.chunks_mut(META_CONCURRENCY) {
        let futures = chunk.iter_mut().map(|item| async move {
            item.key = match tokio::fs::symlink_metadata(dir.join(&item.name)).await {
                Ok(meta) => sort_key_of(&meta, sort),
                Err(_) => -1,
            };
        });
        futures_util::future::join_all(futures).await;
    }
}

/// 组装一条对外条目（lstat + 软链接目标解析）。
async fn build_entry(
    dir: &Path,
    item: &RawEntry,
    mount_root: Option<&Path>,
    follow_symlinks: bool,
) -> EntryInfo {
    let full = dir.join(&item.name);
    // lstat：软链接只报告链接本身，不 stat 目标
    let link_meta = tokio::fs::symlink_metadata(&full).await;
    let stat_error = link_meta.is_err();
    let is_symlink = link_meta
        .as_ref()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let size = link_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified = link_meta
        .as_ref()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let ext = extension_of_name(&item.name);
    let (mut kind, mut editable) = classify_name(&item.name, ext.as_str(), item.is_dir);
    // 未知扩展名文件按内容兜底（FileBrowser 式检测）：
    // 扩展名查不到已知类型时，读取前缀判断是否文本（README / known_hosts.old / .bak 等）
    if kind == "other"
        && !item.is_dir
        && !is_symlink
        && size <= MAX_EDIT_BYTES
        && sniff_text_file(&full).await
    {
        kind = "text";
        editable = true;
    }

    // 软链接：跟随解析目标（设计文档 3.2.7）。
    // - 目标信息只对当前页的软链接条目 stat，数量少，不拖累整页性能；
    // - canonicalize 成功且未越出挂载点 → target_is_dir 给真实判定；
    // - 越出挂载点时：`follow_symlinks = false` 记 None（前端标断链置灰），
    //   为 true 则照常给目标类型，与后端放行口径保持一致；
    // - 断链（ENOENT / 循环链接）恒为 None。
    let (symlink_target, target_is_dir) = if is_symlink {
        let raw = tokio::fs::read_link(&full)
            .await
            .ok()
            .map(|target| target.to_string_lossy().into_owned());
        let resolved = tokio::fs::canonicalize(&full).await.ok().and_then(|canon| {
            let inside = mount_root.is_none_or(|root| {
                crate::core::path_guard::within(&canon, root)
                    || (follow_symlinks
                        && crate::core::path_guard::escaped_via_symlink_in(&full, root))
            });
            inside.then(|| canon.is_dir())
        });
        (raw, resolved)
    } else {
        (None, None)
    };

    EntryInfo {
        name: item.name.clone(),
        path: normalize_display(&full),
        is_dir: item.is_dir,
        is_symlink,
        size,
        modified,
        kind,
        ext,
        editable,
        stat_error,
        symlink_target,
        target_is_dir,
    }
}

/// 列表 / 搜索共用的「这个条目要不要跳过」判定。
///
/// 抽成一个函数是因为两边各写一份的时候会走偏：出现过「列表里看不到
/// `.asmoday-part*`，搜索却能搜出来，点进去还 404」的不一致。搜索传
/// `show_hidden = true`（用户既然明确敲了关键词，就不该被隐藏开关挡住），
/// 其余三条与列表同口径：
///
/// - `.asmoday-part` 临时文件任何情况下都不显示（设计文档 3.2.6.4）；
/// - 跨平台系统垃圾（desktop.ini / Thumbs.db / .DS_Store / ._* / ~$*）
///   优先级高于 `show_hidden`：开关打开也不返回（设计文档 3.3.7）。
///
/// 文件管理不屏蔽任何目录：应用数据目录（`data/`、缩略图缓存）照常列出，
/// 缩略图生成与媒体扫描各自跳过缓存目录（`core::cache_dir`）。
pub fn skip_listing_name(name: &str, show_hidden: bool) -> bool {
    if crate::core::path_guard::is_part_file(name) {
        return true;
    }
    if crate::core::junk::is_system_junk(name) {
        return true;
    }
    // 设计文档 3.2：默认隐藏以 `.` 开头的系统项（.git / .env …），
    // 开关打开时才一并返回；点数仍在分页之前过滤，total/has_more 才是准的
    !show_hidden && name.starts_with('.')
}

/// 底层 IO 错误归码：权限不足（EACCES / EPERM / Windows 拒绝访问）归为
/// 403 `E_FORBIDDEN`，其余才是 500 `E_INTERNAL`。
///
/// 读目录、读文件这类「换个目录或改一下权限就能解决」的问题，不能笼统报成
/// 「服务器内部错误」——前端既无法解释也帮不了用户排查。
pub fn map_io_error(err: &std::io::Error, action: &str) -> FsError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        FsError::Forbidden(format!("{action}：权限不足，拒绝访问"))
    } else {
        FsError::Io(format!("{action}：{err}"))
    }
}

/// 读取目录第一层并分页。
///
/// 排序固定「目录优先」，其余按指定键升降序；分页结果必须可重现，
/// 所以不能依赖 `readdir` 的返回顺序，同键并列时以名称（大小写不敏感）兜底。
///
/// 分页方式（设计文档 3.2.4）：**优先用游标**，`cursor` 为空时才回落到 `page`
/// （仅为老客户端保留；新前端一律传游标，目录内容变化也不会重复/漏项）。
///
/// **没有扫描上限**：目录里有十万条就遍历十万条。文件管理要和本地管理器
/// 一样「翻得到最后一条」，用截断换性能等于把后半截目录藏起来；真正的
/// 性能问题出在「串行 stat」和「全量 Metadata 常驻」上，前者用并发解决，
/// 后者用轻量条目解决 —— 都不需要用「看不见」来换。
#[allow(clippy::too_many_arguments)]
pub async fn list_dir(
    dir: &Path,
    page: usize,
    show_hidden: bool,
    readonly: bool,
    sort: ListSort,
    order: ListOrder,
    cursor: Option<&str>,
    // 当前挂载点的 canonical_root：软链接目标越出它即标记为断链（E_SYMLINK_ESCAPE 语义）。
    // 分享页等无挂载点上下文的调用传 `None`（只解析目标，不做越界判定）。
    mount_root: Option<&Path>,
    // `[system].follow_symlinks`：为 true 时越界链接不再标断链，照常给出目标类型
    follow_symlinks: bool,
) -> Result<Listing, FsError> {
    let page = page.max(1);

    let mut reader = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| map_io_error(&e, &format!("读取目录失败（{}）", normalize_display(dir))))?;

    let mut items: Vec<RawEntry> = Vec::new();
    while let Some(entry) = reader
        .next_entry()
        .await
        .map_err(|e| map_io_error(&e, &format!("遍历目录失败（{}）", normalize_display(dir))))?
    {
        let name = entry.file_name().to_string_lossy().to_string();
        if skip_listing_name(&name, show_hidden) {
            continue;
        }
        // file_type() 不跟随软链接，避免指向目录的链接被当作目录递归进去
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        items.push(RawEntry {
            name,
            is_dir,
            key: 0,
        });
    }

    // 按 mtime / size 排序必须先拿到全部排序键（Name 排序免 stat）
    if sort != ListSort::Name {
        fill_sort_keys(dir, sort, &mut items).await;
    }

    // 目录在前；同组内按指定键排序，并列以名称（大小写不敏感）兜底。
    // 名称小写只算一次（sort_by_cached_key），否则十万条目录光比较就要百万次分配。
    //
    // 末位必须再带**原名**（v4.9.22）：Linux/macOS 上同一目录可以同时有 `A.txt`
    // 和 `a.txt`，只按小写比较时两者完全相等，游标翻页会把其中一条判成「不在游标
    // 之后」而永久跳过（列表凭空少一条，无任何报错）。
    match order {
        ListOrder::Desc => items.sort_by_cached_key(|item| {
            (
                !item.is_dir,
                std::cmp::Reverse(item.key),
                item.name.to_lowercase(),
                item.name.clone(),
            )
        }),
        ListOrder::Asc => items.sort_by_cached_key(|item| {
            (
                !item.is_dir,
                item.key,
                item.name.to_lowercase(),
                item.name.clone(),
            )
        }),
    }

    let total = items.len();
    // 游标优先；游标无效（排序变了 / 手工改坏）就退回第一页，不报错
    let start = match cursor.and_then(|raw| decode_cursor(raw, sort, order)) {
        Some(cur) => items
            .iter()
            .position(|item| cursor_cmp(item, order, &cur) == std::cmp::Ordering::Greater)
            .unwrap_or(total),
        None => (page - 1).saturating_mul(PAGE_SIZE),
    };
    let end = (start + PAGE_SIZE).min(total);
    let has_more = end < total;
    let next_cursor = if has_more {
        end.checked_sub(1)
            .and_then(|last| items.get(last))
            .map(|item| encode_cursor(sort, order, item))
    } else {
        None
    };

    // 只对当前页做 lstat / 软链接解析：按批并发，结果顺序与排序一致
    let mut entries: Vec<EntryInfo> = Vec::with_capacity(end.saturating_sub(start));
    for chunk in items
        .get(start..end)
        .unwrap_or(&[])
        .chunks(PAGE_CONCURRENCY)
    {
        let futures = chunk
            .iter()
            .map(|item| build_entry(dir, item, mount_root, follow_symlinks));
        entries.extend(futures_util::future::join_all(futures).await);
    }

    let parent = dir
        .parent()
        .map(normalize_display)
        .filter(|p| !p.is_empty() && p != &normalize_display(dir));

    Ok(Listing {
        path: normalize_display(dir),
        parent,
        page: start / PAGE_SIZE + 1,
        page_size: PAGE_SIZE,
        total,
        has_more,
        next_cursor,
        readonly,
        entries,
    })
}

/// 取小写扩展名（无扩展名返回空串）。
pub fn extension_of_name(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

const TEXT_EXTS: &[&str] = &[
    "txt",
    "md",
    "markdown",
    "json",
    "json5",
    "js",
    "mjs",
    "cjs",
    "jsx",
    "ts",
    "tsx",
    "vue",
    "svelte",
    "rs",
    "py",
    "rb",
    "go",
    "java",
    "kt",
    "c",
    "h",
    "cpp",
    "hpp",
    "cs",
    "php",
    "swift",
    "toml",
    "ini",
    "cfg",
    "conf",
    "env",
    "properties",
    "sh",
    "bash",
    "zsh",
    "fish",
    "ps1",
    "bat",
    "cmd",
    "html",
    "htm",
    "css",
    "scss",
    "less",
    "xml",
    "svg",
    "yaml",
    "yml",
    "sql",
    "lua",
    "pl",
    "log",
    "lock",
    "gitignore",
    "dockerfile",
    "makefile",
    "editorconfig",
];

const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "avif", "heic", "heif", "ico", "tif", "tiff",
];

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "webm", "mov", "avi", "m4v", "flv", "wmv", "mpg", "mpeg", "m2ts", "m3u8",
];

const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "wav", "aac", "ogg", "m4a", "opus", "wma", "ape",
];

const ARCHIVE_EXTS: &[&str] = &[
    "zip", "gz", "tgz", "bz2", "xz", "7z", "rar", "tar", "zst", "iso",
];

/// 判定文件类别与是否可编辑。
pub fn classify_name(name: &str, ext: &str, is_dir: bool) -> (&'static str, bool) {
    if is_dir {
        return ("dir", false);
    }
    // 无扩展名的常见文本文件
    let lower = name.to_lowercase();
    if TEXT_EXTS.contains(&lower.as_str()) {
        return ("text", true);
    }
    if IMAGE_EXTS.contains(&ext) {
        return ("image", false);
    }
    if VIDEO_EXTS.contains(&ext) {
        return ("video", false);
    }
    if AUDIO_EXTS.contains(&ext) {
        return ("audio", false);
    }
    if ARCHIVE_EXTS.contains(&ext) {
        return ("archive", false);
    }
    if TEXT_EXTS.contains(&ext) {
        return ("text", true);
    }
    ("other", false)
}

/// 文本在线预览/编辑的大小上限（8 MiB）；列表嗅探与编辑器读写共用同一口径。
pub const MAX_EDIT_BYTES: u64 = 8 * 1024 * 1024;

/// 内容嗅探读取的文件前缀大小。
const TEXT_SNIFF_BYTES: usize = 8 * 1024;

/// 仅凭前缀字节判断「像不像文本」（用于未知扩展名文件兜底）。
///
/// `truncated` 表示前缀是从更长文件中截取的——此时末尾可能是被切断的多字节
/// 字符，UTF-8 / GBK 校验要允许这种截断，不能把正常长文本误判成二进制。
pub fn looks_like_text(bytes: &[u8], truncated: bool) -> bool {
    if bytes.is_empty() {
        return !truncated;
    }
    // 带 BOM 的 UTF-16 是文本；无 BOM 的 UTF-16 无法可靠识别，按 NUL 规则排除
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return true;
    }
    if bytes.contains(&0u8) {
        return false;
    }
    // 除常见空白/ESC 外的控制字符过多 → 二进制
    let control = bytes
        .iter()
        .filter(|&&b| matches!(b, 0x00..=0x08 | 0x0E..=0x1F | 0x7F))
        .count();
    if control * 100 > bytes.len() {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => {
            if truncated && err.error_len().is_none() && err.valid_up_to() > 0 {
                return true;
            }
            // GBK / GB18030 兜底（同样允许末尾被截断一个字节）
            if !encoding_rs::GBK.decode_without_bom_handling(bytes).1 {
                return true;
            }
            truncated
                && bytes.len() > 1
                && !encoding_rs::GBK
                    .decode_without_bom_handling(&bytes[..bytes.len() - 1])
                    .1
        }
    }
}

/// 读取文件前缀判断是否是文本；打不开或读取失败按「不是文本」处理。
pub async fn sniff_text_file(path: &Path) -> bool {
    use tokio::io::AsyncReadExt;
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut buf = vec![0u8; TEXT_SNIFF_BYTES + 1];
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]).await {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    let truncated = filled > TEXT_SNIFF_BYTES;
    let end = filled.min(TEXT_SNIFF_BYTES);
    looks_like_text(&buf[..end], truncated)
}

// ---------------------------------------------------------------------------
// HTTP Range
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// 起始偏移（含）
    pub start: u64,
    /// 结束偏移（含）
    pub end: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// 解析单区间 `Range: bytes=...`。
///
/// 返回：
/// - `Ok(Some(range))` 正常区间
/// - `Ok(None)` 头不可解析 / 多区间 / 单位不是 bytes → 按整体返回
/// - `Err(())` 区间越界 → 应回 416
pub fn parse_range(header: &str, file_len: u64) -> Result<Option<ByteRange>, ()> {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        // 多区间不支持，退回整体响应
        return Ok(None);
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return Ok(None);
    };
    let start_raw = start_raw.trim();
    let end_raw = end_raw.trim();

    if file_len == 0 {
        return Err(());
    }

    if start_raw.is_empty() {
        // 后缀区间：bytes=-500
        let Ok(suffix) = end_raw.parse::<u64>() else {
            return Ok(None);
        };
        if suffix == 0 {
            return Err(());
        }
        let start = file_len.saturating_sub(suffix);
        return Ok(Some(ByteRange {
            start,
            end: file_len - 1,
        }));
    }

    let Ok(start) = start_raw.parse::<u64>() else {
        return Ok(None);
    };
    let end = if end_raw.is_empty() {
        file_len - 1
    } else {
        match end_raw.parse::<u64>() {
            Ok(v) => v.min(file_len - 1),
            Err(_) => return Ok(None),
        }
    };

    if start > end || start >= file_len {
        return Err(());
    }

    Ok(Some(ByteRange { start, end }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asmoday-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 目录不再有扫描上限：两页拼起来必须等于目录真实条数（不重、不漏、能翻到最后一条）
    #[tokio::test]
    async fn list_dir_pages_to_the_very_last_entry() {
        let dir = scratch("paging");
        let count = PAGE_SIZE + 100;
        for index in 0..count {
            std::fs::write(dir.join(format!("f{index:04}.txt")), b"x").unwrap();
        }

        let first = list_dir(
            &dir,
            1,
            false,
            false,
            ListSort::Name,
            ListOrder::Asc,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(first.total, count);
        assert_eq!(first.entries.len(), PAGE_SIZE);
        assert!(first.has_more);
        let cursor = first.next_cursor.clone().expect("第一页必须给游标");

        let second = list_dir(
            &dir,
            1,
            false,
            false,
            ListSort::Name,
            ListOrder::Asc,
            Some(&cursor),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(second.total, count);
        assert_eq!(second.entries.len(), 100);
        assert!(!second.has_more);
        assert!(second.next_cursor.is_none());

        let mut names: Vec<String> = first
            .entries
            .iter()
            .chain(second.entries.iter())
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(names.len(), count);
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "跨页出现重复或漏项");
        assert_eq!(names[0], "f0000.txt");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// size / mtime 排序走并发补键，结果必须与串行口径一致：目录在前，键序稳定
    #[tokio::test]
    async fn list_dir_sorts_by_size_with_dirs_first() {
        let dir = scratch("sort-size");
        for (name, size) in [("a.bin", 10), ("b.bin", 30), ("c.bin", 20)] {
            std::fs::write(dir.join(name), vec![0u8; size]).unwrap();
        }
        std::fs::create_dir_all(dir.join("docs")).unwrap();

        let asc = list_dir(
            &dir,
            1,
            false,
            false,
            ListSort::Size,
            ListOrder::Asc,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        let names: Vec<&str> = asc.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "a.bin", "c.bin", "b.bin"]);

        let desc = list_dir(
            &dir,
            1,
            false,
            false,
            ListSort::Size,
            ListOrder::Desc,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        let names: Vec<&str> = desc.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "b.bin", "c.bin", "a.bin"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn list_sort_and_order_parse() {
        assert_eq!(ListSort::parse(None), ListSort::Name);
        assert_eq!(ListSort::parse(Some("mtime")), ListSort::Mtime);
        assert_eq!(ListSort::parse(Some("SIZE")), ListSort::Size);
        assert_eq!(ListSort::parse(Some("bogus")), ListSort::Name);
        assert_eq!(ListOrder::parse(Some("desc")), ListOrder::Desc);
        assert_eq!(ListOrder::parse(None), ListOrder::Asc);
    }

    #[test]
    fn rejects_parent_dir_traversal() {
        // 正斜杠的 .. 两平台都按分隔符解析，通用
        for raw in ["/tmp/../etc/passwd", "../secret"] {
            let err = parse_candidate(raw).unwrap_err();
            assert!(matches!(err, FsError::Forbidden(_)), "应拒绝 {raw}");
        }
        // 反斜杠只在 Windows 是分隔符；Unix 上 `..\windows\x` 是合法文件名，不能要求拒绝
        #[cfg(windows)]
        {
            let err = parse_candidate("..\\windows\\system32").unwrap_err();
            assert!(matches!(err, FsError::Forbidden(_)));
        }
    }

    #[test]
    fn rejects_empty_and_control_chars() {
        assert!(parse_candidate("   ").is_err());
        assert!(parse_candidate("a\0b").is_err());
        // 存在性交给 canonicalize，这里只要能构造出候选路径即可
        let _ = parse_candidate("C:/Windows/notepad.exe").unwrap();
        let _ = allowed_unused();
    }

    fn allowed_unused() -> Result<(), FsError> {
        Ok(())
    }

    /// 展示路径必须保住 UNC 锚点：`\\?\UNC\srv\share` → `//srv/share`。
    /// 变成 `UNC/srv/share`（相对路径）会让前端回传的每个路径都 404。
    #[test]
    fn display_keeps_unc_anchor() {
        assert_eq!(
            normalize_display(Path::new(r"\\?\UNC\srv\share")),
            "//srv/share"
        );
        assert_eq!(
            normalize_display(Path::new(r"\\?\UNC\srv\share\dir\x.txt")),
            "//srv/share/dir/x.txt"
        );
        assert_eq!(
            normalize_display(Path::new(r"\\?\UNC\srv\share\")),
            "//srv/share/"
        );
        // 普通盘符 / 非 verbatim 路径的原有形态不变
        assert_eq!(normalize_display(Path::new(r"\\?\C:\Media")), "C:/Media");
        assert_eq!(normalize_display(Path::new("/mnt/nas")), "/mnt/nas");
    }

    #[test]
    fn containment_check_blocks_outside_paths() {
        let root = std::env::temp_dir();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let inside = root.join("asmoday-inside-check.txt");
        assert!(ensure_within(&inside, std::slice::from_ref(&root)).is_ok());
        let outside = if cfg!(windows) {
            PathBuf::from(r"C:\Windows\System32")
        } else {
            PathBuf::from("/etc")
        };
        assert!(ensure_within(&outside, &[root]).is_err());
    }

    #[test]
    fn parses_byte_ranges() {
        assert_eq!(
            parse_range("bytes=0-99", 1000),
            Ok(Some(ByteRange { start: 0, end: 99 }))
        );
        assert_eq!(
            parse_range("bytes=500-", 1000),
            Ok(Some(ByteRange {
                start: 500,
                end: 999
            }))
        );
        assert_eq!(
            parse_range("bytes=-100", 1000),
            Ok(Some(ByteRange {
                start: 900,
                end: 999
            }))
        );
        // 越界
        assert_eq!(parse_range("bytes=1000-", 1000), Err(()));
        // 多区间 / 非 bytes → 整体返回
        assert_eq!(parse_range("bytes=0-10,20-30", 1000), Ok(None));
        assert_eq!(parse_range("items=0-10", 1000), Ok(None));
        // 结束位置越界被裁剪
        assert_eq!(
            parse_range("bytes=900-5000", 1000),
            Ok(Some(ByteRange {
                start: 900,
                end: 999
            }))
        );
    }

    #[test]
    fn classifies_files() {
        assert_eq!(classify_name("a.rs", "rs", false), ("text", true));
        assert_eq!(classify_name("a.toml", "toml", false), ("text", true));
        assert_eq!(classify_name("a.png", "png", false), ("image", false));
        assert_eq!(classify_name("a.mp4", "mp4", false), ("video", false));
        assert_eq!(classify_name("a.bin", "bin", false), ("other", false));
        assert_eq!(classify_name("dir", "", true), ("dir", false));
        // .ts 是 TypeScript，不是 MPEG-TS 视频
        assert_eq!(classify_name("router.ts", "ts", false), ("text", true));
    }

    #[test]
    fn sniffs_unknown_extension_text_by_content() {
        assert!(looks_like_text(b"hello\nworld\n", false));
        assert!(looks_like_text("中文内容".as_bytes(), false));
        assert!(looks_like_text(b"#!/bin/sh\necho hi\n", false));
        // ELF / PNG 这类二进制不能被当文本
        assert!(!looks_like_text(b"\x7fELF\x02\x01\x01\x00", false));
        assert!(!looks_like_text(
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            false
        ));
        // 前缀恰好在 UTF-8 多字节字符中间截断，仍算文本
        let mut sample = "中".repeat(3000).into_bytes();
        sample.truncate(TEXT_SNIFF_BYTES);
        assert!(looks_like_text(&sample, true));
    }

    /// 未知扩展名的文本文件（如 known_hosts.old）必须按内容识别为可编辑文本
    #[tokio::test]
    async fn unknown_ext_text_file_is_editable_in_listing() {
        let dir = scratch("unknown-ext");
        std::fs::write(
            dir.join("known_hosts.old"),
            b"[192.168.1.5]:8022 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5\n",
        )
        .unwrap();
        std::fs::write(dir.join("firmware.old"), [0u8, 1, 2, 3, 255, 254]).unwrap();

        let page = list_dir(
            &dir,
            1,
            false,
            false,
            ListSort::Name,
            ListOrder::Asc,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        let text = page
            .entries
            .iter()
            .find(|e| e.name == "known_hosts.old")
            .unwrap();
        assert_eq!(text.kind, "text");
        assert!(text.editable);
        let bin = page
            .entries
            .iter()
            .find(|e| e.name == "firmware.old")
            .unwrap();
        assert_eq!(bin.kind, "other");
        assert!(!bin.editable);

        std::fs::remove_dir_all(&dir).ok();
    }

    fn plain(name: &str, is_dir: bool) -> RawEntry {
        RawEntry {
            name: name.to_string(),
            is_dir,
            key: 0,
        }
    }

    #[test]
    fn cursor_roundtrip_keeps_sort_scope() {
        let item = plain("Photo.PNG", false);
        let raw = encode_cursor(ListSort::Name, ListOrder::Asc, &item);
        let decoded = decode_cursor(&raw, ListSort::Name, ListOrder::Asc).unwrap();
        // 存原名（v4.9.22）：仅大小写不同的两条不能退化成同一个游标位置
        assert_eq!(decoded.name, "Photo.PNG");
        assert!(!decoded.is_dir);
        // 换了排序口径 → 游标作废，退回第一页而不是乱切
        assert!(decode_cursor(&raw, ListSort::Name, ListOrder::Desc).is_none());
        assert!(decode_cursor(&raw, ListSort::Size, ListOrder::Asc).is_none());
        // 乱码输入也不 panic
        assert!(decode_cursor("not-a-cursor", ListSort::Name, ListOrder::Asc).is_none());
    }

    #[test]
    fn cursor_distinguishes_names_differing_only_in_case() {
        use std::cmp::Ordering;
        // Linux/macOS 上 `A.txt` 与 `a.txt` 可以并存：按小写名翻页时它们曾判为
        // 完全相等，游标会把其中一条永久跳过（v4.9.22 回归）
        let cur = Cursor {
            sort: "name".into(),
            order: "asc".into(),
            is_dir: false,
            key: 0,
            name: "A.txt".into(),
        };
        assert_eq!(
            cursor_cmp(&plain("a.txt", false), ListOrder::Asc, &cur),
            Ordering::Greater,
            "`a.txt` 排在 `A.txt` 之后，下一页必须能取到"
        );
        assert_eq!(
            cursor_cmp(&plain("A.txt", false), ListOrder::Asc, &cur),
            Ordering::Equal
        );
    }

    #[test]
    fn cursor_orders_after_last_item() {
        use std::cmp::Ordering;
        let cur = Cursor {
            sort: "name".into(),
            order: "asc".into(),
            is_dir: true,
            key: 0,
            name: "b".into(),
        };
        // 同为目录：按名称排在 `b` 之后的才是下一页
        assert_eq!(
            cursor_cmp(&plain("c", true), ListOrder::Asc, &cur),
            Ordering::Greater
        );
        assert_eq!(
            cursor_cmp(&plain("a", true), ListOrder::Asc, &cur),
            Ordering::Less
        );
        // 文件全部排在目录之后
        assert_eq!(
            cursor_cmp(&plain("a", false), ListOrder::Asc, &cur),
            Ordering::Greater
        );
        // 反向：游标是文件时，目录都在它前面
        let file_cur = Cursor {
            is_dir: false,
            name: "b".into(),
            ..cur
        };
        assert_eq!(
            cursor_cmp(&plain("a", true), ListOrder::Asc, &file_cur),
            Ordering::Less
        );
    }

    #[test]
    fn cursor_respects_desc_order() {
        use std::cmp::Ordering;
        let cur = Cursor {
            sort: "size".into(),
            order: "desc".into(),
            is_dir: false,
            key: 100,
            name: "a".into(),
        };
        // 降序时更小的文件在游标之后
        let item = RawEntry {
            name: "b".to_string(),
            is_dir: false,
            key: 50,
        };
        assert_eq!(cursor_cmp(&item, ListOrder::Desc, &cur), Ordering::Greater);
    }
    /// 权限不足必须归为 403 E_FORBIDDEN，不能落进 500 E_INTERNAL
    #[test]
    fn permission_denied_io_maps_to_forbidden() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = map_io_error(&denied, "读取目录失败");
        assert!(matches!(err, FsError::Forbidden(_)));
        assert!(err.message().contains("权限不足"));
        assert_eq!(crate::api::error::code_of(&err), "E_FORBIDDEN");
        assert_eq!(
            crate::api::error::status_of(&err),
            axum::http::StatusCode::FORBIDDEN
        );

        let other = std::io::Error::other("boom");
        let io_err = map_io_error(&other, "读取目录失败");
        assert!(matches!(io_err, FsError::Io(_)));
        assert_eq!(crate::api::error::code_of(&io_err), "E_INTERNAL");
    }

    /// 路径解析时权限不足同样要报 403，不能被吞成 404「路径不存在」
    #[test]
    fn canonicalize_permission_denied_maps_to_forbidden() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = map_canonicalize_error(&denied, "/mnt/secret");
        assert!(matches!(err, FsError::Forbidden(_)));
        assert_eq!(crate::api::error::code_of(&err), "E_FORBIDDEN");
        assert_eq!(
            crate::api::error::status_of(&err),
            axum::http::StatusCode::FORBIDDEN
        );

        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let err = map_canonicalize_error(&missing, "/mnt/gone");
        assert!(matches!(err, FsError::NotFound(_)));
        assert_eq!(
            crate::api::error::status_of(&err),
            axum::http::StatusCode::NOT_FOUND
        );
    }
}
