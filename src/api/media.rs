//! 媒体库接口（设计文档 3.4）：缩略图 + 媒体索引。
//!
//! 媒体索引只做「按目录扫描 + 分类」，不做刮削、不联网。
//! 视频封面可选：配置了外部 FFmpeg 才截首帧，否则回占位图。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;
use crate::api::auth::AuthUser;
use crate::core::config::MediaSymlinkScope;
use crate::core::ffmpeg;
use crate::core::fs::{self, FsError};
use crate::core::media_index::{self, MediaIndex, Scope};
use crate::core::thumbnail::{PLACEHOLDER_SVG, ThumbOutcome, Thumbnailer};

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

fn encode_cursor(key: &str, display: &str) -> String {
    let cursor = MediaCursor {
        k: key.to_string(),
        m: None,
        p: display.to_string(),
    };
    let json = serde_json::to_vec(&cursor).unwrap_or_default();
    data_encoding::BASE64URL_NOPAD.encode(&json)
}

fn decode_cursor(raw: &str) -> Option<MediaCursor> {
    let bytes = data_encoding::BASE64URL_NOPAD
        .decode(raw.trim().as_bytes())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 把游标规整成 `(主键, 路径)`；主键形态与排序维度不匹配就当没传（回第一页）。
///
/// 宁可重来一页，也不要把一个解析不出的键塞进 SQL —— 那会悄悄返回空页，
/// 用户看到的是「翻页翻丢了」，比回到第一页难排查得多。
fn cursor_key(sort: media_index::Sort, cursor: Option<&MediaCursor>) -> Option<(String, String)> {
    let cur = cursor?;
    let key = cur.key()?;
    match sort.key {
        media_index::SortKey::Name => {
            if key.is_empty() {
                return None;
            }
        }
        _ => {
            key.parse::<i64>().ok()?;
        }
    }
    Some((key, cur.p.clone()))
}

/// 游标之后的起始下标（`raw` 必须已按同一 `sort` 排好）
///
/// `partition_point` 要的是「**落在游标之前（含游标自身）**」这个单调前缀，
/// 不是「在游标之后」—— 降序时主键大的在前，判断方向也跟着反过来。
fn page_start(raw: &[RawMedia], sort: media_index::Sort, key: Option<&(String, String)>) -> usize {
    let Some((cursor_key, cursor_path)) = key else {
        return 0;
    };
    raw.partition_point(|item| {
        let order = compare_media_key(item, sort.key, cursor_key);
        match order {
            Ordering::Greater if sort.is_desc() => true,
            Ordering::Less if !sort.is_desc() => true,
            Ordering::Equal => item.display.as_str() <= cursor_path.as_str(),
            _ => false,
        }
    })
}

fn compare_media_key(item: &RawMedia, key: media_index::SortKey, cursor_key: &str) -> Ordering {
    match key {
        media_index::SortKey::Name => media_index::natural_key(&item.name)
            .as_str()
            .cmp(cursor_key),
        media_index::SortKey::Size => item.size.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
        _ => item.mtime.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
    }
}

/// 一条记录在某个维度上的游标主键（索引路径与内存路径必须生成同一种形态）
fn sort_cursor_key(item: &RawMedia, key: media_index::SortKey) -> String {
    match key {
        media_index::SortKey::Name => media_index::natural_key(&item.name),
        media_index::SortKey::Size => item.size.to_string(),
        _ => item.mtime.to_string(),
    }
}

/// 内存回退路径的整表排序（索引不可用时才会用到）
fn sort_media(raw: &mut [RawMedia], sort: media_index::Sort) {
    raw.sort_by(|a, b| {
        let by_key = match sort.key {
            media_index::SortKey::Name => {
                media_index::natural_key(&a.name).cmp(&media_index::natural_key(&b.name))
            }
            media_index::SortKey::Size => a.size.cmp(&b.size),
            _ => a.mtime.cmp(&b.mtime),
        };
        let by_key = if sort.is_desc() {
            by_key.reverse()
        } else {
            by_key
        };
        by_key.then_with(|| a.display.cmp(&b.display))
    });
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

fn placeholder() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        PLACEHOLDER_SVG,
    )
        .into_response()
}

fn fs_error(err: FsError) -> Response {
    crate::api::error::fs_error(&err)
}

/// 允许根集合：走 `mounts_for` 的 10 秒缓存（v4.9.22）。
///
/// 以前每请求 `fs::load_roots` 都会对每个挂载点做 `canonicalize` + `is_dir`；
/// 缩略图一页 120 个请求、播放器一次播放几十个 Range 请求，全都在 async worker
/// 上同步付这个代价 —— 一个离线 SMB 挂载点就能让整个站点打不开。
async fn roots_for(state: &AppState) -> crate::core::fs::RootSet {
    let set = crate::api::files::mounts_for(state).await;
    let follow_symlinks = state.config.read().await.system.follow_symlinks;
    fs::root_set_from_mounts(&set, follow_symlinks)
}

/// 路径所属挂载点的 id（收藏 / 播放历史的分区键，设计文档 4.1）。
///
/// 找不到归属时回空串 —— 那代表「进程 cwd 兜底」的隐式根，也是老库迁移过来的
/// 记录的取值，两者必须一致，否则同一个路径会分裂成两条记录。
async fn mount_of(state: &AppState, display: &str) -> String {
    crate::api::files::mounts_for(state)
        .await
        .find_by_path_text(display)
        .map(|mount| mount.info.id.clone())
        .unwrap_or_default()
}

async fn resolve_default(state: &AppState, requested: Option<&str>) -> Result<PathBuf, FsError> {
    let roots = roots_for(state).await;
    match requested.map(str::trim).filter(|p| !p.is_empty()) {
        Some(raw) => fs::resolve_existing(raw, &roots.allowed, roots.follow_symlinks),
        None => {
            let Some(root) = roots.default_root() else {
                return Err(FsError::NotFound("没有可用的挂载点".to_string()));
            };
            let path = root.path.clone();
            fs::resolve_existing(&path, &roots.allowed, roots.follow_symlinks)
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct StorageQuery {
    /// 当前目录或文件；空 = 默认挂载点根
    pub path: Option<String>,
}

/// GET /api/files/storage?path=…
///
/// 返回当前目录所在文件系统的 total / used / available（字节）。
/// 口径与 FileBrowser 一致：used = total - available。
pub async fn storage(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<StorageQuery>,
) -> Response {
    let path = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        Err(err) => return fs_error(FsError::Io(format!("读取目录信息失败：{err}"))),
    };
    let dir = if meta.is_dir() {
        path
    } else {
        path.parent().map(Path::to_path_buf).unwrap_or(path)
    };
    let usage = tokio::task::spawn_blocking(move || crate::core::disk_usage::usage(&dir))
        .await
        .ok()
        .and_then(Result::ok);
    match usage {
        Some(usage) => Json(json!({
            "total": usage.total,
            "used": usage.used,
            "available": usage.available,
        }))
        .into_response(),
        None => fs_error(FsError::Io("无法读取磁盘容量".to_string())),
    }
}

/// GET /api/files/thumb?path=…&w=320&v=<指纹>
///
/// `v` 是前端带回来的内容指纹（媒体的 `modified`）。**对上了才给长缓存**：URL 一变
/// 内容必变，浏览器可以 `immutable` 一年不再回头问；对不上（老书签、内容刚改）
/// 退回 `no-cache` + ETag 304。这条是「改了缩略图规则但浏览器还抱着旧图」的解药——
/// 光改服务端缓存键没用，URL 不变浏览器永远不会重新请求。
pub async fn thumb(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<ThumbQuery>,
    headers: HeaderMap,
) -> Response {
    // 排障用（v4.9.7）：网盘上「卡」到底是路径解析、metadata 还是真生成，
    // 一条日志就能分开 —— 否则只能靠猜。
    let started = std::time::Instant::now();
    let path = match resolve_default(&state, Some(&query.path)).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let resolve_ms = started.elapsed().as_millis();

    // .asmoday-part 临时文件不可预览（设计文档 3.2.6.4，v3.4.0）：直接回占位图
    if crate::core::path_guard::is_part_path(&path) {
        return placeholder();
    }

    // 一次异步 metadata 拿全（v4.9.7）。以前这里 `path.is_dir()` 一次、
    // `effective_width` 里再 open 源图读图头一次、`fingerprint` 又一次、
    // `mtime_secs` 又一次、`get()` 内部还要重复一遍 —— 每个缩略图请求碰 6 次源文件。
    // SMB 上单次 100~400ms，一页 120 张就是几十秒，这就是三个库一起「卡」的根因。
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        // 文件没了 / 无权限：和以前一样给占位图，不要 500
        Err(_) => return placeholder(),
    };
    if meta.is_dir() {
        return placeholder();
    }
    let meta_ms = started.elapsed().as_millis();
    let source_len = meta.len();
    let source_mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = fs::extension_of_name(&name);
    let (kind, _) = fs::classify_name(&name, &ext, false);

    let width = query.w.unwrap_or(if kind == "video" { 480 } else { 320 });
    // 图片的实体宽度 = min(请求宽度, 源图长边)：小图不放大，所以不同档位请求
    // 拿到的是同一份字节，ETag 也必须跟着落在同一个宽度上（否则同一实体两个 ETag）。
    let effective = if kind == "image" {
        // 宽高缓存（`media_dims`）里通常已经有这张图 —— 列表接口铺时间线时就写进去了。
        // 命中就完全不碰源文件；miss 才读一次图头，且放阻塞线程池，不占 runtime。
        //
        // 查询本身也必须进阻塞池（v4.9.22）：`MediaIndex` 用的是 std Mutex，
        // 而 browse 会在持锁期间做整页网盘 IO（几秒到几十秒）。缩略图一页 120 个
        // 请求，直接在 worker 上抢这把锁，几个核就全被钉死，整个站点失去响应。
        let cache_key = path.to_string_lossy().to_string();
        let index = state.media_index.clone();
        let probe_key = cache_key.clone();
        let cached = tokio::task::spawn_blocking(move || {
            index
                .with_conn(|conn| {
                    Ok(crate::core::media_index::dims_get_many(
                        conn,
                        &[(probe_key.as_str(), source_mtime, source_len)],
                    ))
                })
                .and_then(|map| map.get(&probe_key).copied())
        })
        .await
        .ok()
        .flatten()
        .filter(|(w, h)| *w > 0 && *h > 0);
        match cached {
            Some((w, h)) => width.clamp(64, 1024).min(w.max(h)),
            None => {
                let probe = path.clone();
                tokio::task::spawn_blocking(move || Thumbnailer::effective_width(&probe, width))
                    .await
                    .unwrap_or(width)
            }
        }
    } else {
        width
    };

    // 内容指纹 → ETag。前端 url 里的 `v` 是源文件的 mtime，**与当前 mtime 一致**说明
    // 这条链接代表的就是这一版字节，可以放心长缓存；不一致（老链接、文件刚改）就每次
    // 回源校验，命中只花一次 304。
    let fingerprint = Thumbnailer::fingerprint_from(source_len, source_mtime);
    let etag = format!("\"{fingerprint}-{effective}\"");
    let mtime = source_mtime;
    let versioned = query
        .v
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|value| value == mtime);
    let cache_control = if versioned {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag))
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control.to_string()),
            ],
            Body::empty(),
        )
            .into_response();
    }

    // 一次解析复用：图片缩略图用它编码 WebP（3.4），视频封面用它截首帧
    let ffmpeg_bin = {
        let configured = {
            let config = state.config.read().await;
            config.media.ffmpeg_path.clone()
        };
        ffmpeg::resolve(&configured)
            .path
            .filter(|bin| bin.is_file())
    };
    // 可选：视频封面优先用 ffmpegthumbnailer（默认 seek 10%、可读内嵌封面），
    // 失败自动回退上面的 FFmpeg。
    let thumbnailer_bin = {
        let configured = {
            let config = state.config.read().await;
            config.media.ffmpegthumbnailer_path.clone()
        };
        crate::core::ffmpegthumbnailer::resolve(&configured)
            .path
            .filter(|bin| bin.is_file())
    };

    let (outcome, fresh) = match kind {
        "image" => {
            let key = crate::core::thumbnail::ThumbKey {
                width: effective,
                fingerprint: fingerprint.clone(),
                fresh_write: crate::core::thumbnail::is_fresh_write_parts(source_len, source_mtime),
            };
            state
                .thumbnails
                .get_prepared(&path, key, ffmpeg_bin.as_deref())
                .await
        }
        "video" => {
            // 影视库封面：优先 ffmpegthumbnailer，回退到外部 FFmpeg 截首帧；
            // 只要两者有一个可用就尝试，两个都不可用或失败一律回占位图。
            let outcome = if ffmpeg_bin.is_none() && thumbnailer_bin.is_none() {
                ThumbOutcome::Placeholder
            } else {
                // 指纹与「正在写盘」都用上面那份 metadata，不再重复 stat
                state
                    .thumbnails
                    .video_poster_prepared(
                        &path,
                        ffmpeg_bin.as_deref(),
                        thumbnailer_bin.as_deref(),
                        width,
                        Thumbnailer::poster_fingerprint_from(source_len, source_mtime),
                        crate::core::thumbnail::is_fresh_write_parts(source_len, source_mtime),
                    )
                    .await
            };
            (outcome, None)
        }
        // 音频/其它：没有可截的帧，统一占位（设计文档 8.3）
        _ => (ThumbOutcome::Placeholder, None),
    };

    // 200ms 以上就值得看一眼：本地盘正常是几毫秒，出现在这里基本就是网盘 IO
    let total_ms = started.elapsed().as_millis();
    if total_ms >= 200 {
        crate::log_warn!(
            "slow thumbnail {}ms (path resolve {} / metadata {} / read {}) {}",
            total_ms,
            resolve_ms,
            meta_ms - resolve_ms,
            total_ms - meta_ms,
            path.display()
        );
    }

    // 新鲜 ThumbHash 入库（v2.8.2：SQLite，不再落 .th 旁路文件）
    //
    // 也放阻塞池（v4.9.22）：写库要新开连接，busy 时最长等 5 秒；一页 120 张
    // 缩略图就是 120 次，直接在 worker 上做会和「整页都在等」叠加成卡顿。
    if let Some(fresh) = fresh {
        let auth = Arc::clone(&state.auth);
        tokio::task::spawn_blocking(move || auth.thumb_hash_set(&fresh.key, &fresh.value));
    }

    match outcome {
        ThumbOutcome::Ready(rendered) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, rendered.mime.to_string()),
                (header::CACHE_CONTROL, cache_control.to_string()),
                (header::ETAG, etag),
            ],
            Body::from(rendered.bytes),
        )
            .into_response(),
        // 拥塞 / 文件仍在写入：503 让 `<img>` 报错，前端调度器按退避重试；
        // 回 200 占位图会让浏览器认为「已加载」，那块灰再也不动。
        ThumbOutcome::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::RETRY_AFTER, "1".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            Body::empty(),
        )
            .into_response(),
        ThumbOutcome::Placeholder => placeholder(),
    }
}

