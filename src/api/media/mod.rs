//! 媒体库接口（设计文档 3.4）：缩略图 + 媒体索引。
//!
//! 媒体索引只做「按目录扫描 + 分类」，不做刮削、不联网。
//! 视频封面可选：配置了外部 FFmpeg 才截首帧，否则回占位图。

mod browse;
mod index;
mod prefs;
mod thumbs;

pub use self::browse::{albums, browse};
pub(crate) use self::index::sync_index;
pub use self::index::warm_audio_meta;
pub use self::prefs::{cache_stats, clear_cache, favorite, favorites, history, progress};
pub use self::thumbs::{cover, storage, thumb};

use crate::AppState;
use crate::api::auth::AuthUser;
use crate::core::config::MediaSymlinkScope;
use crate::core::fs::{self, FsError};
use crate::core::media_index::{self, MediaIndex, Scope};
use crate::core::thumbnail::{PLACEHOLDER_SVG, ThumbOutcome, Thumbnailer};
use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

/// 单页条目数（游标分页，设计文档 3.4）：只影响「一次返回多少条」，
/// 不再有「扫到上限就截断、后面的永远看不到」这回事。
// v4.6.23：首屏 120 条（前端也传 120）。300 条要等一次完整的 scan + 300 个格子
// 的宽高计算，NAS 上首屏会明显发木；120 条足够铺满一屏，其余触底续接。
const DEFAULT_PAGE: usize = 120;

const MAX_PAGE: usize = 1000;

/// 默认扫描深度
const DEFAULT_DEPTH: usize = 2;

