//! 缩略图缓存目录：文件管理照常可见，但缩略图生成与媒体扫描不处理它。
//!
//! FileBrowser 把数据库与图片缓存放在 `--database` / `--cache-dir` 这类
//! **可浏览根之外**的位置，因此缓存产物永远不会出现在用户的文件列表里。
//! 我们的默认值是 `data/` + 「未配置挂载点时以运行时目录为根」，两者天生重叠：
//! 一旦用户把项目目录整个挂出来，缩略图缓存就成了普通目录 ——
//! 列表会给每张缓存图再生成一张缓存图（缓存文件名带 `.webp`/`.jpg`，
//! 被当成图片），下一轮刷新又把这些新文件当图片……按宽度倍数指数增殖。
//!
//! 早期做法是把整个应用数据目录（SQLite / 日志 / 缩略图缓存）登记为「保留目录」，
//! 文件管理里列表不返回、接口一律 403 —— 结果 `data/` 目录在文件管理里凭空消失，
//! 用户无法浏览 / 管理放在里面的文件，这不符合文件管理器的预期。
//!
//! 现在只登记**缩略图缓存根目录**（`<data>/thumbnails`）：
//! - 文件列表、路径解析、WebDAV 不再屏蔽任何目录（包括 `data/`）；
//! - 缩略图生成遇到缓存目录内的文件直接返回占位图，不读取也不落缓存；
//! - 媒体库扫描跳过缓存目录，避免把缓存产物当成相册收进去。
//!
//! 判断同时支持 `C:/x/y` 与 `\\?\C:\x\y` 两种写法（Windows 上 canonicalize 会带前缀）。

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

static CACHE_ROOTS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

fn store() -> &'static RwLock<Vec<PathBuf>> {
    CACHE_ROOTS.get_or_init(|| RwLock::new(Vec::new()))
}

/// 在只读锁内做判定，避免每个目录项都克隆一份清单。
fn with_roots<T>(f: impl FnOnce(&[PathBuf]) -> T) -> T {
    let guard = store().read().unwrap_or_else(|err| err.into_inner());
    f(&guard)
}

/// 注册缩略图缓存根目录（启动时调用）；重复注册是幂等的。
///
/// 启动时 `<data>/thumbnails` 往往还没创建（首次启动 / 刚清过缓存），
/// 整条路径 canonicalize 会失败；此时退而解析父目录（`<data>` 已存在），
/// 把真实父路径与末段拼起来登记，避免 `/var` → `/private/var` 这类软链接
/// 父路径导致词法判定对不上。
pub fn register(path: &Path) {
    let mut candidates = vec![path.to_path_buf()];
    if let Ok(canon) = std::fs::canonicalize(path) {
        candidates.push(canon);
    } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && !parent.as_os_str().is_empty()
        && let Ok(parent) = std::fs::canonicalize(parent)
    {
        candidates.push(parent.join(name));
    }
    let mut guard = store().write().unwrap_or_else(|err| err.into_inner());
    for candidate in candidates {
        if !guard.contains(&candidate) {
            guard.push(candidate);
        }
    }
}

/// 把路径切成归一化段：统一分隔符、剥掉 `\\?\`、丢掉空段与 `.`。
fn segments(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text).to_string();
    text.split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .map(str::to_string)
        .collect()
}

fn same_segment(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn same_or_under(candidate: &Path, root: &Path) -> bool {
    let cand = segments(candidate);
    let base = segments(root);
    !base.is_empty()
        && cand.len() >= base.len()
        && base
            .iter()
            .zip(cand.iter())
            .all(|(a, b)| same_segment(a, b))
}

/// 纯字面判定（不碰磁盘）：`path` 是否在 `root` 之内（含自身）。
pub fn is_under_lexical(path: &Path, root: &Path) -> bool {
    same_or_under(path, root)
}

/// 纯字面判定（不碰磁盘）：`path` 是否落在某个缩略图缓存目录内（含自身）。
///
/// 媒体扫描要用它 —— 每个目录项都 canonicalize 一次会白白多出上万次系统调用，
/// 而目录列表的路径本身已经解析过，直接按段比较就够。
pub fn is_cache_dir_lexical(path: &Path) -> bool {
    with_roots(|roots| roots.iter().any(|root| same_or_under(path, root)))
}

/// 解析后判定：字面没命中时再 canonicalize 一次（防大小写 / 链接写法差异）。
pub fn is_cache_dir(path: &Path) -> bool {
    if is_cache_dir_lexical(path) {
        return true;
    }
    match std::fs::canonicalize(path) {
        Ok(canon) => is_cache_dir_lexical(&canon),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "asmoday-cache-dir-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn detects_self_child_and_sibling() {
        let base = unique_dir("detect");
        let cache = base.join("data").join("thumbnails");
        std::fs::create_dir_all(&cache).unwrap();
        register(&cache);

        assert!(is_cache_dir_lexical(&cache), "自身要命中");
        assert!(
            is_cache_dir_lexical(&cache.join("ab").join("cd")),
            "子目录要命中"
        );
        assert!(is_cache_dir(&cache.join("ab").join("file")));
        assert!(
            !is_cache_dir_lexical(&base.join("data")),
            "数据目录本身不再被排除"
        );
        assert!(
            !is_cache_dir_lexical(&base.join("photos")),
            "同级目录不能误伤"
        );
        assert!(!is_cache_dir_lexical(&base), "父目录不是缓存目录");

        // `C:/x/y` 与 `\\?\C:\x\y` 必须等价（Windows canonicalize 会带前缀）
        let display = crate::core::fs::normalize_display(&cache);
        assert!(is_cache_dir_lexical(Path::new(&display)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn register_accepts_not_yet_created_dir() {
        let base = unique_dir("missing");
        let cache = base.join("data").join("thumbnails");
        assert!(!cache.exists(), "测试前提：缓存目录尚未创建");
        register(&cache);
        assert!(is_cache_dir_lexical(&cache));
        assert!(is_cache_dir_lexical(&cache.join("ab").join("cd")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn lexical_under_matches_instance_root_without_disk() {
        let root = Path::new("/srv/app/data/thumbnails");
        assert!(is_under_lexical(
            Path::new(r"\\?\srv\app\data\thumbnails\ab\cd"),
            root
        ));
        assert!(!is_under_lexical(Path::new("/srv/app/data/other"), root));
    }
}