#[derive(Debug, Deserialize)]
pub struct CoverQuery {
    pub path: String,
}

/// GET /api/media/cover?path=…：音频内嵌封面（设计文档 3.4 音乐库）。
///
/// 直接吐原图字节，不做二次编码；没有封面回 404，前端按 `cover` 标记本来就不会请求。
pub async fn cover(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<CoverQuery>,
) -> Response {
    let path = match resolve_default(&state, Some(&query.path)).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };

    // 缓存键带文件指纹：标签一改 mtime 就变，不会读到旧封面
    let meta = tokio::fs::metadata(&path).await.ok();
    let mtime = meta
        .as_ref()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs())
        .unwrap_or(0);
    let size = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
    let key = crate::core::cover_cache::key(path.to_string_lossy().to_string(), mtime, size);

    if let Some(hit) = state.covers.lookup(&key) {
        return cover_response(hit);
    }

    // 一屏十几行封面同时打 SMB 会把共享拖到十秒级，过闸再读（v4.9.21）。
    //
    // 等闸必须限时（v4.9.22）：许可只 4 个，共享盘一旦有 4 个读卡住，
    // 之后所有封面请求都会无限期挂起（连浏览器都在等）。
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        state.covers.acquire(),
    )
    .await
    {
        Ok(permit) => permit,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (header::RETRY_AFTER, "1".to_string()),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                Body::empty(),
            )
                .into_response();
        }
    };
    // 等闸期间别人可能已经填好了
    if let Some(hit) = state.covers.lookup(&key) {
        return cover_response(hit);
    }
    // 读盘同样限时：坏文件 / 离线共享上 read_cover 没有自己的超时
    let read = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || crate::core::audio_tags::read_cover(&path)),
    )
    .await
    {
        Ok(read) => read,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [
                    (header::RETRY_AFTER, "2".to_string()),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
                Body::empty(),
            )
                .into_response();
        }
    };
    drop(permit);

    let cover = match read {
        Ok(Some(cover)) => Some(Arc::new(cover)),
        _ => None,
    };
    state.covers.store(key, cover.clone());
    cover_response(cover)
}

/// 封面响应：正式结果与负缓存走同一出口，头信息只写一处
fn cover_response(cover: Option<Arc<crate::core::audio_tags::Cover>>) -> Response {
    match cover {
        Some(cover) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, cover.mime.clone()),
                (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            ],
            Body::from(cover.data.clone()),
        )
            .into_response(),
        None => crate::api::error::api_error(
            StatusCode::NOT_FOUND,
            "COVER_NOT_FOUND",
            "this track has no embedded cover",
        ),
    }
}

/// GET /api/media/browse?path=…&kind=image&depth=2
pub async fn browse(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<BrowseQuery>,
) -> Response {
    let root = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    if !root.is_dir() {
        return fs_error(FsError::BadRequest("目标不是目录".to_string()));
    }

    let wanted: Vec<&'static str> = match query.kind.as_deref() {
        Some("image") => vec!["image"],
        Some("video") => vec!["video"],
        Some("audio") => vec!["audio"],
        Some("media") | None => vec!["image", "video", "audio"],
        Some(other) => {
            return fs_error(FsError::BadRequest(format!("不支持的 kind：{other}")));
        }
    };
    // depth=0 合法：只扫起点目录第一层（相册详情用，卡片条数必须与看到的一致）
    let depth = query.depth.unwrap_or(DEFAULT_DEPTH).clamp(0, 4);
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let sort = match media_index::Sort::parse(query.sort.as_deref()) {
        Ok(sort) => sort,
        Err(err) => return fs_error(FsError::BadRequest(err)),
    };
    // 「条目数」是相册墙的概念，媒体列表里排它等于排时间，直接拒绝比默默改成时间好
    if matches!(sort.key, media_index::SortKey::Count) {
        return fs_error(FsError::BadRequest(
            "媒体列表不支持按条目数排序".to_string(),
        ));
    }
    let cursor = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(decode_cursor);

    let scan_root = root.clone();
    let auth_store = Arc::clone(&state.auth);
    let dir_cache = Arc::clone(&state.dir_cache);
    let index = Arc::clone(&state.media_index);
    let refresh = query.refresh.unwrap_or(false);
    let want_dims = query.dims.unwrap_or(false);
    // 媒体库的软链接口径：只跟随目标在本地文件系统上的链接（rclone / NFS /
    // SMB 跳过）。文件管理另有 `system.follow_symlinks`，两者互不影响。
    let links = state.config.read().await.system.media_symlink_scope;
    let outcome = tokio::task::spawn_blocking(move || -> Result<BrowsePage, String> {
        // 首选 SQLite 索引（v4.7.0）：一次扫描入库，之后分页 / 计数全走 SQL，
        // 窗口期内的请求连树都不用 stat
        if let Some(page) = browse_indexed(
            &index,
            &scan_root,
            depth,
            limit,
            sort,
            cursor.as_ref(),
            &wanted,
            want_dims,
            refresh,
            Some(dir_cache.as_ref()),
            links,
            &auth_store,
        ) {
            return Ok(page);
        }
        // 索引打不开（库坏了 / 被删了）才退回整树内存扫描：功能不降级，只是慢
        let (raw, scanned, counts) = scan_raw(
            &scan_root,
            &wanted,
            depth,
            Some(dir_cache.as_ref()),
            refresh,
            links,
        );
        // 稳定排序：主键 + 展示路径兜底，保证翻页不重不漏（方向由用户选的来）
        let mut raw = raw;
        sort_media(&mut raw, sort);

        let total = raw.len();
        let key = cursor_key(sort, cursor.as_ref());
        let start = page_start(&raw, sort, key.as_ref());
        let end = start.saturating_add(limit).min(total);
        let has_more = end < total;
        // 只对当前页做重活（ID3 解析、字幕探测、ThumbHash 查询、像素宽高）
        let slice = &raw[start.min(total)..end];
        let items = build_page_items(&index, slice, &auth_store, want_dims);
        let next_cursor = if has_more && end > start {
            let last = &raw[end - 1];
            Some(encode_cursor(
                &sort_cursor_key(last, sort.key),
                &last.display,
            ))
        } else {
            None
        };
        Ok((items, scanned, total, counts, has_more, next_cursor))
    })
    .await;

    match outcome {
        Ok(Ok((items, scanned, total, counts, has_more, next_cursor))) => Json(BrowseResult {
            root: fs::normalize_display(&root),
            items,
            scanned,
            total,
            counts,
            has_more,
            next_cursor,
        })
        .into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("扫描媒体目录失败：{err}"))),
        Err(err) => fs_error(FsError::Io(format!("扫描媒体目录失败：{err}"))),
    }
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

/// 索引版 browse：同步（窗口期内跳过）→ SQL 分页 + 计数 → 只对当前页做重活
#[allow(clippy::too_many_arguments)]
fn browse_indexed(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    limit: usize,
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
    wanted: &[&str],
    want_dims: bool,
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
    auth: &crate::core::auth::AuthStore,
) -> Option<BrowsePage> {
    let mode = if refresh {
        SyncMode::Force
    } else {
        SyncMode::Request
    };
    let scanned = sync_index(index, root, depth, mode, cache, links)?;
    let scope = Scope::new(&fs::normalize_display(root), depth);
    let key = cursor_key(sort, cursor);
    // 查询本身是毫秒级，先一次性取完（数据库锁只在这一小段里握着）
    let (assets, has_more, counts, total) = index.with_conn(|conn| {
        let (image, video, audio) = media_index::totals(conn, &scope)?;
        let counts = KindCounts {
            image,
            video,
            audio,
        };
        let total = wanted
            .iter()
            .map(|kind| match *kind {
                "image" => image,
                "video" => video,
                "audio" => audio,
                _ => 0,
            })
            .sum();
        let (assets, has_more) =
            media_index::page(conn, &scope, wanted, sort, key.as_ref(), limit)?;
        Ok((assets, has_more, counts, total))
    })?;

    let next_cursor = if has_more {
        assets.last().map(|asset| {
            let key = match sort.key {
                media_index::SortKey::Name => media_index::natural_key(&asset.name),
                media_index::SortKey::Size => asset.size.to_string(),
                _ => asset.mtime.to_string(),
            };
            encode_cursor(&key, &asset.path)
        })
    } else {
        None
    };
    let raw: Vec<RawMedia> = assets
        .into_iter()
        .map(|asset| RawMedia {
            name: asset.name,
            path: PathBuf::from(&asset.real),
            display: asset.path,
            folder: asset.dir,
            size: asset.size,
            mtime: asset.mtime,
            kind: match asset.kind.as_str() {
                "video" => "video",
                "audio" => "audio",
                _ => "image",
            },
            ext: asset.ext,
        })
        .collect();
    // 读图头 / 识字幕是慢 I/O：锁内只查缓存，几十秒的 IO 全部在锁外做，
    // 不能让一页把别的请求一起堵住（v4.9.22）
    let items = build_page_items(index, &raw, auth, want_dims);
    // 这一页花了几秒也没关系：窗口从「服务完一页」算，连续翻页就不会再走树
    index.with_conn(|conn| media_index::touch_synced(conn, &scope.root));
    Some((items, scanned, total, counts, has_more, next_cursor))
}

/// GET /api/media/albums?path=…&depth=3
///
/// 照片库「相册视图」：回「直接含有图片的目录」——**含挂载目录本身**（v2.8 口径），
/// 剔除一张图片都没有的目录；每条记录的数量只数该目录第一层，与点进去看到的条数一致。
/// 封面必须取相册里最新的一张图（设计文档 3.4.3），所以遍历时记下最大 mtime。
pub async fn albums(
    State(state): State<AppState>,
    _user: AuthUser,
    Query(query): Query<AlbumsQuery>,
) -> Response {
    let root = match resolve_default(&state, query.path.as_deref()).await {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    if !root.is_dir() {
        return fs_error(FsError::BadRequest("目标不是目录".to_string()));
    }

    let depth = query.depth.unwrap_or(3).clamp(1, 4);
    let wanted: Vec<&'static str> = match query.kind.as_deref() {
        Some("image") => vec!["image"],
        Some("video") => vec!["video"],
        Some("audio") => vec!["audio"],
        Some(other) => return fs_error(FsError::BadRequest(format!("不支持的 kind：{other}"))),
        None => vec!["image"],
    };
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let sort = match media_index::Sort::parse(query.sort.as_deref()) {
        Ok(sort) => sort,
        Err(err) => return fs_error(FsError::BadRequest(err)),
    };
    let cursor = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(decode_cursor);

    let scan_root = root.clone();
    let auth_store = Arc::clone(&state.auth);
    let dir_cache = Arc::clone(&state.dir_cache);
    let index = Arc::clone(&state.media_index);
    let refresh = query.refresh.unwrap_or(false);
    // 与 browse 同一口径：媒体库只跟本地软链接
    let links = state.config.read().await.system.media_symlink_scope;
    let outcome = tokio::task::spawn_blocking(move || {
        // 相册墙也吃索引（v4.7.0）：`GROUP BY dir` 出卡片，封面取册内最新一条。
        // 与浏览共用同一份 media_roots 窗口，所以「时间线 → 文件夹墙」不会各扫一遍
        if let Some(page) = albums_indexed(
            &index,
            &scan_root,
            depth,
            limit,
            sort,
            cursor.as_ref(),
            &wanted,
            refresh,
            Some(dir_cache.as_ref()),
            links,
            &auth_store,
        ) {
            return page;
        }
        let mut raw = scan_albums(
            &scan_root,
            depth,
            &wanted,
            Some(dir_cache.as_ref()),
            refresh,
            links,
        );
        let total = raw.len();
        sort_albums(&mut raw, sort);
        let key = album_cursor_key(sort, cursor.as_ref());
        let start = album_page_start(&raw, sort, key.as_ref());
        let end = start.saturating_add(limit).min(total);
        let has_more = end < total;
        let items = build_albums(&raw[start.min(total)..end], &auth_store);
        let next_cursor = if has_more && end > start {
            let last = &raw[end - 1];
            Some(encode_cursor(&album_sort_key(last, sort.key), &last.path))
        } else {
            None
        };
        (items, total, has_more, next_cursor)
    })
    .await;

    match outcome {
        Ok((items, total, has_more, next_cursor)) => Json(AlbumsResult {
            root: fs::normalize_display(&root),
            items,
            total,
            has_more,
            next_cursor,
        })
        .into_response(),
        Err(err) => fs_error(FsError::Io(format!("扫描相册失败：{err}"))),
    }
}

/// `albums` 的返回元组：`(items, total, has_more, next_cursor)`
type AlbumPage = (Vec<Album>, usize, bool, Option<String>);