#[derive(Debug, Deserialize)]
pub struct ThumbQuery {
    pub path: String,
    pub w: Option<u32>,
    /// 前端带回来的**内容指纹**（= 文件 `modified`）。对上才允许长缓存，见 `thumb`。
    pub v: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    pub path: Option<String>,
    /// image / video / audio / media（默认全部）
    pub kind: Option<String>,
    pub depth: Option<usize>,
    /// 单页条数（默认 300，上限 1000）
    pub limit: Option<usize>,
    /// 上一页返回的 `next_cursor`；为空即第一页
    pub cursor: Option<String>,
    /// 强制穿透目录快照重扫（前端「重新扫描」按钮；默认走缓存）
    #[serde(default, deserialize_with = "crate::api::boolish")]
    pub refresh: Option<bool>,
    /// 带上图片真实像素宽高（v4.6.19）：等高行布局要按真实宽高比排，
    /// 只有时间线这种「按比例铺」的视图才需要，其它调用省下这批文件头读取。
    #[serde(default, deserialize_with = "crate::api::boolish")]
    pub dims: Option<bool>,
    /// 排序：mtime_desc（默认）/ mtime_asc / name_asc / name_desc / size_desc / size_asc
    ///
    /// `count_*` 只有相册墙认（媒体列表里「一本册子有多少条」没有意义）。
    pub sort: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaItem {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified: Option<u64>,
    pub kind: &'static str,
    pub ext: String,
    /// 所在目录（相册聚合用）
    pub folder: String,
    /// 音频内嵌 ID3 标题/艺术家/专辑（其它类型为 null）
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// 是否有内嵌封面（`APIC`/`PIC`），为 true 时前端才去拉 `/api/media/cover`
    pub cover: bool,
    /// 主色调占位（ThumbHash，base64）；缩略图还没生成过时为 null
    pub hash: Option<String>,
    /// 由 ThumbHash 解出的平均色（#rrggbb），前端做模糊/纯色占位
    pub color: Option<String>,
    /// 同目录同名字幕（.vtt / .srt）的路径，没有则为 null
    pub subtitle: Option<String>,
    /// 是否有同目录同名歌词（.lrc，v4.9.21）。只对音频有意义；`false` 时前端
    /// 不必再发一次注定 404 的请求 —— SMB 上那次 404 要几百毫秒到几秒。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_lyrics: Option<bool>,
    /// 音频时长（毫秒，v4.9.5）。只对 `kind == audio` 有意义；算不出来时为 null
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 图片真实像素宽高（v4.6.19，仅 `dims=1` 时返回）：时间线的等高行要按真实
    /// 宽高比算格子宽度。ThumbHash 里也存了比例，但只量化到 3/5/7 几档，铺出来会失真。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// 各类型总数：一键切换分区时不必等全部翻完就知道「库里到底有多少」
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct KindCounts {
    pub image: usize,
    pub video: usize,
    pub audio: usize,
}

#[derive(Debug, Serialize)]
pub struct BrowseResult {
    pub root: String,
    pub items: Vec<MediaItem>,
    /// 本次真正 readdir 到的目录项数（诊断用，前端不展示）
    pub scanned: usize,
    /// 命中 `kind` 过滤的总条数（不是本页条数）
    pub total: usize,
    pub counts: KindCounts,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// 游标：只记上一页最后一条的排序主键 + 展示路径（keyset，不用 offset）。
///
/// v4.9.0 起主键是**字符串**：时间/体积是十进制数字串，名称是自然序键。
/// 老游标（v4.8.x）只有一个数字 `m`，继续认 —— 否则用户翻页途中刷新页面
/// 会莫名其妙回到第一页。
#[derive(Debug, Serialize, Deserialize)]
struct MediaCursor {
    /// 排序主键
    #[serde(default)]
    k: String,
    /// 兼容字段：v4.8.x 游标里的 mtime
    #[serde(default, skip_serializing)]
    m: Option<u64>,
    /// 次级键：展示路径（唯一，兜底保证顺序稳定）
    p: String,
}

impl MediaCursor {
    /// 主键原文；老游标回退成 mtime 的十进制串
    fn key(&self) -> Option<String> {
        if !self.k.is_empty() {
            return Some(self.k.clone());
        }
        self.m.map(|mtime| mtime.to_string())
    }
}

#[derive(Debug, Deserialize)]
pub struct AlbumsQuery {
    pub path: Option<String>,
    /// 目录树向下钻取的层数（每一层里「直接含媒体文件」的目录都算一本相册）
    pub depth: Option<usize>,
    /// image / video / audio（默认 image）——影视库与音乐库的「按文件夹」视图共用本接口
    pub kind: Option<String>,
    /// 单页相册数（默认 300，上限 1000）
    pub limit: Option<usize>,
    /// 上一页返回的 `next_cursor`
    pub cursor: Option<String>,
    /// 排序维度：mtime（默认，最近有媒体的在前）/ path（目录路径升序，同父目录的相邻）
    ///
    /// 文件夹墙按路径排是用户要的「相近的文件夹排在一起」：mtime 会把不同父目录
    /// 的册子按「最后一张照片的日期」打散，翻找时毫无方位感（v4.6.18）。
    pub sort: Option<String>,
    /// 强制穿透目录快照重扫（与媒体列表同一口径）
    #[serde(default, deserialize_with = "crate::api::boolish")]
    pub refresh: Option<bool>,
}

/// 相册清单分页结果（与媒体列表同一套游标口径）
#[derive(Debug, Serialize)]
pub struct AlbumsResult {
    pub root: String,
    pub items: Vec<Album>,
    /// 命中过滤的相册总数（不是本页条数）
    pub total: usize,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// 相册（媒体库「按文件夹」视图的卡片，设计文档 3.4.3）。
///
/// 与 v2.8 的相册视图同一口径：**有媒体文件的目录就是一本相册**，
/// 挂载目录本身也算（根目录里直接放的照片不该凭空消失）。
/// `count == 0` 的目录绝不出现在结果里 —— 空文件夹就是空壳卡片。
/// 图片库/影视库/音乐库共用本结构（`/api/media/albums?kind=`）。
#[derive(Debug, Clone, Serialize)]
pub struct Album {
    pub name: String,
    pub path: String,
    /// 该目录**第一层**的图片数量（与点进去看到的条数一致）
    pub count: usize,
    /// 是否就是扫描起点（挂载目录）——前端据此显示「根目录」之类的标签
    pub is_root: bool,
    /// 封面 = 该相册里**最新**的一张图片
    pub cover: Option<String>,
    /// 封面的 ThumbHash 与平均色（前端模糊打底，避免整块跳色）
    pub cover_hash: Option<String>,
    pub cover_color: Option<String>,
    /// 相册内最新一张图片的修改时间（排序用）
    pub modified: Option<u64>,
    /// 相册内最早一张图片的修改时间（v4.6.23）：卡片副标题展示「2002/1 – 2012/6」
    /// 这样的时间范围，和 Immich 的相册卡一致。缺失（时间戳为 0）时不出这一行
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_modified: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct StorageQuery {
    /// 当前目录或文件；空 = 默认挂载点根
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CoverQuery {
    pub path: String,
}

/// `browse` 的返回元组：`(items, scanned, total, counts, has_more, next_cursor)`
type BrowsePage = (
    Vec<MediaItem>,
    usize,
    usize,
    KindCounts,
    bool,
    Option<String>,
);

/// `albums` 的返回元组：`(items, total, has_more, next_cursor)`
type AlbumPage = (Vec<Album>, usize, bool, Option<String>);

/// 扫描时要跳过的目录名：应用自身的构建 / 依赖产物不算媒体库。
///
/// 缩略图缓存目录（默认 `<data>/thumbnails`）不在这里按名字排除 ——
/// 它由 `core::cache_dir` 按**精确路径**排除，用户的相册目录叫 `data`/`thumbnails`
/// 也不会被误伤；文件管理里所有目录照常可见。
const SKIP_DIRS: &[&str] = &[
    // 程序自身的工作目录：文件管理仍可浏览，但媒体库不能把项目截图、
    // 品牌素材、测试图片收进来并预生成缩略图。
    "asmoday",
    "node_modules",
    ".git",
    "dist",
    "target",
    ".shots",
];

/// 扫描阶段只保留「排序 + 分类」必需的最小字段。
///
/// ID3 标签、外挂字幕、ThumbHash 都推迟到分页切片之后再算：这几件事原来对目录里
/// 每一条都执行，几千首歌的库点开一次要开几千个文件句柄，首屏全卡在这里。
struct RawMedia {
    name: String,
    path: PathBuf,
    display: String,
    folder: String,
    size: u64,
    /// 归一化后的 mtime（缺失记 0，降序时自然沉底）
    mtime: u64,
    kind: &'static str,
    ext: String,
}

/// 一条软链接最多跟几跳：软链接链极少超过两跳，8 足够，也挡得住人为构造的死循环。
const MAX_LINK_HOPS: usize = 8;

/// 一次扫描内的链接归属：同一份真实内容在**一座**媒体库里只出现一次。
///
/// 软链接不是新文件。`~/Pictures` 和指向它的 `~/album` 是同一批照片，媒体库把它们
/// 数成两份会让计数、相册墙、时间线全都虚高。所以按「谁的展示路径更该出现」排优先级：
///
/// 1. 链接目标**本来就在媒体根之内**（且按本次的深度 / 过滤规则本来就会被走到）→
///    不跟这条链接，让真实位置自己进库；
/// 2. 目标在根之外（外接盘、别的分区）→ 按链接位置收进来，这正是链接的用途；
/// 3. 多条链接指向同一个根外目标 → 只留最先遇到的那条（目录另有 `seen_real` 兜底）。
///
/// 判定只看「目标真实位置相对媒体根的层号 + 目录过滤规则」，不依赖遍历顺序：链接
/// 完全可能比它指向的真实目录先被 readdir 到，靠「先到先得」去重会两边都收。
/// 代价是每个链接一次 `canonicalize`（外加一次根），不逐文件解析 —— 库内真实位置的
/// 可见性用算术就能算出来，不必去 stat 每一个文件。
struct LinkPolicy {
    /// 媒体根的规范路径；拿不到（根不可读 / UNC 掉线）时退化成「不判库内」，
    /// 链接按老口径全跟，总比整座库突然变空要好
    root_real: Option<PathBuf>,
    /// 媒体根的字面路径，拼「库内真实位置」做缩略图缓存目录判定用
    root_display: PathBuf,
    /// 本次扫描的深度（根之下还能往下走几层）
    depth: usize,
    /// 已经由链接收进来的真实文件：两条链接指向同一文件时只留一条
    files: std::collections::HashSet<PathBuf>,
}

impl LinkPolicy {
    fn new(root: &Path, depth: usize) -> Self {
        Self {
            root_real: std::fs::canonicalize(root).ok(),
            root_display: root.to_path_buf(),
            depth,
            files: std::collections::HashSet::new(),
        }
    }

    /// 目标真实位置是不是「本来就在这次的扫描范围里」。
    ///
    /// `self_is_dir` 表示目标自身还要被走进去（目录）：它自己的层号必须小于深度；
    /// 文件只要祖先目录都在范围内就够了（目录里的文件总是收的）。
    fn already_inside(&self, real: &Path, self_is_dir: bool) -> bool {
        let Some(root_real) = self.root_real.as_deref() else {
            return false;
        };
        let Ok(rel) = real.strip_prefix(root_real) else {
            return false;
        };
        let parts: Vec<&std::ffi::OsStr> = rel.iter().collect();
        if parts.is_empty() {
            // 目标就是媒体根本身：走树必然从它开始
            return self_is_dir;
        }
        // 祖先目录的个数 = 目标自身的层号（根 = 0）
        let ancestors = parts.len() - 1;
        let reached = if self_is_dir {
            ancestors < self.depth
        } else {
            ancestors <= self.depth
        };
        if !reached {
            return false;
        }
        // 祖先里只要有一层是隐藏目录 / SKIP_DIRS / 缩略图缓存目录，真实位置就走不到
        let mut walked = self.root_display.clone();
        for part in parts.iter().take(ancestors) {
            let name = part.to_string_lossy();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.to_lowercase().as_str()) {
                return false;
            }
            walked.push(*part);
            if crate::core::cache_dir::is_cache_dir_lexical(&walked) {
                return false;
            }
        }
        true
    }

    /// 登记一条由链接带入的文件；`false` = 这份内容已经收过，丢掉这条链接
    fn claim_file(&mut self, real: &Path) -> bool {
        self.files.insert(real.to_path_buf())
    }
}

/// 把整棵树同步进索引（v4.7.0），返回本次真正 readdir 到的目录项数（诊断用）。
///
/// 窗口期（[`media_index::FRESH`] 秒）内直接返回 0 —— 一个目录都不碰，分页与计数
/// 全走 SQL，这就是「翻页不再越翻越木」的来源。
///
/// 窗口期外仍要把树走一遍，但只做「stat 目录 + 读目录快照」：目录 mtime 与索引里
/// 记的一致就不写库，也不重建两万条 `RawMedia`、不排序，比旧实现便宜一个量级。
/// （目录 mtime 不会因子目录内容变化而变化，所以想零延迟只能 stat 全树。）
/// 索引同步的触发方式（v4.8.0）。
///
/// 三者的差别只在「跳过什么」：
/// - 请求落在新鲜窗口内 → 一步 IO 都不做（这是常规浏览路径）；
/// - 用户点「重新扫描」→ 连目录戳都不信，整棵树重写；
/// - 后台轮询 → **不查窗口**（它自己就是来续窗口的），但目录戳一致仍然跳过写库。
///   后台要是也走窗口判断，每次都会在第一行就返回，永远不干活。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncMode {
    Request,
    Force,
    Background,
}

impl SyncMode {
    /// 是否强制重写所有目录行（无视目录戳）
    fn refresh(self) -> bool {
        matches!(self, Self::Force)
    }

    /// 是否服从「新鲜窗口」：窗口内直接返回 0
    fn honors_window(self) -> bool {
        matches!(self, Self::Request)
    }
}

/// 同步串行闸（v4.9.20）：旧实现整棵树都握着索引连接的 `Mutex`，两轮扫描
/// 天然互斥；拆成短锁后必须自己保证「请求触发的 Force」与「后台轮询」不
/// 交错重写同一目录。全进程一把，等待语义与旧版（排在 DB Mutex 后面）一致。
static SYNC_SERIAL: LazyLock<std::sync::Mutex<()>> = LazyLock::new(|| std::sync::Mutex::new(()));

/// 一批目录的读取结果：`(路径, 层号, 是否经链接进入, 目录 mtime 戳, 读出的条目)`。
///
/// 最后一项为 `None` 表示这一层读不动（挂载点掉线 / 权限不足），
/// 既不能重写它的索引行，也不能让 `prune` 把它当删除（v4.9.18）。
type DirListing = (
    PathBuf,
    usize,
    bool,
    Option<i64>,
    Option<Vec<crate::core::dir_cache::MediaEntry>>,
);

/// 走一遍树并把每个目录的结果写进索引
///
/// 与 `scan_raw` 的口径必须完全一致（junk / svg / SKIP_DIRS / 深度 / 分类），
/// 否则「索引版」和「回退版」会给出两套结果。
/// 走树时攒下来的「待写目录」：readdir 已经做完，只等一个短事务写进去
struct PendingDir {
    dir: String,
    depth: i64,
    stamp: i64,
    assets: Vec<media_index::Asset>,
}

/// 图片像素宽高的进程内缓存（v4.6.19）。
///
/// 时间线的等高行要按真实宽高比排，`image::image_dimensions` 只读文件头，但一页
/// 最多 300 张、网盘挂载点上的 open 并不便宜，所以按「路径 + mtime + 大小」记住结果：
/// 同一张图反复翻页只碰一次磁盘，文件被替换（mtime/大小变了）会自动重读。
struct DimEntry {
    mtime: u64,
    size: u64,
    dims: Option<(u32, u32)>,
}

static IMAGE_DIMS: LazyLock<Mutex<HashMap<PathBuf, DimEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 缓存的条目上限：够放十万张图，超了就整体清空重来（画廊场景极少走到）
const IMAGE_DIMS_CAP: usize = 100_000;

/// 一页里并发读图头的线程数（v4.9.3）。
///
/// 网盘上单次 `open + read` 是 200~400ms：120 张串行就是 40 秒以上（用户实测
/// 45000ms，就是「图片库比文件夹视图慢几十倍」的唯一原因 —— 文件夹墙根本不读文件头）。
/// 并发在这里是纯收益：请求重叠的是网络往返，不是磁盘寻道。
const DIMS_THREADS: usize = 6;

/// `(位置, 缓存键, 真实路径, mtime, size)`：一个待读的图头
type DimJob = (usize, String, PathBuf, u64, u64);

/// `(位置, 缓存键, mtime, size, 宽高)`
type DimResult = (usize, String, u64, u64, Option<(u32, u32)>);

/// 一页媒体元数据的**待写回记录**（v4.9.22）。
///
/// `build_items` 在锁外读盘后把新结果攒在这里，由调用方在锁内一次性写回。
#[derive(Default)]
struct MetaWrites {
    dims: Vec<(String, u64, u64, u32, u32)>,
    tags: Vec<(String, u64, u64, crate::core::audio_tags::TrackTags)>,
    durations: Vec<(String, u64, u64, u64)>,
    subtitles: Vec<(String, u64, Option<String>)>,
    lyrics: Vec<(String, u64, Option<String>)>,
}

impl MetaWrites {
    fn is_empty(&self) -> bool {
        self.dims.is_empty()
            && self.tags.is_empty()
            && self.durations.is_empty()
            && self.subtitles.is_empty()
            && self.lyrics.is_empty()
    }
}

/// 一页媒体元数据的缓存快照：**锁内查一次，锁外做 IO，锁内写一次**。
///
/// 拆出来的原因（v4.9.22）：`build_items` 要为一页 120 条做 ID3 解析、图头读取、
/// 目录枚举，在 SMB 上是几十秒级的 IO。以前这些全在 `MediaIndex::with_conn` 里跑，
/// 等于**持着索引的 std Mutex 做网络 IO** —— 期间缩略图、相册、计数、保存配置
/// 全部排在同一把锁后面；再叠加 async handler 直接同步抢锁，几个核就被钉死，
/// 表现为「打开一个大相册，整个站点打不开」。
#[derive(Default)]
struct PageMeta {
    /// 索引可用时才有值：false 表示不读也不写缓存（纯内存回退路径）
    enabled: bool,
    dims: HashMap<String, (u32, u32)>,
    tags: HashMap<String, crate::core::audio_tags::TrackTags>,
    durations: HashMap<String, u64>,
    subtitles: HashMap<String, Option<String>>,
    lyrics: HashMap<String, Option<String>>,
    writes: MetaWrites,
}

impl PageMeta {
    /// 锁内执行：把这一页会用到的缓存一次性取出来（只查库，不碰磁盘）
    fn prefetch(conn: &rusqlite::Connection, raw: &[RawMedia]) -> Self {
        let mut image_keys: Vec<(&str, u64, u64)> = Vec::new();
        let mut audio_keys: Vec<(&str, u64, u64)> = Vec::new();
        let mut sub_keys: Vec<(&str, u64)> = Vec::new();
        let mut lyric_keys: Vec<(&str, u64)> = Vec::new();
        for entry in raw {
            match entry.kind {
                "image" => image_keys.push((entry.display.as_str(), entry.mtime, entry.size)),
                "audio" => {
                    audio_keys.push((entry.display.as_str(), entry.mtime, entry.size));
                    // 歌词表与字幕表同结构但语义不同：音频查歌词，视频查字幕，
                    // 不能拿视频路径去问歌词表（会把「确认没有」写进错误的表）
                    lyric_keys.push((entry.display.as_str(), entry.mtime));
                }
                "video" => sub_keys.push((entry.display.as_str(), entry.mtime)),
                _ => {}
            }
        }

        Self {
            enabled: true,
            dims: media_index::dims_get_many(conn, &image_keys),
            tags: media_index::tags_get_many(conn, &audio_keys),
            durations: media_index::durations_get_many(conn, &audio_keys),
            subtitles: media_index::subtitles_get_many(conn, &sub_keys),
            lyrics: media_index::lyrics_get_many(conn, &lyric_keys),
            writes: MetaWrites::default(),
        }
    }

    /// 锁内执行：把锁外探测到的新结果一次性写回
    fn flush(conn: &rusqlite::Connection, writes: &MetaWrites) {
        if writes.is_empty() {
            return;
        }
        let dims: Vec<(&str, u64, u64, u32, u32)> = writes
            .dims
            .iter()
            .map(|(path, mtime, size, w, h)| (path.as_str(), *mtime, *size, *w, *h))
            .collect();
        media_index::dims_put_many(conn, &dims);
        let tags: Vec<(&str, u64, u64, &crate::core::audio_tags::TrackTags)> = writes
            .tags
            .iter()
            .map(|(path, mtime, size, tags)| (path.as_str(), *mtime, *size, tags))
            .collect();
        media_index::tags_put_many(conn, &tags);
        let durations: Vec<(&str, u64, u64, u64)> = writes
            .durations
            .iter()
            .map(|(path, mtime, size, ms)| (path.as_str(), *mtime, *size, *ms))
            .collect();
        media_index::durations_put_many(conn, &durations);
        let subs: Vec<(&str, u64, Option<&str>)> = writes
            .subtitles
            .iter()
            .map(|(path, mtime, sub)| (path.as_str(), *mtime, sub.as_deref()))
            .collect();
        media_index::subtitles_put_many(conn, &subs);
        let lyrics: Vec<(&str, u64, Option<&str>)> = writes
            .lyrics
            .iter()
            .map(|(path, mtime, lrc)| (path.as_str(), *mtime, lrc.as_deref()))
            .collect();
        media_index::lyrics_put_many(conn, &lyrics);
    }
}

// ---------------------------------------------------------------------------
// 照片库相册视图（设计文档 3.4.3）
// ---------------------------------------------------------------------------

/// 相册扫描结果：只留卡片必需的字段，封面 ThumbHash 推迟到分页切片之后。
struct RawAlbum {
    name: String,
    /// 展示路径（同时是游标里的次级排序键）
    path: String,
    count: usize,
    is_root: bool,
    /// 封面真实路径（算 ThumbHash 用；展示串已换成 `/` 分隔，拿它算 key 会与缩略图不一致）
    cover_path: Option<PathBuf>,
    /// 归一化后的 mtime（缺失记 0，降序时沉底）
    mtime: u64,
    /// 最早一张图的时间戳（0 = 未知）
    first_mtime: u64,
    /// 册内媒体总字节数（v4.9.0：按体积排序）
    bytes: u64,
}

// ---------------------------------------------------------------------------
// 播放进度 / 收藏（favorites 与 play_history 表，设计文档 4.1）
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ProgressBody {
    pub path: String,
    /// 播放进度（秒）
    pub progress: i64,
}

#[derive(Debug, Deserialize)]
pub struct FavoriteBody {
    pub path: String,
    #[serde(default)]
    pub favorite: bool,
}

#[cfg(test)]
mod tests;