/// 索引版相册墙：`GROUP BY dir` 出卡片行，本页再各取一张封面
#[allow(clippy::too_many_arguments)]
fn albums_indexed(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    limit: usize,
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
    wanted: &[&str],
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
    auth: &crate::core::auth::AuthStore,
) -> Option<AlbumPage> {
    let mode = if refresh {
        SyncMode::Force
    } else {
        SyncMode::Request
    };
    sync_index(index, root, depth, mode, cache, links)?;
    let scope = Scope::new(&fs::normalize_display(root), depth);
    let key = album_cursor_key(sort, cursor);
    // 聚合 + 本页封面一次性取完（都是小查询），后面拼卡片时不占着数据库锁
    let (rows, covers, has_more, total) = index.with_conn(|conn| {
        let (rows, has_more) =
            media_index::album_page(conn, &scope, wanted, sort, key.as_ref(), limit)?;
        let total = media_index::album_total(conn, &scope, wanted)?;
        let mut covers = Vec::with_capacity(rows.len());
        for row in &rows {
            covers.push(media_index::album_cover(conn, &row.dir, wanted)?);
        }
        Ok((rows, covers, has_more, total))
    })?;

    let raw: Vec<RawAlbum> = rows
        .iter()
        .zip(covers.iter())
        .map(|(row, cover)| RawAlbum {
            name: Path::new(&row.dir)
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| row.dir.clone()),
            path: row.dir.clone(),
            count: row.count,
            is_root: row.dir == scope.root,
            // 展示串与真实串在 UNC 上不是一个东西，缩略图键必须用真实串
            cover_path: cover.as_ref().map(|asset| PathBuf::from(&asset.real)),
            mtime: row.mtime,
            first_mtime: row.first_mtime,
            bytes: row.bytes,
        })
        .collect();
    let items = build_albums(&raw, auth);
    let next_cursor = if has_more {
        rows.last()
            .map(|row| encode_cursor(&album_sort_key_of_row(row, sort.key), &row.dir))
    } else {
        None
    };
    index.with_conn(|conn| media_index::touch_synced(conn, &scope.root));
    Some((items, total, has_more, next_cursor))
}

/// 相册游标主键（内存路径用）
fn album_sort_key(item: &RawAlbum, key: media_index::SortKey) -> String {
    match key {
        media_index::SortKey::Name => item.path.to_lowercase(),
        media_index::SortKey::Count => item.count.to_string(),
        media_index::SortKey::Size => item.bytes.to_string(),
        media_index::SortKey::Mtime => item.mtime.to_string(),
    }
}

/// 相册游标主键（索引路径用，与 `album_sort_key` 必须同源）
fn album_sort_key_of_row(row: &media_index::AlbumRow, key: media_index::SortKey) -> String {
    match key {
        media_index::SortKey::Name => row.dir.to_lowercase(),
        media_index::SortKey::Count => row.count.to_string(),
        media_index::SortKey::Size => row.bytes.to_string(),
        media_index::SortKey::Mtime => row.mtime.to_string(),
    }
}

/// 相册游标规整：形态不匹配就当没传
fn album_cursor_key(
    sort: media_index::Sort,
    cursor: Option<&MediaCursor>,
) -> Option<(String, String)> {
    let cur = cursor?;
    let key = cur.key()?;
    if matches!(sort.key, media_index::SortKey::Name) {
        return if key.is_empty() {
            None
        } else {
            Some((key, cur.p.clone()))
        };
    }
    key.parse::<i64>().ok()?;
    Some((key, cur.p.clone()))
}

/// 相册内存排序（索引不可用时的回退路径）
fn sort_albums(raw: &mut [RawAlbum], sort: media_index::Sort) {
    raw.sort_by(|a, b| {
        let by_key = match sort.key {
            media_index::SortKey::Name => a.path.to_lowercase().cmp(&b.path.to_lowercase()),
            media_index::SortKey::Count => a.count.cmp(&b.count),
            media_index::SortKey::Size => a.bytes.cmp(&b.bytes),
            media_index::SortKey::Mtime => a.mtime.cmp(&b.mtime),
        };
        let by_key = if sort.is_desc() {
            by_key.reverse()
        } else {
            by_key
        };
        by_key.then_with(|| a.path.cmp(&b.path))
    });
}

/// 相册游标之后的起始下标
fn album_page_start(
    raw: &[RawAlbum],
    sort: media_index::Sort,
    key: Option<&(String, String)>,
) -> usize {
    let Some((cursor_key, cursor_path)) = key else {
        return 0;
    };
    raw.partition_point(|item| {
        let order = match sort.key {
            media_index::SortKey::Name => item.path.to_lowercase().cmp(cursor_key),
            media_index::SortKey::Count => {
                item.count.cmp(&cursor_key.parse::<usize>().unwrap_or(0))
            }
            media_index::SortKey::Size => item.bytes.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
            media_index::SortKey::Mtime => item.mtime.cmp(&cursor_key.parse::<u64>().unwrap_or(0)),
        };
        match order {
            Ordering::Greater if sort.is_desc() => true,
            Ordering::Less if !sort.is_desc() => true,
            Ordering::Equal => item.path.as_str() <= cursor_path.as_str(),
            _ => false,
        }
    })
}
/// 扫描时要跳过的目录名：应用自身的数据/构建产物不算媒体库
const SKIP_DIRS: &[&str] = &[
    // 程序自身的工作目录：文件管理仍可浏览，但媒体库不能把项目截图、
    // 品牌素材、测试图片收进来并预生成缩略图。
    "asmoday",
    "node_modules",
    ".git",
    "data",
    "dist",
    "target",
    ".shots",
    "thumbnails",
];

/// 从**目录清单**里找同名字幕，不再逐条 `is_file`（v4.9.9）。
///
/// `listings` 是 `目录 -> (小写文件名 -> 磁盘上的真实文件名)`。优先级与旧实现一致：
/// `.vtt` 先于 `.srt`。
fn sibling_from_listing(
    listings: &HashMap<PathBuf, HashMap<String, String>>,
    file: &Path,
    extensions: &[&str],
) -> Option<String> {
    let dir = file.parent()?;
    let names = listings.get(dir)?;
    let stem = file.file_stem()?.to_string_lossy().to_lowercase();
    for ext in extensions {
        if let Some(actual) = names.get(&format!("{stem}.{ext}")) {
            return Some(fs::normalize_display(&dir.join(actual)));
        }
    }
    None
}

/// ThumbHash → 平均色（#rrggbb）。解码失败就当没有，前端回退纯色。
fn average_color(hash_b64: &str) -> Option<String> {
    let bytes = data_encoding::BASE64
        .decode(hash_b64.trim().as_bytes())
        .ok()?;
    let (r, g, b, _) = thumbhash::thumb_hash_to_average_rgba(&bytes).ok()?;
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        channel(r),
        channel(g),
        channel(b)
    ))
}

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

/// 读一个目录的条目（带 `size` / `mtime`）：命中快照就既不 `readdir` 也不逐条 `stat`。
///
/// 这是媒体库从「每次整树重扫」变成「一次读库」的唯一入口，也是**唯一**读目录的地方。
/// `refresh = true` 时穿透缓存（前端的「重新扫描」按钮），但照样把结果写回。
///
/// 目录自己还是要 `stat` 一次的 —— 快照的失效判定全靠它（`dir_cache::stamp_of`）。
///
/// 返回 `None` 表示**读不动**（挂载点掉线、权限不足）。这与「空目录」必须区分开：
/// 把读失败当成「文件都被删了」，会让索引行和缩略图缓存整片消失（v4.9.18）。
fn read_dir_entries(
    dir: &Path,
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    known_stamp: Option<i64>,
) -> Option<Vec<crate::core::dir_cache::MediaEntry>> {
    use crate::core::dir_cache::{self, KIND_DIR, KIND_FILE, KIND_LINK, MediaEntry};

    let display = fs::normalize_display(dir);
    // `known_stamp`：调用方（目录遍历）刚刚并发 stat 过一次，别再白跑一个往返。
    // 拿不到时（stat 失败）才自己再试一次 —— 那是错误路径，多点开销无所谓。
    let stamp = known_stamp.or_else(|| {
        std::fs::metadata(dir)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(dir_cache::stamp_of)
    });

    if !refresh
        && let (Some(cache), Some(stamp)) = (cache, stamp)
        && let Some(entries) = cache.load_media(&display, stamp)
    {
        return Some(entries);
    }

    let Ok(reader) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut entries: Vec<MediaEntry> = Vec::new();
    for entry in reader.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let (kind, size, mtime) = if file_type.is_dir() {
            (KIND_DIR, 0, 0)
        } else if file_type.is_file() {
            // 只有文件需要 size / mtime；目录与链接省掉这次 metadata
            match entry.metadata() {
                Ok(meta) => (
                    KIND_FILE,
                    meta.len(),
                    meta.modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|delta| delta.as_secs())
                        .unwrap_or(0),
                ),
                // stat 失败（权限 / 竞态删除）仍保留条目：下一层过滤会丢掉它，
                // 但如果这里直接跳过，快照就会「少一条」，比多一条更难查
                Err(_) => (KIND_FILE, 0, 0),
            }
        } else {
            (KIND_LINK, 0, 0)
        };
        entries.push(MediaEntry::new(name, kind, size, mtime));
    }
    // 顺序必须自己定死：`readdir` 的顺序不可依赖，快照命中时要复现同一顺序，
    // 相册封面这类「并列取第一个」的逻辑才不会因为缓存而换个结果
    entries.sort_by_cached_key(|entry| entry.name.to_lowercase());

    if let Some(cache) = cache
        && let Some(stamp) = stamp
    {
        cache.store_media(&display, stamp, &entries);
    }
    Some(entries)
}

/// 一条软链接最多跟几跳：软链接链极少超过两跳，8 足够，也挡得住人为构造的死循环。
const MAX_LINK_HOPS: usize = 8;

/// 媒体库侧的软链接解析：`Some(最终目标)` 表示可以按目标处理，`None` 表示丢掉。
///
/// 和文件管理不同，这里**只跟随目标在本机文件系统上的链接**。媒体库是主动遍历，
/// 跟着一条指向 rclone / NFS / SMB 的链接走，会把整棵远程树拖进索引：NAS 上单次
/// readdir 数百毫秒、对象存储按请求计费、目标离线还会把这一轮扫描卡在超时上。
/// 远程目录应当直接配成挂载点，而不是靠链接拖进来。
///
/// 逐跳解析：每一跳先 `read_link` 拿文本、词法绝对化，再交给
/// [`crate::core::fs_kind`] 判定落在哪种文件系统上，**判定为远程就直接放弃，
/// 不对目标发起 stat** —— 在离线的网络挂载上，那次 stat 会阻塞到超时。
fn resolve_media_link(scope: MediaSymlinkScope, link: &Path) -> Option<PathBuf> {
    if scope == MediaSymlinkScope::Off {
        return None;
    }
    let mut current = link.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        let text = std::fs::read_link(&current).ok()?;
        let raw = if text.is_absolute() {
            text
        } else {
            match current.parent() {
                Some(parent) => parent.join(&text),
                None => text,
            }
        };
        let target = crate::core::fs_kind::lexical_absolute(&raw)?;
        if crate::core::fs_kind::is_remote_path(&target) {
            return None;
        }
        // 到这里目标已经确认在本地文件系统上，lstat 不会触网
        let meta = std::fs::symlink_metadata(&target).ok()?;
        if meta.file_type().is_symlink() {
            current = target;
            continue;
        }
        return Some(target);
    }
    None
}

/// 软链接目标被判定可跟随之后，取它的 size / mtime。
///
/// 链接条目本身带着的是「链接文件」的大小（一个几十字节的 inode），直接塞进索引
/// 会让相册卡片显示错误的体积、排序也按链接文件的时间走，所以要用目标自己的元数据。
fn link_stat(target: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(target).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|delta| delta.as_secs())
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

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
    /// 媒体根的字面路径，拼「库内真实位置」做保留目录判定用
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
        // 祖先里只要有一层是隐藏目录 / SKIP_DIRS / 保留目录，真实位置就走不到
        let mut walked = self.root_display.clone();
        for part in parts.iter().take(ancestors) {
            let name = part.to_string_lossy();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.to_lowercase().as_str()) {
                return false;
            }
            walked.push(*part);
            if crate::core::reserved::is_reserved_lexical(&walked) {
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

/// 走一遍目录树，只做 readdir + 分类 + 一次 metadata。
///
/// **没有扫描上限**：媒体库和文件管理一样，必须能看到最后一条。`counts` 统计的是
/// 全部媒体文件（不受 `wanted` 限制），前端据此显示「库里到底有多少」。
fn scan_raw(
    root: &Path,
    wanted: &[&str],
    depth: usize,
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    links: MediaSymlinkScope,
) -> (Vec<RawMedia>, usize, KindCounts) {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};

    let mut out = Vec::new();
    let mut counts = KindCounts::default();
    let mut scanned = 0usize;
    // 第三项：这一支是不是经软链接进来的。链接子树的真实目录要单独去重，
    // 否则 a → b → a 这种环会让扫描转不完。
    let mut queue: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut policy = LinkPolicy::new(root, depth);

    while let Some((dir, level, via_link)) = queue.pop() {
        // 读不动就跳过这一支：不能把「离线/无权限」当「文件都被删了」
        let Some(entries) = read_dir_entries(&dir, cache, refresh, None) else {
            continue;
        };
        scanned += entries.len();
        // 一次 normalize 给这一层的所有条目复用（原来每条都算一次）
        let folder = fs::normalize_display(&dir);

        for entry in entries {
            let name = entry.name;
            // 系统垃圾（Thumbs.db / .DS_Store / ._* / ~$*）一律不进媒体库，
            // 否则相册里会混进一堆打不开的元数据文件（设计文档 3.3.7）
            if crate::core::junk::is_system_junk(&name) {
                continue;
            }
            let path = dir.join(&name);

            // 软链接先解析：判定为远程（rclone / NFS / SMB …）或断链的直接丢掉，
            // 本地的按目标类型继续走下面目录 / 文件两条分支。
            let mut as_dir = entry.kind == KIND_DIR;
            let mut as_file = entry.kind == KIND_FILE;
            let mut size = entry.size;
            let mut mtime = entry.mtime;
            // 解析出来的真实路径：目录分支的环检测直接复用，省一次 canonicalize
            let mut link_real: Option<PathBuf> = None;
            if entry.kind == KIND_LINK {
                let Some(target) = resolve_media_link(links, &path) else {
                    continue;
                };
                let Ok(real) = std::fs::canonicalize(&target) else {
                    continue;
                };
                let Ok(meta) = std::fs::metadata(&real) else {
                    continue;
                };
                // 目标本来就在这座库里：真实位置自己会被扫到，收进来就是重复
                if policy.already_inside(&real, meta.is_dir()) {
                    continue;
                }
                if meta.is_dir() {
                    as_dir = true;
                    link_real = Some(real);
                } else if meta.is_file() {
                    if !policy.claim_file(&real) {
                        continue;
                    }
                    as_file = true;
                    if let Some((len, at)) = link_stat(&target) {
                        size = len;
                        mtime = at;
                    }
                } else {
                    continue;
                }
            }

            if as_dir {
                // 应用数据目录（缩略图缓存就在里面）绝不进媒体库：
                // 缓存里的图会被再缩略图一遍，产物写回同一目录，越扫越多。
                if level < depth
                    && !name.starts_with('.')
                    && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                    && !crate::core::reserved::is_reserved_lexical(&path)
                {
                    let linked = via_link || entry.kind == KIND_LINK;
                    if linked {
                        // 只有链接可能成环：按真实目录去重，见过就整支跳过
                        let real = match link_real {
                            Some(real) => real,
                            None => match std::fs::canonicalize(&path) {
                                Ok(real) => real,
                                Err(_) => continue,
                            },
                        };
                        if !seen_real.insert(real) {
                            continue;
                        }
                    }
                    queue.push((path, level + 1, linked));
                }
                continue;
            }
            if !as_file {
                continue;
            }

            let ext = fs::extension_of_name(&name);
            // 图标类 SVG 不算「照片」
            if ext == "svg" {
                continue;
            }
            let (kind, _) = fs::classify_name(&name, &ext, false);
            match kind {
                "image" => counts.image += 1,
                "video" => counts.video += 1,
                "audio" => counts.audio += 1,
                _ => {}
            }
            if !wanted.contains(&kind) {
                continue;
            }

            out.push(RawMedia {
                name,
                display: fs::normalize_display(&path),
                folder: folder.clone(),
                path,
                size,
                mtime,
                kind,
                ext,
            });
        }
    }

    (out, scanned, counts)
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

pub(crate) fn sync_index(
    index: &MediaIndex,
    root: &Path,
    depth: usize,
    mode: SyncMode,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
) -> Option<usize> {
    let _serial = SYNC_SERIAL.lock().ok()?;
    let refresh = mode.refresh();
    let scope = Scope::new(&fs::normalize_display(root), depth);

    // 阶段 1（短锁，毫秒级）：窗口判定 + Force 时清字幕负缓存。
    // 命中窗口直接返回 —— 常规浏览路径一步 IO 都不做，这条必须先于走树。
    let window_hit = index.with_conn(|conn| {
        if mode.honors_window()
            && let Some((synced_depth, at)) = media_index::synced(conn, &scope.root)?
            && synced_depth >= depth as i64
            && (crate::core::auth::now_secs().max(0) as u64).saturating_sub(at)
                <= media_index::FRESH
        {
            return Ok(true);
        }
        // 用户点「重新扫描」（Force）：连带清掉字幕缓存。给视频补了 .srt 之后
        // 视频自身的 mtime 不变，不清负缓存就要等 7 天 TTL 才看得见。
        if refresh {
            media_index::subtitles_clear(conn);
            media_index::lyrics_clear(conn);
        }
        Ok(false)
    })?;
    if window_hit {
        crate::log_debug!("media index: scan window hit for {}", scope.root);
        return Some(0);
    }

    let started = std::time::Instant::now();
    // 阶段 2 + 3：走树（锁外纯 IO）+ 每批两次短锁（查戳 / 写行），
    // 末尾一个短事务收尾（尾批 flush + prune + mark_synced）。
    let outcome = walk_into_index(index, root, &scope, refresh, cache, links)?;
    crate::log_debug!(
        "media index synced: {} ({} entries, {}ms)",
        scope.root,
        outcome.0,
        started.elapsed().as_millis()
    );

    // 缓存回收放在数据库锁之外：删目录是纯文件操作，不该占着索引那条连接。
    // 只处理扫描**确认消失**的条目（外部删除 / 改名）；读不动的子树已在扫描里排除。
    if let Some(cache_dir) = index.thumb_cache() {
        let units = crate::core::thumbnail::purge_paths(cache_dir, &outcome.1);
        if units > 0 {
            crate::log_debug!("thumbnail cache: purged {units} units for externally deleted files");
        }
    }
    Some(outcome.0)
}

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

/// 一批目录一个事务。只做写，不夹任何文件系统调用 —— 事务时长直接等于写锁时长。
fn flush_dirs(
    conn: &rusqlite::Connection,
    batch: &mut Vec<PendingDir>,
) -> rusqlite::Result<Vec<String>> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }
    let mut removed: Vec<String> = Vec::new();
    let tx = conn.unchecked_transaction()?;
    for item in batch.iter() {
        removed.extend(media_index::replace_dir(
            &tx,
            &item.dir,
            item.depth,
            item.stamp,
            &item.assets,
        )?);
    }
    tx.commit()?;
    batch.clear();
    Ok(removed)
}

/// 走一遍树并把每个目录的结果写进索引（v4.9.20 起不再整树持锁）。
///
/// 与 `scan_raw` 的口径必须完全一致（junk / svg / SKIP_DIRS / 深度 / 分类），
/// 否则「索引版」和「回退版」会给出两套结果。
///
/// 锁的形态：走树与构建 `Asset` 全程不碰索引连接；每批 `WALK_IO` 个目录
/// 只拿两次短锁 —— 一次批量查目录戳（毫秒级 SELECT），一次写行
/// （`flush_dirs` 的事务时长 = 写锁时长）。整树扫描期间其他请求的阻塞
/// 从「秒到分钟」降到「单批几毫秒」。
fn walk_into_index(
    index: &MediaIndex,
    root: &Path,
    scope: &Scope,
    refresh: bool,
    cache: Option<&crate::core::dir_cache::DirCache>,
    links: MediaSymlinkScope,
) -> Option<(usize, Vec<String>)> {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};
    use std::collections::HashMap;

    let depth = (scope.max_depth - scope.min_depth).max(0) as usize;
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    // 这一轮读不动的目录：只保护、不删除（挂载点掉线 ≠ 用户删了文件）
    let mut unreadable: Vec<String> = Vec::new();
    // 确认消失的条目路径：扫描结束后统一回收缩略图缓存
    let mut removed: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut dirs = 0usize;
    let mut reused = 0usize;
    let mut io_time = std::time::Duration::ZERO;
    let mut stack: Vec<(PathBuf, usize, bool)> = vec![(root.to_path_buf(), 0, false)];
    // 经链接进入的子树按真实目录去重（环检测）：普通目录树本身无环，不必为此多付
    // 一次 canonicalize。
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    // 链接目标已在库内的不重复收（口径与 scan_raw 完全一致）
    let mut policy = LinkPolicy::new(root, depth);
    // 首次建库要写两万行。**读盘与写库必须分开**：NAS 上 readdir 一个目录 250ms，
    // 要是把 readdir 包在事务里，写锁会被持有几十秒，登录 / 上传 / 缩略图缓存
    // 全部撞 `database is locked`（v4.8.0 修的就是这个）。现在循环只做读，
    // 攒够一批才开一个几毫秒的写事务。
    let mut batch: Vec<PendingDir> = Vec::new();

    // 每批并发探测这么多目录。瓶颈是「每目录一次网络往返」而不是带宽，
    // 所以重叠延迟几乎线性收益；16 路是 SMB 会话能舒服消化的量级。
    const WALK_IO: usize = 16;

    while !stack.is_empty() {
        let take = stack.len().min(WALK_IO);
        let dir_batch: Vec<(PathBuf, usize, bool)> = stack.split_off(stack.len() - take);

        // 第一步：并发拿目录 mtime（这一层名字集合的版本号）。
        // 以前是「遍历一个、stat 一个、再 readdir」，三个网络往返串着走；
        // 现在 stat 这一层 16 路重叠，结果直接喂给 read_dir_entries 复用。
        // 并发做完「stat + readdir」两件事。同一批 16 路重叠，快照命中时只剩一次 stat。
        // `DirCache` 内部是 `Mutex<Connection>`，跨线程安全；索引连接留在调用方，
        // 因为 rusqlite 的 `Connection` 不是 `Sync`。
        let fetch_started = std::time::Instant::now();
        let mut listings: Vec<DirListing> =
            run_parallel_n(dir_batch, WALK_IO, |(dir, level, via_link)| {
                let stamp = std::fs::metadata(&dir)
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(crate::core::dir_cache::stamp_of);
                let entries = read_dir_entries(&dir, cache, refresh, stamp);
                (dir, level, via_link, stamp, entries)
            });
        io_time += fetch_started.elapsed();

        // 先算好展示串（短锁内外都要用），再拿一次短锁批量查这批目录的库里戳
        let displays: Vec<String> = listings
            .iter()
            .map(|(dir, level, _, _, _)| {
                if *level == 0 {
                    scope.root.clone()
                } else {
                    fs::normalize_display(dir)
                }
            })
            .collect();
        let stamps: HashMap<String, Option<i64>> = index.with_conn(|conn| {
            let mut map = HashMap::with_capacity(displays.len());
            for display in &displays {
                map.insert(display.clone(), media_index::dir_stamp(conn, display)?);
            }
            Ok(map)
        })?;

        for ((dir, level, via_link, stamp, entries), display) in listings.drain(..).zip(displays) {
            // 读不动（挂载点掉线 / 权限不足）：这一支保持原样，既不重写行、
            // 也不让 prune 把它和它的子孙当成「外部删除」（v4.9.18）
            let Some(entries) = entries else {
                unreadable.push(display);
                continue;
            };
            visited.insert(display.clone());
            dirs += 1;
            scanned += entries.len();
            // 快照命中（戳一致）就认为库里这一目录的行还是对的；`stamp` 取不到时一律重写
            let unchanged =
                !refresh && stamp.is_some() && stamps.get(&display).copied().flatten() == stamp;
            if unchanged {
                reused += 1;
            }

            let mut assets: Vec<media_index::Asset> = Vec::new();
            for entry in entries {
                let name = entry.name;
                if crate::core::junk::is_system_junk(&name) {
                    continue;
                }
                let path = dir.join(&name);

                // 软链接：本地目标才跟，远程（rclone / NFS / SMB …）与断链一律丢掉
                let mut as_dir = entry.kind == KIND_DIR;
                let mut as_file = entry.kind == KIND_FILE;
                let mut size = entry.size;
                let mut mtime = entry.mtime;
                // 缩略图键 / open 用真实文件；展示路径仍是链接路径
                let mut real_path = path.clone();
                // 解析出来的真实路径：目录分支的环检测直接复用
                let mut link_real: Option<PathBuf> = None;
                if entry.kind == KIND_LINK {
                    let Some(target) = resolve_media_link(links, &path) else {
                        continue;
                    };
                    let Ok(real) = std::fs::canonicalize(&target) else {
                        continue;
                    };
                    let Ok(meta) = std::fs::metadata(&real) else {
                        continue;
                    };
                    // 目标本来就在这座库里：真实位置自己会被扫到，收进来就是重复
                    if policy.already_inside(&real, meta.is_dir()) {
                        continue;
                    }
                    if meta.is_dir() {
                        as_dir = true;
                        link_real = Some(real);
                    } else if meta.is_file() {
                        if !policy.claim_file(&real) {
                            continue;
                        }
                        as_file = true;
                        if let Some((len, at)) = link_stat(&target) {
                            size = len;
                            mtime = at;
                        }
                        real_path = target;
                    } else {
                        continue;
                    }
                }

                if as_dir {
                    if level < depth
                        && !name.starts_with('.')
                        && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                        && !crate::core::reserved::is_reserved_lexical(&path)
                    {
                        let linked = via_link || entry.kind == KIND_LINK;
                        if linked {
                            // 环检测：链接子树按真实目录去重，见过就整支跳过
                            let real = match link_real {
                                Some(real) => real,
                                None => match std::fs::canonicalize(&path) {
                                    Ok(real) => real,
                                    Err(_) => continue,
                                },
                            };
                            if !seen_real.insert(real) {
                                continue;
                            }
                        }
                        stack.push((path, level + 1, linked));
                    }
                    continue;
                }
                if !as_file {
                    continue;
                }
                let ext = fs::extension_of_name(&name);
                if ext == "svg" {
                    continue;
                }
                let (kind, _) = fs::classify_name(&name, &ext, false);
                if !matches!(kind, "image" | "video" | "audio") || unchanged {
                    continue;
                }
                assets.push(media_index::Asset {
                    path: fs::normalize_display(&path),
                    // 展示串是给前端用的（`//server/share`），真实串是给缩略图键和 open 用的
                    real: real_path.to_string_lossy().to_string(),
                    name,
                    dir: display.clone(),
                    kind: kind.to_string(),
                    ext,
                    size,
                    mtime,
                });
            }

            if !unchanged {
                batch.push(PendingDir {
                    dir: display,
                    depth: scope.depth_of(level),
                    stamp: stamp.unwrap_or(0),
                    assets,
                });
            }
        }

        // 这一批的写行进短锁（事务时长 = 写锁时长，毫秒级）
        if batch.len() >= media_index::CHUNK {
            removed.extend(index.with_conn(|conn| flush_dirs(conn, &mut batch))?);
        }
    }
    // 收尾短事务：尾批 flush + prune + mark_synced。
    // 批与批之间目录可能被并发改动（上传失效 / 另一轮扫描），与旧版
    // 「整树持锁 = 快照」相比这是可接受的弱化：prune 已用 `unreadable`
    // 保护挂载点掉线，漏网的死行由下一轮自愈。
    // 这次没走到的目录（外面删掉了）连同条目一起清掉，索引不能留死行；
    // 读不动的子树原地保留 —— 否则网络抖一下整棵树就被当成删除。
    index.with_conn(|conn| {
        let tail = flush_dirs(conn, &mut batch)?;
        let tx = conn.unchecked_transaction()?;
        let pruned = media_index::prune(&tx, scope, &visited, &unreadable)?;
        tx.commit()?;
        media_index::mark_synced(conn, &scope.root, depth)?;
        removed.extend(tail);
        removed.extend(pruned);
        Ok(())
    })?;

    crate::log_debug!(
        "media index walk: {} dirs ({} reused from mtime, write skipped), read_dir {}ms",
        dirs,
        reused,
        io_time.as_millis()
    );
    Some((scanned, removed))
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

fn image_dims(path: &Path, mtime: u64, size: u64) -> Option<(u32, u32)> {
    if let Ok(cache) = IMAGE_DIMS.lock()
        && let Some(hit) = cache.get(path)
        && hit.mtime == mtime
        && hit.size == size
    {
        return hit.dims;
    }
    // 解不开的格式（HEIC/AVIF 等）返回 None，前端回落到默认比例，不影响列表
    let dims = image::image_dimensions(path).ok();
    if let Ok(mut cache) = IMAGE_DIMS.lock() {
        if cache.len() >= IMAGE_DIMS_CAP {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), DimEntry { mtime, size, dims });
    }
    dims
}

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

/// 把一批「每条都要碰一次文件」的活并行跑掉（v4.9.3）。
///
/// 顺序不保证 —— 每条任务的返回值里都带着自己的下标，调用方按它归位。
/// 只有一两条时不值得开线程，直接串行（省掉建线程的固定开销）。
fn run_parallel<T, R>(jobs: Vec<T>, worker: impl Fn(T) -> R + Sync) -> Vec<R>
where
    T: Send,
    R: Send,
{
    run_parallel_n(jobs, DIMS_THREADS, worker)
}

/// 指定并发度的版本。
///
/// 目录遍历用 16 路：那里的瓶颈是「每个目录一次网络往返」，重叠延迟几乎线性收益；
/// 而读文件头是 CPU + 磁盘混合，6 路更稳（并发太高反而把 SMB 会话挤爆）。
fn run_parallel_n<T, R>(jobs: Vec<T>, threads: usize, worker: impl Fn(T) -> R + Sync) -> Vec<R>
where
    T: Send,
    R: Send,
{
    let total = jobs.len();
    if total == 0 {
        return Vec::new();
    }
    if total == 1 {
        let job = jobs.into_iter().next().unwrap();
        return vec![worker(job)];
    }
    let queue = std::sync::Mutex::new(jobs.into_iter());
    let done = std::sync::Mutex::new(Vec::with_capacity(total));
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(total) {
            scope.spawn(|| {
                loop {
                    // 取任务只锁一瞬间，真正的读盘在锁外
                    let job = match queue.lock() {
                        Ok(mut guard) => guard.next(),
                        Err(_) => None,
                    };
                    let Some(job) = job else {
                        break;
                    };
                    let out = worker(job);
                    if let Ok(mut guard) = done.lock() {
                        guard.push(out);
                    }
                }
            });
        }
    });
    done.into_inner().unwrap_or_default()
}

/// 并发读一批图头，返回 `(位置, 缓存键, mtime, size, 宽高)`
fn read_dims_parallel(jobs: Vec<DimJob>) -> Vec<DimResult> {
    run_parallel(jobs, |(position, key, path, mtime, size)| {
        (position, key, mtime, size, image_dims(&path, mtime, size))
    })
}

/// 后台预热音频标签与时长（v4.9.8）。
///
/// 音乐库列表现在只查缓存，缓存冷的时候首开还是慢（每首要读一次 ID3 + 一遍音频流）。
/// 索引器每轮顺手补一批，用户重启几分钟后音乐库就是秒开。
/// 返回补了多少首。
pub fn warm_audio_meta(index: &MediaIndex) -> usize {
    const BATCH: usize = 40;
    let mut done = 0usize;
    while let Some(rows) = index.with_conn(|conn| Ok(media_index::audio_missing_meta(conn, BATCH)))
    {
        if rows.is_empty() {
            break;
        }
        let batch = rows.len();
        let probed = run_parallel(rows, |(path, mtime, size)| {
            let file = PathBuf::from(&path);
            let tags = crate::core::audio_tags::read_tags(&file);
            let ms = crate::core::audio_tags::read_duration_ms(&file);
            (path, mtime, size, tags, ms)
        });
        let _ = index.with_conn(|conn| {
            let tags_rows: Vec<(&str, u64, u64, &crate::core::audio_tags::TrackTags)> = probed
                .iter()
                .map(|(path, mtime, size, tags, _)| (path.as_str(), *mtime, *size, tags))
                .collect();
            media_index::tags_put_many(conn, &tags_rows);
            let ms_rows: Vec<(&str, u64, u64, u64)> = probed
                .iter()
                .map(|(path, mtime, size, _, ms)| (path.as_str(), *mtime, *size, ms.unwrap_or(0)))
                .collect();
            media_index::durations_put_many(conn, &ms_rows);
            Ok(())
        });
        done += batch;
        if batch < BATCH {
            break;
        }
    }
    done
}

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

/// 给当前页的条目补上「贵」的字段：音频 ID3、视频外挂字幕、图片 ThumbHash 与像素宽高。
///
/// 索引读写走 `PageMeta`（锁内毫秒级），中间整段网盘 IO 在锁外。**不要**在
/// 这里再锁 `MediaIndex` —— 调用方可能正握着那把锁，重入就是死锁。
fn build_items(
    raw: &[RawMedia],
    auth: &crate::core::auth::AuthStore,
    want_dims: bool,
    page: &mut PageMeta,
) -> Vec<MediaItem> {
    let mut items: Vec<MediaItem> = Vec::with_capacity(raw.len());
    let mut hash_slots: Vec<(usize, &Path)> = Vec::new();

    // 像素宽高先批量问索引（v4.7.0）：跨会话命中就不必再开图读文件头 ——
    // 网盘上每张一次 open 是几十毫秒，一页 120 张就是「打开图片库很慢」的大头
    let mut dim_candidates: Vec<usize> = Vec::new();
    if want_dims {
        for (position, entry) in raw.iter().enumerate() {
            if entry.kind == "image" {
                dim_candidates.push(position);
            }
        }
    }
    let mut dims: HashMap<usize, Option<(u32, u32)>> = HashMap::new();
    if !dim_candidates.is_empty() {
        let keys: Vec<(String, u64, u64)> = dim_candidates
            .iter()
            .map(|&position| {
                let entry = &raw[position];
                (entry.display.clone(), entry.mtime, entry.size)
            })
            .collect();
        let cached = &page.dims;
        let mut jobs: Vec<DimJob> = Vec::new();
        for (slot, &position) in dim_candidates.iter().enumerate() {
            let (key, mtime, size) = &keys[slot];
            if let Some((w, h)) = cached.get(key) {
                // (0,0) 是「读过、但解不出宽高」的负缓存，别再读一遍
                dims.insert(position, (*w > 0 && *h > 0).then_some((*w, *h)));
                continue;
            }
            jobs.push((
                position,
                key.clone(),
                raw[position].path.clone(),
                *mtime,
                *size,
            ));
        }
        if !jobs.is_empty() {
            let started = std::time::Instant::now();
            let cached_hits = dim_candidates.len() - jobs.len();
            let disk_reads = jobs.len();
            let mut fresh: Vec<(String, u64, u64, u32, u32)> = Vec::new();
            for (position, key, mtime, size, read) in read_dims_parallel(jobs) {
                // 读不出也写回 (0,0)：坏图 / HEIC 这类每开一次页面重读一次纯属浪费
                let (w, h) = read.unwrap_or((0, 0));
                fresh.push((key, mtime, size, w, h));
                dims.insert(position, read);
            }
            if page.enabled && !fresh.is_empty() {
                page.writes.dims.extend(fresh);
            }
            crate::log_debug!(
                "image dimensions: {} files (cache hits {}, disk reads {}) in {}ms",
                dim_candidates.len(),
                cached_hits,
                disk_reads,
                started.elapsed().as_millis()
            );
        }
    }

    // 音频 ID3 与视频外挂字幕同样是网盘 IO：一个读几十 KB 标签块，一个对每条
    // 视频做两次 `is_file`（.vtt / .srt）。串行时一页 120 条又是几十秒的量级。
    let probe_started = std::time::Instant::now();
    // 标签缓存（v4.9.8）：音乐库一页 120 首，每首读一次 ID3 在 UNC 上要 0.5~1 秒，
    // 6 路并发也要二三十秒。标签是纯元数据，缓存后第二次起一次文件都不用碰。
    // v4.9.22 起这两个查询在锁内一次取齐（`PageMeta::prefetch`），这里只做内存查找。
    let cached_tags = &page.tags;
    let cached_durations = &page.durations;

    // 命中缓存的部分先铺好，下面只补缺的
    let mut tags_by_pos: HashMap<usize, crate::core::audio_tags::TrackTags> = HashMap::new();
    let mut duration_by_pos: HashMap<usize, Option<u64>> = HashMap::new();
    for (position, entry) in raw.iter().enumerate() {
        if entry.kind != "audio" {
            continue;
        }
        let key = entry.display.clone();
        if let Some(tags) = cached_tags.get(&key) {
            tags_by_pos.insert(position, tags.clone());
        }
        if let Some(hit) = cached_durations.get(&key) {
            // 0 是「算过但算不出」的负缓存，别再读一遍
            duration_by_pos.insert(position, (*hit > 0).then_some(*hit));
        }
    }

    /// 一条待读盘的音频：`(位置, 缓存键, 路径, mtime, size, 要读标签, 要算时长)`
    type AudioJob = (usize, String, PathBuf, u64, u64, bool, bool);
    /// 读盘结果：`(位置, 缓存键, mtime, size, 标签, 时长)`
    type AudioProbe = (
        usize,
        String,
        u64,
        u64,
        Option<crate::core::audio_tags::TrackTags>,
        Option<u64>,
    );
    let audio_jobs: Vec<AudioJob> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "audio")
        .filter_map(|(position, entry)| {
            let key = entry.display.clone();
            let need_tags = !cached_tags.contains_key(&key);
            let need_duration = !cached_durations.contains_key(&key);
            // 两者都命中就完全不用碰这个文件
            (need_tags || need_duration).then(|| {
                (
                    position,
                    key,
                    entry.path.clone(),
                    entry.mtime,
                    entry.size,
                    need_tags,
                    need_duration,
                )
            })
        })
        .collect();

    let probed: Vec<AudioProbe> = run_parallel(
        audio_jobs,
        |(position, key, path, mtime, size, need_tags, need_duration)| {
            let tags = need_tags.then(|| crate::core::audio_tags::read_tags(&path));
            let ms = if need_duration {
                crate::core::audio_tags::read_duration_ms(&path)
            } else {
                None
            };
            (position, key, mtime, size, tags, ms)
        },
    );

    let mut fresh_tags: Vec<(String, u64, u64, crate::core::audio_tags::TrackTags)> = Vec::new();
    let mut fresh_durations: Vec<(String, u64, u64, u64)> = Vec::new();
    for (position, key, mtime, size, tags, ms) in probed {
        if let Some(tags) = tags {
            tags_by_pos.insert(position, tags.clone());
            fresh_tags.push((key.clone(), mtime, size, tags));
        }
        if !cached_durations.contains_key(&key) {
            fresh_durations.push((key, mtime, size, ms.unwrap_or(0)));
            duration_by_pos.insert(position, ms);
        }
    }
    if page.enabled && !fresh_tags.is_empty() {
        page.writes.tags.extend(fresh_tags);
    }
    if page.enabled && !fresh_durations.is_empty() {
        page.writes.durations.extend(fresh_durations);
    }

    // 外挂字幕（v4.9.9）：原先每条视频两次 `is_file`（.vtt / .srt）。4002 个视频
    // 翻起来就是上万次 UNC stat，单次 200ms+。现在两级省：
    //   1. 持久化缓存（`media_subtitles`，NULL = 确认没有字幕，负缓存也要存）；
    //   2. miss 的按**目录**批量 `readdir`，一次枚举换掉该目录下所有视频的 stat。
    let video_rows: Vec<(usize, String, PathBuf, u64)> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "video")
        .map(|(position, entry)| {
            (
                position,
                entry.display.clone(),
                entry.path.clone(),
                entry.mtime,
            )
        })
        .collect();
    let cached_subs = &page.subtitles;

    let mut subtitle_by_pos: HashMap<usize, Option<String>> = HashMap::new();
    let mut pending_subs: Vec<(usize, String, PathBuf, u64)> = Vec::new();
    // 歌词（v4.9.21）：和字幕同一套打法。音频每首按名字猜一个 `<文件名>.lrc`，
    // 猜错就是一次 SMB 404（实测 0.3~3.8 秒），而目录列表本来就在手上。
    let audio_rows: Vec<(usize, String, PathBuf, u64)> = raw
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "audio")
        .map(|(position, entry)| {
            (
                position,
                entry.display.clone(),
                entry.path.clone(),
                entry.mtime,
            )
        })
        .collect();
    let cached_lyrics = &page.lyrics;
    let mut lyrics_by_pos: HashMap<usize, bool> = HashMap::new();
    let mut pending_lyrics: Vec<(usize, String, PathBuf, u64)> = Vec::new();
    for (position, key, path, mtime) in audio_rows {
        if let Some(found) = cached_lyrics.get(&key) {
            lyrics_by_pos.insert(position, found.is_some());
        } else {
            pending_lyrics.push((position, key, path, mtime));
        }
    }
    for (position, key, path, mtime) in video_rows {
        // 注意用 contains_key：值是 None 也是「查过了，没有字幕」
        if cached_subs.contains_key(&key) {
            subtitle_by_pos.insert(position, cached_subs.get(&key).cloned().flatten());
        } else {
            pending_subs.push((position, key, path, mtime));
        }
    }

    if !pending_subs.is_empty() || !pending_lyrics.is_empty() {
        // 同一目录只枚举一次；一页 120 条通常散在几十个目录里
        let mut dirs: Vec<PathBuf> = pending_subs
            .iter()
            .chain(pending_lyrics.iter())
            .filter_map(|(_, _, path, _)| path.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        let listings: HashMap<PathBuf, HashMap<String, String>> = run_parallel(dirs, |dir| {
            let mut names: HashMap<String, String> = HashMap::new();
            if let Ok(iter) = std::fs::read_dir(&dir) {
                for entry in iter.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        // 小写做键、原名做值：Windows 大小写不敏感，但回给前端的
                        // 路径必须是磁盘上真实的那个，否则字幕请求会 404
                        names.insert(name.to_lowercase(), name.to_string());
                    }
                }
            }
            (dir, names)
        })
        .into_iter()
        .collect();

        let mut fresh_subs: Vec<(String, u64, Option<String>)> = Vec::new();
        for (position, key, path, mtime) in pending_subs {
            let found = sibling_from_listing(&listings, &path, &["vtt", "srt"]);
            subtitle_by_pos.insert(position, found.clone());
            fresh_subs.push((key, mtime, found));
        }
        let mut fresh_lyrics: Vec<(String, u64, Option<String>)> = Vec::new();
        for (position, key, path, mtime) in pending_lyrics {
            let found = sibling_from_listing(&listings, &path, &["lrc"]);
            lyrics_by_pos.insert(position, found.is_some());
            fresh_lyrics.push((key, mtime, found));
        }
        if page.enabled {
            page.writes.subtitles.extend(fresh_subs);
            page.writes.lyrics.extend(fresh_lyrics);
        }
    }

    if !tags_by_pos.is_empty() || !subtitle_by_pos.is_empty() {
        crate::log_debug!(
            "tags/lyrics probe: {} audio, {} video, {} lyrics in {}ms",
            tags_by_pos.len(),
            subtitle_by_pos.len(),
            lyrics_by_pos.values().filter(|found| **found).count(),
            probe_started.elapsed().as_millis()
        );
    }

    for (position, entry) in raw.iter().enumerate() {
        let tags = tags_by_pos.get(&position).cloned().unwrap_or_default();
        let subtitle = subtitle_by_pos.get(&position).cloned().flatten();
        let has_lyrics = lyrics_by_pos.get(&position).copied();
        if entry.kind == "image" {
            hash_slots.push((items.len(), entry.path.as_path()));
        }
        let dims_entry = dims.get(&position).copied().flatten();
        items.push(MediaItem {
            name: entry.name.clone(),
            path: entry.display.clone(),
            size: entry.size,
            modified: (entry.mtime > 0).then_some(entry.mtime),
            kind: entry.kind,
            ext: entry.ext.clone(),
            folder: entry.folder.clone(),
            title: tags.title,
            artist: tags.artist,
            album: tags.album,
            cover: tags.has_cover,
            hash: None,
            color: None,
            subtitle,
            has_lyrics,
            duration_ms: duration_by_pos.get(&position).copied().flatten(),
            width: dims_entry.map(|(w, _)| w),
            height: dims_entry.map(|(_, h)| h),
        });
    }

    // 批量取 ThumbHash：一次连接逐键查 SQLite（v2.8.2 起只存库，不落旁路文件）
    if !hash_slots.is_empty() {
        let keys: Vec<String> = hash_slots
            .iter()
            .map(|(_, path)| crate::core::thumbnail::Thumbnailer::hash_key(path))
            .collect();
        let hits = auth.thumb_hashes_get_many(&keys);
        for ((index, _), key) in hash_slots.iter().zip(keys.iter()) {
            if let Some(hash) = hits.get(key)
                && let Some(item) = items.get_mut(*index)
            {
                item.hash = Some(hash.clone());
                item.color = average_color(hash);
            }
        }
    }

    items
}

/// 一页条目的完整组装：**锁内取缓存 → 锁外做 IO → 锁内写回**（v4.9.22）。
///
/// 这是 `build_items` 的唯一入口。把「持锁」压缩成两次毫秒级查询，是为了让
/// 一页 120 条的网盘 IO（ID3、图头、readdir，SMB 上能到几十秒）不再把索引锁
/// 交给同一个进程里所有需要它的请求排队。
fn build_page_items(
    index: &crate::core::media_index::MediaIndex,
    raw: &[RawMedia],
    auth: &crate::core::auth::AuthStore,
    want_dims: bool,
) -> Vec<MediaItem> {
    let mut page = index
        .with_conn(|conn| Ok(PageMeta::prefetch(conn, raw)))
        .unwrap_or_default();
    let items = build_items(raw, auth, want_dims, &mut page);
    if page.enabled && !page.writes.is_empty() {
        let writes = std::mem::take(&mut page.writes);
        index.with_conn(|conn| {
            PageMeta::flush(conn, &writes);
            Ok(())
        });
    }
    items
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

fn scan_albums(
    root: &Path,
    depth: usize,
    wanted: &[&str],
    cache: Option<&crate::core::dir_cache::DirCache>,
    refresh: bool,
    links: MediaSymlinkScope,
) -> Vec<RawAlbum> {
    use crate::core::dir_cache::{KIND_DIR, KIND_FILE, KIND_LINK};

    let mut albums: Vec<RawAlbum> = Vec::new();

    // 与 v2.8 相册视图同一口径（设计文档 3.4.3）：遍历目录树，**每个直接含有
    // 图片的目录**都记一本相册——包括扫描起点（挂载目录）自己；计数只看该目录
    // 第一层，点进相册也只列第一层，卡片上的条数才和看到的一致。
    //
    // 没有扫描上限：相册多到几万本也必须能翻到最后一张卡片。
    // 第四项：这一支是不是经软链接进来的（环检测用）。
    let mut stack: Vec<(PathBuf, usize, bool, bool)> = vec![(root.to_path_buf(), 0, true, false)];
    let mut seen_real: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    // 链接目标已在库内的不重复收（口径与 scan_raw / walk_into_index 完全一致）
    let mut policy = LinkPolicy::new(root, depth);

    while let Some((dir, level, is_root, via_link)) = stack.pop() {
        // 读不动（挂载点离线 / 权限不足）就跳过这一支，别当成空相册
        let Some(entries) = read_dir_entries(&dir, cache, refresh, None) else {
            continue;
        };
        let mut count = 0usize;
        let mut bytes = 0u64;
        // (mtime, path)：相册封面取最新的一张图
        let mut newest: Option<(u64, PathBuf)> = None;
        // 最早一张图的 mtime：卡片副标题的时间范围（v4.6.23）
        let mut oldest: u64 = 0;

        for entry in entries {
            let name = entry.name;
            // 系统垃圾（Thumbs.db / .DS_Store / ._*）一律不进媒体库（设计文档 3.3.7）
            if crate::core::junk::is_system_junk(&name) {
                continue;
            }
            let path = dir.join(&name);

            // 软链接：只跟本地目标（口径与 scan_raw / walk_into_index 一致）
            let mut as_dir = entry.kind == KIND_DIR;
            let mut as_file = entry.kind == KIND_FILE;
            let mut size = entry.size;
            let mut mtime = entry.mtime;
            // 解析出来的真实路径：目录分支的环检测直接复用
            let mut link_real: Option<PathBuf> = None;
            if entry.kind == KIND_LINK {
                let Some(target) = resolve_media_link(links, &path) else {
                    continue;
                };
                let Ok(real) = std::fs::canonicalize(&target) else {
                    continue;
                };
                let Ok(meta) = std::fs::metadata(&real) else {
                    continue;
                };
                if policy.already_inside(&real, meta.is_dir()) {
                    continue;
                }
                if meta.is_dir() {
                    as_dir = true;
                    link_real = Some(real);
                } else if meta.is_file() {
                    if !policy.claim_file(&real) {
                        continue;
                    }
                    as_file = true;
                    if let Some((len, at)) = link_stat(&target) {
                        size = len;
                        mtime = at;
                    }
                } else {
                    continue;
                }
            }

            if as_dir {
                // 同上：数据目录不是相册
                if level < depth
                    && !name.starts_with('.')
                    && !SKIP_DIRS.contains(&name.to_lowercase().as_str())
                    && !crate::core::reserved::is_reserved_lexical(&path)
                {
                    let linked = via_link || entry.kind == KIND_LINK;
                    if linked {
                        // 环检测：链接子树按真实目录去重
                        let real = match link_real {
                            Some(real) => real,
                            None => match std::fs::canonicalize(&path) {
                                Ok(real) => real,
                                Err(_) => continue,
                            },
                        };
                        if !seen_real.insert(real) {
                            continue;
                        }
                    }
                    stack.push((path, level + 1, false, linked));
                }
                continue;
            }
            if !as_file {
                continue;
            }

            let ext = fs::extension_of_name(&name);
            // 图标类 SVG 不算照片
            if ext == "svg" {
                continue;
            }
            let (kind, _) = fs::classify_name(&name, &ext, false);
            if !wanted.contains(&kind) {
                continue;
            }
            count += 1;
            bytes += size;
            if mtime > 0 && (oldest == 0 || mtime < oldest) {
                oldest = mtime;
            }
            if newest
                .as_ref()
                .map(|(best, _)| mtime > *best)
                .unwrap_or(true)
            {
                newest = Some((mtime, path));
            }
        }

        // 一个媒体文件都没有的目录绝不上架（设计文档 3.4.3）
        if count == 0 {
            continue;
        }

        let name = dir
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| fs::normalize_display(&dir));
        let (mtime, cover_path) = match newest {
            Some((mtime, path)) => (Some(mtime), Some(path)),
            None => (None, None),
        };
        albums.push(RawAlbum {
            name,
            path: fs::normalize_display(&dir),
            count,
            is_root,
            cover_path,
            mtime: mtime.unwrap_or(0),
            first_mtime: oldest,
            bytes,
        });
    }

    albums
}

/// 给当前页的相册补封面 ThumbHash（一次批量查询，不逐本开连接）。
fn build_albums(raw: &[RawAlbum], auth: &crate::core::auth::AuthStore) -> Vec<Album> {
    let mut albums: Vec<Album> = raw
        .iter()
        .map(|entry| Album {
            name: entry.name.clone(),
            path: entry.path.clone(),
            count: entry.count,
            is_root: entry.is_root,
            cover: entry
                .cover_path
                .as_ref()
                .map(|path| fs::normalize_display(path)),
            cover_hash: None,
            cover_color: None,
            modified: (entry.mtime > 0).then_some(entry.mtime),
            first_modified: (entry.first_mtime > 0).then_some(entry.first_mtime),
        })
        .collect();

    let lookup: Vec<(usize, &PathBuf)> = raw
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.cover_path.as_ref().map(|path| (index, path)))
        .collect();
    if lookup.is_empty() {
        return albums;
    }

    let keys: Vec<String> = lookup
        .iter()
        .map(|(_, path)| crate::core::thumbnail::Thumbnailer::hash_key(path))
        .collect();
    let hits = auth.thumb_hashes_get_many(&keys);
    for ((index, _), key) in lookup.iter().zip(keys.iter()) {
        if let Some(hash) = hits.get(key)
            && let Some(album) = albums.get_mut(*index)
        {
            album.cover_hash = Some(hash.clone());
            album.cover_color = average_color(hash);
        }
    }
    albums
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

/// POST /api/media/progress：记录/刷新播放进度
pub async fn progress(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
    Json(body): Json<ProgressBody>,
) -> Response {
    let roots = roots_for(&state).await;
    let target = match fs::resolve_existing(&body.path, &roots.allowed, roots.follow_symlinks) {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let display = fs::normalize_display(&target);
    let mount_id = mount_of(&state, &display).await;

    // 写库放阻塞池（v4.9.22）：播放中每几秒一次，而 `auth_connection` 要新开
    // 连接，busy 时最长等 5 秒（busy_timeout）—— 占着 runtime worker 不划算。
    let progress = body.progress.max(0);
    let state_for_write = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = state_for_write.auth_connection()?;
        conn.execute(
            "INSERT INTO play_history (mount_id, file_path, last_played_at, progress)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(mount_id, file_path)
             DO UPDATE SET last_played_at = ?3, progress = ?4",
            rusqlite::params![mount_id, display, crate::core::auth::now_secs(), progress],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "status": "ok" })).into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("写入播放进度失败：{err}"))),
        Err(_) => fs_error(FsError::Io("写入播放进度失败：任务异常结束".to_string())),
    }
}

/// GET /api/media/history：播放历史（最近 200 条）
pub async fn history(State(state): State<AppState>, _user: crate::api::auth::AuthUser) -> Response {
    let conn = match state.auth_connection() {
        Ok(conn) => conn,
        Err(err) => return fs_error(FsError::Io(err)),
    };
    let mut statement = match conn.prepare(
        "SELECT mount_id, file_path, last_played_at, progress FROM play_history
         ORDER BY last_played_at DESC LIMIT 200",
    ) {
        Ok(statement) => statement,
        Err(err) => return fs_error(FsError::Io(format!("查询播放历史失败：{err}"))),
    };
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "mount_id": row.get::<_, String>(0)?,
            "path": row.get::<_, String>(1)?,
            "last_played_at": row.get::<_, Option<i64>>(2)?,
            "progress": row.get::<_, Option<i64>>(3)?,
        }))
    });
    match rows {
        Ok(iter) => Json(json!({ "items": iter.filter_map(Result::ok).collect::<Vec<_>>() }))
            .into_response(),
        Err(err) => fs_error(FsError::Io(format!("查询播放历史失败：{err}"))),
    }
}

/// POST /api/media/favorite：收藏 / 取消收藏
pub async fn favorite(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
    Json(body): Json<FavoriteBody>,
) -> Response {
    let roots = roots_for(&state).await;
    let target = match fs::resolve_existing(&body.path, &roots.allowed, roots.follow_symlinks) {
        Ok(path) => path,
        Err(err) => return fs_error(err),
    };
    let display = fs::normalize_display(&target);
    let mount_id = mount_of(&state, &display).await;

    // 与 progress 同理：写库新开连接，放阻塞池（v4.9.22）
    let favorite = body.favorite;
    let state_for_write = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let conn = state_for_write.auth_connection()?;
        if favorite {
            conn.execute(
                "INSERT OR IGNORE INTO favorites (mount_id, file_path, created_at)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![mount_id, display, crate::core::auth::now_secs()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        } else {
            conn.execute(
                "DELETE FROM favorites WHERE mount_id = ?1 AND file_path = ?2",
                rusqlite::params![mount_id, display],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({ "status": "ok", "favorite": favorite })).into_response(),
        Ok(Err(err)) => fs_error(FsError::Io(format!("更新收藏失败：{err}"))),
        Err(_) => fs_error(FsError::Io("更新收藏失败：任务异常结束".to_string())),
    }
}

/// GET /api/media/favorites：收藏清单
pub async fn favorites(
    State(state): State<AppState>,
    _user: crate::api::auth::AuthUser,
) -> Response {
    let conn = match state.auth_connection() {
        Ok(conn) => conn,
        Err(err) => return fs_error(FsError::Io(err)),
    };
    let mut statement = match conn
        .prepare("SELECT mount_id, file_path, created_at FROM favorites ORDER BY created_at DESC")
    {
        Ok(statement) => statement,
        Err(err) => return fs_error(FsError::Io(format!("查询收藏失败：{err}"))),
    };
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "mount_id": row.get::<_, String>(0)?,
            "path": row.get::<_, String>(1)?,
            "created_at": row.get::<_, Option<i64>>(2)?,
        }))
    });
    match rows {
        Ok(iter) => Json(json!({ "items": iter.filter_map(Result::ok).collect::<Vec<_>>() }))
            .into_response(),
        Err(err) => fs_error(FsError::Io(format!("查询收藏失败：{err}"))),
    }
}

// ---------------------------------------------------------------------------
// 缩略图缓存管理（设计文档 3.4：设置页「清理媒体缓存」+ 容量可视化）
// ---------------------------------------------------------------------------

/// GET /api/media/cache：缓存占用与当前策略
pub async fn cache_stats(State(state): State<AppState>) -> Response {
    let dir = state.thumbnails.cache_dir().to_path_buf();
    // 新版缓存是 `<sha1[..2]>/<sha1>/<width>-<codec>`，必须递归统计
    let (files, bytes) =
        tokio::task::spawn_blocking(move || crate::core::thumbnail::cache_usage(&dir))
            .await
            .unwrap_or((0, 0));

    let config = state.config.read().await;
    Json(json!({
        "files": files,
        "bytes": bytes,
        "limit_mb": config.media.thumb_cache_max_size_mb,
        "max_age_days": config.media.thumb_cache_max_age_days,
        // 不回显缓存目录的物理路径（安全审查 2026-11-02）：UI 用不到，
        // 泄露服务器目录结构没有收益
    }))
    .into_response()
}

/// POST /api/media/cache/clear：清空缩略图缓存（源文件不受影响）
pub async fn clear_cache(State(state): State<AppState>) -> Response {
    // 最具破坏性的清理入口（remove_dir_all 整个缓存树），同样要抢互斥位
    let Some(_job) = state.thumb_jobs.try_claim() else {
        return Json(json!({ "status": "already_running" })).into_response();
    };
    let thumbnails = Arc::clone(&state.thumbnails);
    let result = tokio::task::spawn_blocking(move || thumbnails.clear()).await;
    // 缓存图都删了，ThumbHash 色值也没意义了，一并清表（下次生成会重建）
    state.auth.thumb_hashes_clear();
    // 封面是「源文件还在就永远有效」的内存缓存，清理动作语义上就该一起清
    state.covers.clear();
    match result {
        Ok(Ok((files, bytes))) => {
            Json(json!({ "status": "ok", "files": files, "bytes": bytes })).into_response()
        }
        Ok(Err(err)) => fs_error(FsError::Io(format!("清理缓存失败：{err}"))),
        Err(err) => fs_error(FsError::Io(format!("清理任务失败：{err}"))),
    }
}

#[cfg(test)]
mod tests {
    /// 测试里的默认排序：新的在前
    const NEWEST: media_index::Sort =
        media_index::Sort::new(media_index::SortKey::Mtime, media_index::SortDir::Desc);

    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("asmoday-media-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造文件并给一个可预测的 mtime（秒），方便断言排序
    fn touch(dir: &Path, name: &str, mtime: u64) {
        let path = dir.join(name);
        std::fs::write(&path, b"x").unwrap();
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
    }

    /// 建目录软链接。Windows 没开开发者模式时会失败，调用方直接跳过这条用例。
    fn try_symlink_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        }
    }

    /// 建文件软链接（同上，失败即跳过）
    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
    }

    /// 展示路径统一按 `/` 比较：Linux 本来就是 `/`，Windows 上 normalize 也会转
    fn shown(path: &str) -> String {
        path.replace('\\', "/")
    }

    #[test]
    fn app_work_directory_is_not_media() {
        let root = scratch("skip-app");
        std::fs::create_dir_all(root.join("asmoday/web")).unwrap();
        touch(&root.join("asmoday/web"), "screenshot.png", 1_700_000_100);
        touch(&root, "photo.jpg", 1_700_000_200);

        let (raw, _, counts) = scan_raw(&root, &["image"], 3, None, true, MediaSymlinkScope::Local);
        assert_eq!(
            raw.len(),
            1,
            "{:?}",
            raw.iter().map(|item| &item.display).collect::<Vec<_>>()
        );
        assert!(raw[0].display.ends_with("photo.jpg"));
        assert_eq!(counts.image, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// 媒体库不重复收录：链接指向库内内容时只保留真实位置那一份
    #[test]
    fn symlink_into_library_is_not_duplicated() {
        let root = scratch("link-inside");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        touch(&real, "inside.jpg", 1_700_000_100);
        if !try_symlink_dir(&real, &root.join("album"))
            || !try_symlink_file(&real.join("inside.jpg"), &root.join("cover.jpg"))
        {
            eprintln!("跳过 symlink_into_library_is_not_duplicated：当前环境不允许创建软链接");
            return;
        }

        let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
        let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
        // 链接目录与链接文件都被丢掉，只剩真实路径那一张
        assert_eq!(displays.len(), 1, "{displays:?}");
        assert!(displays[0].ends_with("/real/inside.jpg"), "{displays:?}");
        assert_eq!(counts.image, 1);

        // off 口径结果一致
        let (raw, _, _) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Off);
        let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
        assert_eq!(displays.len(), 1, "{displays:?}");
        assert!(displays[0].ends_with("/real/inside.jpg"));
    }

    /// 链接指向库外的真实内容（外接盘 / 别的分区）时照常收录，且多条链接
    /// 指向同一份内容只收一条
    #[test]
    fn symlink_outside_library_is_followed_once() {
        let tag = "link-outside";
        let root = scratch(tag);
        // 库外目标：与媒体根平级的另一个目录
        let outside = std::env::temp_dir().join(format!(
            "asmoday-media-{tag}-external-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        touch(&outside, "disk2.jpg", 1_700_000_400);
        if !try_symlink_dir(&outside, &root.join("disk2"))
            || !try_symlink_file(&outside.join("disk2.jpg"), &root.join("alias.jpg"))
        {
            eprintln!("跳过 symlink_outside_library_is_followed_once：当前环境不允许创建软链接");
            return;
        }

        let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
        let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
        // 链接目录与链接文件都按链接位置收进来，且同一份 disk2.jpg 只出现一次
        assert!(
            displays
                .iter()
                .any(|item| item.ends_with("/disk2/disk2.jpg")),
            "{displays:?}"
        );
        assert!(
            displays.iter().any(|item| item.ends_with("/alias.jpg")),
            "{displays:?}"
        );
        assert_eq!(counts.image, 2, "{displays:?}");
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// 软链接成环时扫描必须停得下来（a/back → b → a）
    #[test]
    fn symlink_loop_terminates() {
        let root = scratch("link-loop");
        let a = root.join("a");
        std::fs::create_dir_all(&a).unwrap();
        touch(&a, "one.jpg", 1_700_000_200);
        let b = root.join("b");
        if !try_symlink_dir(&a, &b) || !try_symlink_dir(&b, &a.join("back")) {
            eprintln!("跳过 symlink_loop_terminates：当前环境不允许创建软链接");
            return;
        }

        let (raw, _, _) = scan_raw(&root, &["image"], 6, None, true, MediaSymlinkScope::Local);
        // 真实路径去重把环挡在 a/back 之前：只该剩下 a、b 两条路径各一张
        assert!(raw.len() <= 4, "环没被拦住：{} 条", raw.len());
        assert!(
            raw.iter()
                .any(|item| shown(&item.display).ends_with("/one.jpg"))
        );
    }

    /// 断链不 panic、也不进库
    #[test]
    fn broken_symlink_is_skipped() {
        let root = scratch("link-broken");
        if !try_symlink_file(&root.join("missing.jpg"), &root.join("dead.jpg")) {
            eprintln!("跳过 broken_symlink_is_skipped：当前环境不允许创建软链接");
            return;
        }
        let (raw, _, counts) = scan_raw(&root, &["image"], 2, None, true, MediaSymlinkScope::Local);
        let displays: Vec<String> = raw.iter().map(|item| shown(&item.display)).collect();
        assert!(displays.is_empty(), "{displays:?}");
        assert_eq!(counts.image, 0);
    }

    /// 索引路径（walk_into_index）与内存扫描同口径：库内链接去重、库外链接收录
    #[test]
    fn index_walk_symlink_scope_matches_memory_scan() {
        let root = scratch("link-index");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        touch(&real, "inside.jpg", 1_700_000_300);
        // 库外目标
        let outside = std::env::temp_dir().join(format!(
            "asmoday-media-link-index-external-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        touch(&outside, "disk2.jpg", 1_700_000_500);
        if !try_symlink_dir(&real, &root.join("album"))
            || !try_symlink_dir(&outside, &root.join("disk2"))
        {
            eprintln!(
                "跳过 index_walk_symlink_scope_matches_memory_scan：当前环境不允许创建软链接"
            );
            return;
        }

        let (dir, index) = index_db("link-index-db");
        let scanned = sync_index(
            &index,
            &root,
            2,
            SyncMode::Force,
            None,
            MediaSymlinkScope::Local,
        )
        .expect("索引不可用");
        assert!(scanned > 0);

        let rows = index
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT path, real FROM media_assets ORDER BY path")?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .unwrap();
        // 库内链接（album）不进索引：只有真实路径一条
        assert!(
            !rows
                .iter()
                .any(|(path, _)| shown(path).ends_with("/album/inside.jpg")),
            "库内链接不该重复进索引：{rows:?}"
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        // 库外链接（disk2）按链接位置收录，real 指向真实文件
        let linked = rows
            .iter()
            .find(|(path, _)| shown(path).ends_with("/disk2/disk2.jpg"))
            .unwrap_or_else(|| panic!("库外链接没进索引：{rows:?}"));
        assert!(shown(&linked.1).ends_with("disk2.jpg"), "{linked:?}");
        drop(dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn scan_has_no_upper_limit_and_counts_every_kind() {
        let root = scratch("count");
        // 5000 张图，远超旧实现的 4000 上限
        for index in 0..5000u64 {
            touch(&root, &format!("p{index:05}.jpg"), 1_700_000_000 + index);
        }
        touch(&root, "clip.mp4", 1_700_000_000);
        touch(&root, "song.mp3", 1_700_000_000);

        let (raw, _scanned, counts) =
            scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
        assert_eq!(raw.len(), 5000, "旧实现到 4000 就截断，现在必须全都在");
        // counts 统计全部媒体文件，与 wanted 无关
        assert_eq!(counts.image, 5000);
        assert_eq!(counts.video, 1);
        assert_eq!(counts.audio, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 图片像素宽高（v4.6.19）：时间线的等高行要真实宽高比，解不开的格式退回 None
    #[test]
    fn image_dims_reads_header_and_survives_broken_files() {
        let root = scratch("dims");
        let wide = root.join("wide.png");
        image::RgbImage::new(40, 20).save(&wide).unwrap();
        let tall = root.join("tall.png");
        image::RgbImage::new(20, 40).save(&tall).unwrap();

        assert_eq!(image_dims(&wide, 1, 1), Some((40, 20)));
        assert_eq!(image_dims(&tall, 1, 1), Some((20, 40)));
        // mtime/大小变了当成新文件重读（缓存不能把换过的图按旧尺寸铺）
        assert_eq!(image_dims(&wide, 2, 1), Some((40, 20)));

        // 坏文件（或 HEIC 这类没编解码器的格式）只返回 None，不 panic
        let broken = root.join("broken.jpg");
        std::fs::write(&broken, b"not an image").unwrap();
        assert_eq!(image_dims(&broken, 1, 11), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// v4.9.3：一页 120 张图头串行要几十秒，必须并行跑
    #[test]
    fn run_parallel_actually_overlaps_jobs() {
        // 30 个任务、每个 20ms：串行要 600ms，6 路并发应在 100~200ms 完成
        let jobs: Vec<usize> = (0..30).collect();
        let started = std::time::Instant::now();
        let mut out = run_parallel(jobs, |n| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            n * 2
        });
        out.sort_unstable();
        assert_eq!(
            out,
            (0..30).map(|n| n * 2).collect::<Vec<_>>(),
            "任务不能漏也不能重"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(450),
            "并发没生效，耗时 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cursor_paging_covers_every_item_exactly_once() {
        let root = scratch("paging");
        for index in 0..17u64 {
            touch(&root, &format!("p{index:02}.jpg"), 1_700_000_000 + index);
        }

        let (mut raw, _, _) = scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
        sort_media(&mut raw, NEWEST);
        let expected: Vec<String> = raw.iter().map(|item| item.display.clone()).collect();
        // 新的在前
        assert!(expected[0].ends_with("p16.jpg"));

        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<MediaCursor> = None;
        let mut rounds = 0;
        loop {
            rounds += 1;
            assert!(rounds < 20, "分页没有收敛");
            let key = cursor_key(NEWEST, cursor.as_ref());
            let start = page_start(&raw, NEWEST, key.as_ref());
            let end = (start + 5).min(raw.len());
            for item in &raw[start..end] {
                seen.push(item.display.clone());
            }
            if end >= raw.len() {
                break;
            }
            cursor = Some(MediaCursor {
                k: raw[end - 1].mtime.to_string(),
                m: None,
                p: raw[end - 1].display.clone(),
            });
        }

        assert_eq!(seen, expected);
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), seen.len(), "翻页出现重复条目");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_with_same_mtime_still_converges() {
        let root = scratch("same-mtime");
        // 同一秒内写入的一批文件（真实目录里非常常见），靠路径兜底也必须有确定顺序
        for index in 0..9u64 {
            touch(&root, &format!("same{index}.jpg"), 1_700_000_000);
        }
        let (mut raw, _, _) = scan_raw(&root, &["image"], 0, None, false, MediaSymlinkScope::Local);
        sort_media(&mut raw, NEWEST);

        let mut seen = Vec::new();
        let mut cursor: Option<MediaCursor> = None;
        loop {
            let key = cursor_key(NEWEST, cursor.as_ref());
            let start = page_start(&raw, NEWEST, key.as_ref());
            let end = (start + 4).min(raw.len());
            seen.extend(raw[start..end].iter().map(|item| item.display.clone()));
            if end >= raw.len() {
                break;
            }
            cursor = Some(MediaCursor {
                k: raw[end - 1].mtime.to_string(),
                m: None,
                p: raw[end - 1].display.clone(),
            });
        }
        assert_eq!(seen.len(), 9, "mtime 相同也不能漏项或死循环");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_decodes_what_encode_produced() {
        let raw = encode_cursor("1700000123", "D:/media/a.jpg");
        let cursor = decode_cursor(&raw).expect("游标必须能解回来");
        assert_eq!(cursor.key().as_deref(), Some("1700000123"));
        assert_eq!(cursor.p, "D:/media/a.jpg");
        // 手工改坏的游标当第一页处理，不报错
        assert!(decode_cursor("not-a-cursor").is_none());
    }

    #[test]
    fn legacy_cursor_without_key_still_decodes() {
        // v4.8.x 的游标只有数字 m：升级后翻页途中刷新不能回到第一页
        let legacy = serde_json::json!({ "m": 1_700_000_123u64, "p": "D:/media/a.jpg" });
        let encoded = data_encoding::BASE64URL_NOPAD.encode(&serde_json::to_vec(&legacy).unwrap());
        let cursor = decode_cursor(&encoded).expect("老游标必须还能解");
        assert_eq!(cursor.key().as_deref(), Some("1700000123"));
        assert_eq!(cursor.p, "D:/media/a.jpg");
    }

    #[test]
    fn albums_are_paged_and_skip_empty_dirs() {
        let root = scratch("albums");
        for (index, name) in ["a", "b", "c"].iter().enumerate() {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            touch(&dir, "1.jpg", 1_700_000_000 + index as u64);
        }
        // 空目录不是相册
        std::fs::create_dir_all(root.join("empty")).unwrap();
        // 数据目录（SKIP_DIRS）里的图不算
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        touch(&data, "cache.jpg", 1_700_000_009);

        let mut raw = scan_albums(&root, 3, &["image"], None, false, MediaSymlinkScope::Local);
        sort_albums(&mut raw, NEWEST);
        assert_eq!(raw.len(), 3, "只该有 a/b/c 三本，空目录与数据目录都不算");

        let mut seen = Vec::new();
        let mut cursor: Option<MediaCursor> = None;
        loop {
            let key = album_cursor_key(NEWEST, cursor.as_ref());
            let start = album_page_start(&raw, NEWEST, key.as_ref());
            let end = (start + 2).min(raw.len());
            seen.extend(raw[start..end].iter().map(|item| item.path.clone()));
            if end >= raw.len() {
                break;
            }
            cursor = Some(MediaCursor {
                k: album_sort_key(&raw[end - 1], NEWEST.key),
                m: None,
                p: raw[end - 1].path.clone(),
            });
        }
        assert_eq!(seen.len(), 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 文件夹墙排序（v4.6.18）：路径升序让同父目录的册子相邻，翻页不重不漏。
    #[test]
    fn albums_by_path_keep_siblings_together() {
        let root = scratch("albums-path");
        for rel in ["zeta/a", "alpha/b", "alpha/c", "beta"] {
            let dir = root.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            touch(&dir, "1.jpg", 1_700_000_000);
        }

        let mut raw = scan_albums(&root, 3, &["image"], None, false, MediaSymlinkScope::Local);
        let by_name = media_index::Sort::new(media_index::SortKey::Name, media_index::SortDir::Asc);
        sort_albums(&mut raw, by_name);
        let names: Vec<&str> = raw.iter().map(|item| item.name.as_str()).collect();
        // alpha 自己不放图，不算一本册；alpha/b、alpha/c 必须相邻
        assert_eq!(
            names,
            vec!["b", "c", "beta", "a"],
            "alpha 下的 b/c 必须紧挨着，跨父目录不会被按时间打散"
        );

        // 分页键与排序键同源：每页 2 本走到底，结果与一次排好的完全一致
        let expected: Vec<String> = raw.iter().map(|item| item.path.clone()).collect();
        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<MediaCursor> = None;
        loop {
            let key = album_cursor_key(by_name, cursor.as_ref());
            let start = album_page_start(&raw, by_name, key.as_ref());
            let end = (start + 2).min(raw.len());
            seen.extend(raw[start..end].iter().map(|item| item.path.clone()));
            if end >= raw.len() {
                break;
            }
            cursor = Some(MediaCursor {
                k: album_sort_key(&raw[end - 1], by_name.key),
                m: None,
                p: raw[end - 1].path.clone(),
            });
        }
        assert_eq!(seen, expected);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 快照缓存：落定的目录第二次只读库；目录变了自动重扫；`refresh` 强制穿透。
    #[test]
    fn scan_reuses_snapshot_and_refresh_bypasses_it() {
        use crate::core::dir_cache;

        let root = scratch("snapshot");
        touch(&root, "a.jpg", 1_700_000_001);
        touch(&root, "b.jpg", 1_700_000_002);
        let db_dir =
            std::env::temp_dir().join(format!("asmoday-media-cache-{}", std::process::id()));
        let cache = dir_cache::test_cache(&db_dir);

        let snapshot = |refresh: bool| {
            let (mut raw, _, _) = scan_raw(
                &root,
                &["image"],
                0,
                Some(&cache),
                refresh,
                MediaSymlinkScope::Local,
            );
            raw.sort_by(|a, b| a.name.cmp(&b.name));
            raw.iter()
                .map(|item| (item.name.clone(), item.size, item.mtime))
                .collect::<Vec<_>>()
        };

        let first = snapshot(false);
        assert_eq!(first.len(), 2);
        assert_eq!(cache.count_media(), 0, "刚写过的目录不该进缓存");

        // 目录 mtime 要「落定」2 秒才可信，等过去再读一次，这时才会写库
        std::thread::sleep(std::time::Duration::from_millis(2100));
        assert_eq!(snapshot(false), first, "缓存命中的结果必须与现扫一致");
        assert_eq!(cache.count_media(), 1, "落定后应当写入媒体快照");

        // 结构变化（新增文件）会推进目录 mtime —— 不 refresh 也能看到
        touch(&root, "c.jpg", 1_700_000_003);
        let after_add = snapshot(false);
        assert_eq!(after_add.len(), 3, "目录变了却只吃了缓存：{after_add:?}");

        // 刚动过的目录又回到「不可缓存」状态，等落定后重扫一次把新快照写进去，
        // 下面才谈得上「读到旧值」
        std::thread::sleep(std::time::Duration::from_millis(2100));
        assert_eq!(snapshot(false).len(), 3);

        // 原地覆盖：文件内容与大小变了，但目录 mtime 不动。
        // 不 refresh 会读到缓存里的旧 size —— 这正是「重新扫描」按钮存在的理由。
        std::fs::write(root.join("a.jpg"), vec![b'x'; 4096]).unwrap();
        let cached_size = snapshot(false)
            .into_iter()
            .find(|(name, _, _)| name == "a.jpg")
            .map(|(_, size, _)| size)
            .unwrap_or(0);
        assert_eq!(
            cached_size, 1,
            "缓存本就应该给出旧的大小（否则这个测试没有意义）"
        );

        let refreshed = snapshot(true)
            .into_iter()
            .find(|(name, _, _)| name == "a.jpg")
            .map(|(_, size, _)| size)
            .unwrap_or(0);
        assert_eq!(refreshed, 4096, "refresh 必须真的穿透缓存重扫");
        // 穿透之后顺手把新结果写回，下次不 refresh 也是新的
        assert_eq!(
            snapshot(false)
                .into_iter()
                .find(|(name, _, _)| name == "a.jpg")
                .map(|(_, size, _)| size)
                .unwrap_or(0),
            4096
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// 外部删除（不经应用）→ 下一轮扫描把缩略图缓存一起收掉（v4.9.18）。
    ///
    /// 这是「尽快回收」的实现路径：索引扫描本来就发现「这个文件没了」，
    /// 顺手把它的缓存单元删掉，不必等 90 天闲置或容量淘汰，也不用全盘 stat。
    #[test]
    fn sync_purges_cache_of_externally_deleted_files() {
        let root = scratch("thumb-purge-sync");
        touch(&root, "gone.jpg", 1_700_000_000);
        touch(&root, "keep.jpg", 1_700_000_001);

        let cache = scratch("thumb-purge-sync-cache");
        let (db_dir, index) = index_db("thumb-purge-sync");
        let index = index.with_thumb_cache(cache.clone());

        sync_index(
            &index,
            &root,
            1,
            SyncMode::Force,
            None,
            MediaSymlinkScope::Local,
        )
        .expect("索引不可用");

        // 手工造两个缓存单元：路径口径必须与扫描写进索引的展示串一致
        let gone_unit = crate::core::thumbnail::unit_dir(&cache, &root.join("gone.jpg"));
        let keep_unit = crate::core::thumbnail::unit_dir(&cache, &root.join("keep.jpg"));
        std::fs::create_dir_all(&gone_unit).unwrap();
        std::fs::create_dir_all(&keep_unit).unwrap();
        std::fs::write(gone_unit.join("v5-1-1-400-jpg"), b"x").unwrap();

        // 外部删掉一个文件，再强制重扫（Force 不受目录快照窗口影响）
        std::fs::remove_file(root.join("gone.jpg")).unwrap();
        sync_index(
            &index,
            &root,
            1,
            SyncMode::Force,
            None,
            MediaSymlinkScope::Local,
        )
        .expect("索引不可用");

        assert!(!gone_unit.exists(), "外部删除的条目必须回收缓存单元");
        assert!(keep_unit.exists(), "还在的条目不能误删");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&cache);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// 建一个走正式迁移的临时库（媒体索引要用真表）
    fn index_db(tag: &str) -> (std::path::PathBuf, crate::core::media_index::MediaIndex) {
        // 名字前缀必须与 `scratch(tag)` 错开，否则会把待扫的目录一起删掉
        let dir = scratch(&format!("db-{tag}"));
        let db = dir.join("asmoday.db");
        let store = crate::core::auth::AuthStore::new(db.clone());
        store.init().unwrap();
        let index = crate::core::media_index::MediaIndex::new(db);
        (dir, index)
    }

    /// 索引版与内存扫描版必须是同一套口径、同一个顺序（v4.7.0）
    #[test]
    fn index_pages_the_same_tree_as_memory_scan() {
        let root = scratch("index-parity");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for index in 0..5u64 {
            touch(&root, &format!("a{index}.jpg"), 1_700_000_000 + index);
        }
        touch(&root, "clip.mp4", 1_700_000_100);
        touch(&root, "Thumbs.db", 1_700_000_000);
        touch(&root, "icon.svg", 1_700_000_000);
        for index in 0..3u64 {
            touch(&sub, &format!("s{index}.jpg"), 1_700_000_500 + index);
        }

        let (db_dir, index) = index_db("parity");
        // 深度 1：根 + sub，两层的媒体都进索引；系统垃圾与 svg 不进
        let scanned = sync_index(
            &index,
            &root,
            1,
            SyncMode::Request,
            None,
            MediaSymlinkScope::Local,
        )
        .expect("索引不可用");
        assert!(scanned >= 11, "至少要读到根与 sub 两层的条目");

        let scope = Scope::new(&fs::normalize_display(&root), 1);
        let (assets, more) = index
            .with_conn(|conn| {
                media_index::page(conn, &scope, &["image", "video"], NEWEST, None, 100)
            })
            .expect("查询失败");
        assert!(!more);

        let indexed: Vec<String> = assets.iter().map(|asset| asset.path.clone()).collect();
        let (mut raw, _, _) = scan_raw(
            &root,
            &["image", "video"],
            1,
            None,
            true,
            MediaSymlinkScope::Local,
        );
        sort_media(&mut raw, NEWEST);
        let expected: Vec<String> = raw.iter().map(|item| item.display.clone()).collect();
        assert_eq!(indexed, expected, "顺序与内存扫描必须完全一致");

        let counts = index
            .with_conn(|conn| media_index::totals(conn, &scope))
            .expect("计数失败");
        assert_eq!(counts, (8, 1, 0), "五张根图 + 三张 sub 图 + 一个视频");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// 窗口期内不再碰树；refresh 必须穿透（「重新扫描」按钮）
    #[test]
    fn index_window_skips_the_walk_until_refreshed() {
        let root = scratch("index-window");
        touch(&root, "a.jpg", 1_700_000_000);
        let (db_dir, index) = index_db("window");

        assert!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Request,
                None,
                MediaSymlinkScope::Local
            )
            .unwrap()
                > 0,
            "第一次要真扫"
        );
        assert_eq!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Request,
                None,
                MediaSymlinkScope::Local
            ),
            Some(0),
            "窗口期内必须一个目录都不碰"
        );
        assert!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Force,
                None,
                MediaSymlinkScope::Local
            )
            .unwrap()
                > 0,
            "refresh 必须穿透窗口"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    /// 后台轮询（v4.8.0）：不服从新鲜窗口，但目录戳一致时不重写行
    ///
    /// 两件事都要成立 —— 只绕过窗口不跳过写库，等于每 5 分钟把整库重写一遍；
    /// 只跳过写库不绕过窗口，后台任务第一行就返回，永远不干活。
    #[test]
    fn background_sync_ignores_window_but_reuses_rows() {
        let root = scratch("bg-sync");
        touch(&root, "a.jpg", 1_700_000_000);
        touch(&root, "b.mp4", 1_700_000_100);
        let (db_dir, index) = index_db("bg-sync");

        assert!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Request,
                None,
                MediaSymlinkScope::Local
            )
            .unwrap()
                > 0
        );
        // 记下隐式 rowid：replace_dir 是「先删后插」，重写就会换一批新 rowid
        let ids_before: Vec<i64> = index
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT rowid FROM media_assets ORDER BY path")?;
                let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
                Ok(rows.filter_map(Result::ok).collect::<Vec<i64>>())
            })
            .expect("查询失败");

        // 请求模式：窗口内一步不动
        assert_eq!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Request,
                None,
                MediaSymlinkScope::Local
            ),
            Some(0)
        );
        // 后台模式：照样走树（返回条目数 > 0），但戳没变 → 一行都不重写
        assert!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Background,
                None,
                MediaSymlinkScope::Local
            )
            .unwrap()
                > 0,
            "后台轮询必须绕过窗口"
        );
        let ids_after: Vec<i64> = index
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT rowid FROM media_assets ORDER BY path")?;
                let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
                Ok(rows.filter_map(Result::ok).collect::<Vec<i64>>())
            })
            .expect("查询失败");
        assert_eq!(ids_before, ids_after, "目录戳没变就不该重写行");

        // 目录里多一个文件 → 下一轮后台必须把它收进来
        touch(&root, "c.jpg", 1_700_000_200);
        assert!(
            sync_index(
                &index,
                &root,
                1,
                SyncMode::Background,
                None,
                MediaSymlinkScope::Local
            )
            .unwrap()
                > 0
        );
        let total = index
            .with_conn(|conn| {
                media_index::totals(conn, &Scope::new(&fs::normalize_display(&root), 1))
            })
            .expect("计数失败");
        assert_eq!(total.0, 2, "新增的那张图要被后台轮询发现");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&db_dir);
    }
}
