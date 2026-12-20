<script setup lang="ts">
/**
 * 媒体画廊：照片（文件夹 / 时间线）+ 影视库 + 音乐库。
 *
 * v4.9.67：照片 / 影视 / 文件管理统一走全局 MediaLightbox——一套翻页、一套关闭、
 * 一套工具栏。影视库不再自建 `playing` 全屏遮罩（那正是「两个库交互不一致」的根因）。
 * 照片网格用虚拟列表渲染；音乐走全局悬浮播放条（跨页面不中断）。
 */
import { useEventListener } from '@vueuse/core'
import {
  computed,
  nextTick,
  onBeforeUnmount,
  onMounted,
  ref,
  watch,
} from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute } from 'vue-router'
import AppIcon from '../components/AppIcon.vue'
import ContextMenu, { type ContextMenuItem } from '../components/ContextMenu.vue'
import FileOpsDialogs, { type FileOpDone } from '../components/FileOpsDialogs.vue'
import PhotoTile from '../components/PhotoTile.vue'
import MusicTrackRow from '../components/MusicTrackRow.vue'
import VideoCard from '../components/VideoCard.vue'
import SortMenu, { type SortKey } from '../components/SortMenu.vue'
import {
  browseAlbums,
  browseMedia,
  coverUrl,
  libraryApi,
  placeholderColor,
  rawUrl,
  THUMB_WIDTH,
  thumbUrl,
  type Album,
  type KindCounts,
  type MediaItem,
  type SortValue,
} from '../api/media'
import { filesApi, type MountPoint } from '../api/files'
import { sharesApi } from '../api/shares'
import { formatDurationLong } from '../lib/format'
import { triggerDownload } from '../lib/download'
import { useBackClose } from '../composables/useBackClose'
import { useLongPress } from '../composables/useLongPress'
import { useDeferredLoading } from '../composables/useDeferredLoading'
import { useYearRail } from '../composables/useYearRail'
import { player } from '../stores/player'
import { openLightbox, lightboxState } from '../stores/lightbox'
import { openShare } from '../stores/share'
import { thumbHashToDataUrl } from '../lib/thumbhash'
import { justifiedRows } from '../lib/justified'
import { useFlip } from '../lib/flip'
import { readCache, writeCache } from '../lib/view-cache'

const { t, locale } = useI18n()

type MediaTab = 'photos' | 'cinema' | 'music'

// 媒体分区由路由驱动（/photos /cinema /music 共用本组件，见 router 的 meta.mediaTab）
const route = useRoute()
const tab = ref<MediaTab>(route.meta.mediaTab ?? 'photos')
watch(
  () => route.meta.mediaTab,
  (value) => {
    if (value === 'photos' || value === 'cinema' || value === 'music') {
      tab.value = value
      // 组件在三个路由间复用，onMounted 只跑一次：**每个分区的副列表都要按需补拉**。
      // 只补影视库曾导致「深链进 /cinema 再切到图片库，相册永远是空的」——这就是
      // 「相册偶尔不出现」的真因（能否复现只取决于用户先进哪个分区）。
      //
      // v4.6.8：从「空才拉」改成「切过来就拉」。会话缓存会把上一次的相册卡片先贴出来，
      // 若仍按「空才拉」判断，缓存一贴就再也不会刷新了（后端读快照，代价是毫秒级）。
      if (value === 'photos' && !albumsLoading.value) void loadAlbums()
      if (value === 'cinema' && !cinemaAlbumsLoading.value) void loadCinemaAlbums()
      // 三个分区各是一条独立的流（image+video / video / audio，v4.9.1）：
      // 切过去发现 items 还是上一区的，就得换过来，否则音乐库会拿全库混排的
      // 前 120 条去过滤音频，看起来就是「96 首只显示 1 首」
      if (streamKind.value !== loadedKind.value) void load()
    }
  },
)

const items = ref<MediaItem[]>([])
const root = ref('')
const loading = ref(true)
const error = ref('')
/** 骨架延后 180ms 才出现：快接口直接出内容，不闪一下白块 */
const loadingSkeleton = useDeferredLoading(loading)
/**
 * 后台静默刷新中（v4.6.8）：屏幕上已经有上一帧的列表，这次请求只用来覆盖它，
 * 不能再把整页切回骨架态 —— 那正是「每次进页面都先闪一下骨架图」的来源。
 */
const refreshing = ref(false)
/**
 * 屏幕上是否已经有一份可用列表（会话缓存贴出来的，或上一次真拉到的）。
 * 空库也算「已知结果」—— 空态页不该先闪一次骨架再变成空态。
 */
const hasContent = ref(false)

// ---------------- 游标分页（设计文档 3.4） ----------------
//
// 媒体库和文件管理同一口径：**没有扫描上限**，翻到最后一页为止。一页 120 条
// （v4.6.23 从 300 降下来：NAS 上 300 条的 scan + 宽高解析 + 300 个格子的首屏
// 渲染会明显发木；120 条够铺满一屏，其余触底续接）。游标记的是「上一页最后一条的
// (mtime, 路径)」，扫描期间新增/删除文件也不会重复或漏项。
const PAGE_SIZE = 120
const nextCursor = ref<string | null>(null)
const hasMore = ref(false)
const loadingMore = ref(false)
const total = ref(0)
/** 各类型总数：不受「已经翻了几页」影响，切分区时数字必须是对的 */
const counts = ref<KindCounts>({ image: 0, video: 0, audio: 0 })
/** 已进列表的路径：续接时去重，防止边界上（同一 mtime）出现重复卡片 */
const loadedPaths = new Set<string>()

/** 追加一页，按路径去重并保持后端给的新→旧顺序 */
function appendItems(list: MediaItem[]) {
  const fresh = list.filter((item) => {
    if (loadedPaths.has(item.path)) return false
    loadedPaths.add(item.path)
    return true
  })
  if (fresh.length) items.value = [...items.value, ...fresh]
}

/** 轻提示：坏文件只提示一次，不弹阻断性弹窗（设计文档 3.4.7 第 1 条） */
const toast = ref('')
let toastTimer: number | null = null
function showToast(message: string) {
  toast.value = message
  if (toastTimer !== null) clearTimeout(toastTimer)
  toastTimer = window.setTimeout(() => {
    toast.value = ''
    toastTimer = null
  }, 2600)
}
onBeforeUnmount(() => {
  if (toastTimer !== null) clearTimeout(toastTimer)
  observer?.disconnect()
  observer = null
})

// ---------------- 收藏 / 播放历史 ----------------
const favorites = ref(new Set<string>())
const progressMap = ref(new Map<string, number>())
/** 顶栏常驻筛选 chip：不再塞进「更多」下拉（v4.9.68） */
const onlyFavorites = ref(false)

function isFavorite(path: string) {
  return favorites.value.has(path)
}

async function toggleFavorite(item: MediaItem) {
  const next = !isFavorite(item.path)
  if (next) favorites.value.add(item.path)
  else favorites.value.delete(item.path)
  favorites.value = new Set(favorites.value)
  try {
    await libraryApi.setFavorite(item.path, next)
  } catch {
    // 失败回滚
    if (next) favorites.value.delete(item.path)
    else favorites.value.add(item.path)
    favorites.value = new Set(favorites.value)
  }
}

/** 灯箱 store 的 progress 回调：续播位置写库 + 更新本地角标 */
function savePosition(path: string, seconds: number) {
  void libraryApi.saveProgress(path, seconds).catch(() => {})
  progressMap.value.set(path, seconds)
}

function resumeAt(path: string): number {
  return progressMap.value.get(path) ?? 0
}

/**
 * 当前分区该拉哪一类（v4.9.1）。
 *
 * 以前三个分区共用一条 `kind=media` 的流、在前端按 kind 过滤。全库 21898 条里只有
 * 96 首音频（0.44%），每页 120 条平均命中半首歌 —— 音乐库标着「96 首曲目」，
 * 列表只出 1 首，剩下的要翻近 200 页才凑得齐，实际表现就是「一直正在加载更多」。
 * 索引本来就能按 kind 过滤，直接每类各拉一条才是对的。
 */
const streamKind = computed<'media' | 'video' | 'audio'>(() =>
  tab.value === 'cinema' ? 'video' : tab.value === 'music' ? 'audio' : 'media',
)
/** `items` 目前装的是哪条流；与 `streamKind` 不一致说明还没换过来 */
const loadedKind = ref<'media' | 'video' | 'audio' | null>(null)

/**
 * 收藏筛选统一落点（v4.9.68）：所有「条目列表」视图都走这里。
 * 以前只有影视/音乐流会筛，相册详情、影视文件夹详情和时间线勾了筛选却没反应。
 * 目录墙（相册卡片 / 影视文件夹卡片）是目录维度，不参与文件级筛选，顶栏 chip 会禁用。
 */
function favoriteVisible(item: MediaItem) {
  return !onlyFavorites.value || isFavorite(item.path)
}

/** 照片分区只含图片与视频（音频归音乐库，否则时间线里会出现点不开的黑块） */
const photoItems = computed(() =>
  items.value.filter(
    (item) => (item.kind === 'image' || item.kind === 'video') && favoriteVisible(item),
  ),
)
const videos = computed(() =>
  items.value.filter((item) => item.kind === 'video' && favoriteVisible(item)),
)
const audios = computed(() =>
  items.value.filter((item) => item.kind === 'audio' && favoriteVisible(item)),
)

/**
 * 分页进度（头部那枚小标签）：按**当前分区**取分子分母。
 *
 * 媒体流是按 mtime 混排的一条，所以影视库的「已加载」必须只数视频——
 * 否则会出现「影视库显示已加载 300 / 共 1040」这种把图片算进来的怪数字。
 */
const progress = computed(() => {
  if (tab.value === 'cinema') return { loaded: videos.value.length, total: counts.value.video }
  if (tab.value === 'music') return { loaded: audios.value.length, total: counts.value.audio }
  return { loaded: photoItems.value.length, total: counts.value.image + counts.value.video }
})

/** 文件夹墙看的是卡片，不是媒体流，这枚进度标签没有意义 */
const showProgress = computed(() => {
  // 筛选态下分子是「已加载里的收藏数」、分母仍是全库总数，摆出来只会误导
  if (onlyFavorites.value) return false
  if (tab.value === 'photos' && photoView.value === 'albums') return false
  // 影视库：文件夹卡片与分子分母对不上；「全部影片」媒体流才显示
  if (tab.value === 'cinema') return cinemaView.value === 'videos'
  return progress.value.loaded < progress.value.total
})

/** 筛选后列表为空不能再说「媒体库是空的」，否则用户会以为文件丢了 */
const emptyLabel = computed(() => {
  if (onlyFavorites.value) return t('gallery.toolbar.noFavorites')
  if (tab.value === 'photos') return t('gallery.photos.empty')
  if (tab.value === 'cinema') return t('gallery.cinema.empty')
  return t('gallery.music.empty')
})

/** 内嵌封面加载失败的曲目（坏标签很常见），记住后不再重复请求 */
const failedCovers = ref(new Set<string>())

function markCoverFailed(path: string) {
  failedCovers.value.add(path)
}

/** 把绝对路径裁成「相对挂载根」的展示名，避免界面泄漏服务器真实路径 */
function relativeFolder(folder: string): string {
  const base = root.value.replace(/\\/g, '/').replace(/\/+$/, '')
  const current = folder.replace(/\\/g, '/')
  if (base && current.toLowerCase().startsWith(base.toLowerCase())) {
    const rest = current.slice(base.length).replace(/^\/+/, '')
    return rest || t('gallery.photos.rootFolder')
  }
  return current.split('/').filter(Boolean).pop() ?? folder
}

// ---------------- 音乐库三视图（v4.9.5） ----------------
//
// 以前这里只有一个按文件夹分组的平表，连「有哪些专辑 / 哪位艺术家」都看不出来。
// 现在拆成 歌曲 / 专辑 / 艺术家 三个平级视图（Navidrome 的主干结构）：
// 专辑与艺术家都由前端聚合 —— 音乐库一次就把全部曲目拉回来了，不必再要接口。
type MusicView = 'songs' | 'albums' | 'artists'
const MUSIC_VIEW_KEY = 'asmoday.music.view.v1'
const musicView = persisted<MusicView>(MUSIC_VIEW_KEY, ['songs', 'albums', 'artists'], 'songs')

/** 从哪张专辑 / 哪位艺术家点进来的（只在歌曲视图里收窄列表） */
const musicFilter = ref<{ kind: 'album' | 'artist'; value: string } | null>(null)

function albumNameOf(item: MediaItem): string {
  return item.album?.trim() || t('gallery.music.unknownAlbum')
}
function artistNameOf(item: MediaItem): string {
  return item.artist?.trim() || t('gallery.music.unknownArtist')
}

interface MusicCollection {
  key: string
  name: string
  sub: string
  cover: MediaItem | null
  tracks: MediaItem[]
}

/** 按某个字段把曲目聚成「一张卡」（专辑 / 艺术家共用） */
function collectBy(
  field: (item: MediaItem) => string,
  sub: (tracks: MediaItem[]) => string,
): MusicCollection[] {
  const map = new Map<string, MediaItem[]>()
  for (const track of audios.value) {
    const key = field(track)
    const list = map.get(key)
    if (list) list.push(track)
    else map.set(key, [track])
  }
  return [...map.entries()]
    .map(([name, tracks]) => ({
      key: name,
      name,
      sub: sub(tracks),
      cover: tracks.find((track) => track.cover) ?? null,
      tracks,
    }))
    .sort((a, b) => a.name.localeCompare(b.name, locale.value))
}

const musicAlbums = computed<MusicCollection[]>(() =>
  collectBy(albumNameOf, (tracks) =>
    `${artistNameOf(tracks[0])} · ${t('gallery.music.trackCount', { count: tracks.length })}`,
  ),
)

const musicArtists = computed<MusicCollection[]>(() =>
  collectBy(artistNameOf, (tracks) => {
    const albums = new Set(tracks.map((track) => albumNameOf(track)))
    return `${t('gallery.music.trackCount', { count: tracks.length })} · ${t('gallery.music.albumCount', { count: albums.size })}`
  }),
)

/** 歌曲视图实际列出的曲目：从专辑/艺术家点进来时只显示那一组 */
const visibleTracks = computed(() => {
  const filter = musicFilter.value
  if (!filter) return audios.value
  return audios.value.filter((track) =>
    filter.kind === 'album'
      ? albumNameOf(track) === filter.value
      : artistNameOf(track) === filter.value,
  )
})

const musicTotalMs = computed(() =>
  audios.value.reduce((sum, track) => sum + (track.duration_ms ?? 0), 0),
)

/** Hero 的封面拼贴：最多四张真封面，凑不满就用渐变兜底 */
const heroCovers = computed(() =>
  musicAlbums.value
    .map((album) => album.cover)
    .filter((cover): cover is MediaItem => Boolean(cover))
    .slice(0, 4),
)

const musicStats = computed(() => {
  const parts = [
    t('gallery.music.artistCount', { count: musicArtists.value.length }),
    t('gallery.music.albumCount', { count: musicAlbums.value.length }),
  ]
  const span = formatDurationLong(musicTotalMs.value)
  if (span) parts.push(span)
  return parts.join(' · ')
})

function setMusicView(view: MusicView) {
  if (musicView.value === view) return
  musicView.value = view
  localStorage.setItem(MUSIC_VIEW_KEY, view)
  if (view !== 'songs') musicFilter.value = null
}

function openMusicCollection(kind: 'album' | 'artist', value: string) {
  musicFilter.value = { kind, value }
  setMusicView('songs')
}

function clearMusicFilter() {
  musicFilter.value = null
}

/** 随机播放当前可见的曲目（Hero 第二个按钮） */
function playShuffled() {
  const queue = [...visibleTracks.value]
  if (!queue.length) return
  for (let i = queue.length - 1; i > 0; i -= 1) {
    const j = Math.floor(Math.random() * (i + 1))
    const swap = queue[i]!
    queue[i] = queue[j]!
    queue[j] = swap
  }
  player.play(queue, 0)
}

/** 时间线的一组（v4.6.19：按天；也用于「按文件夹」分组，此时 year 为 null） */
interface MediaGroup {
  key: string
  label: string
  /** 分组所属年份（按时间分组才有），右侧年份刻度尺用 */
  year: number | null
  items: MediaItem[]
}

/** 元信息不可用时的宽高比占位：图片按 4:3、视频按 16:9，排出来不会太离谱 */
function tileRatio(item: MediaItem): number {
  if (item.width && item.height && item.height > 0) return item.width / item.height
  return item.kind === 'video' ? 16 / 9 : 4 / 3
}

/**
 * 按「天」分组（v4.6.19，Immich 时间线口径）：标题形如 `2025年4月30日 周三`。
 *
 * 之前是按年月分组，一个月的几百张会连成一大片，看不出「哪天拍的」；
 * 按天后每一天都是一小段，配合下面的等高行就是 Immich 那一屏的样子。
 * 星期几走 `Intl.DateTimeFormat`，中英文都跟着语言包走，不硬编码「周一」。
 */
function groupByDay(list: MediaItem[]): MediaGroup[] {
  const groups = new Map<string, MediaGroup>()
  const weekday = new Intl.DateTimeFormat(locale.value, { weekday: 'short' })
  for (const item of list) {
    const date = item.modified ? new Date(item.modified * 1000) : null
    const key = date
      ? `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`
      : 'unknown'
    let group = groups.get(key)
    if (!group) {
      group = {
        key,
        label: date
          ? t('common.time.dayLabel', {
              year: date.getFullYear(),
              month: date.getMonth() + 1,
              day: date.getDate(),
              weekday: weekday.format(date),
            })
          : t('common.time.unknown'),
        year: date ? date.getFullYear() : null,
        items: [],
      }
      groups.set(key, group)
    }
    group.items.push(item)
  }
  return [...groups.values()]
}

/**
 * 时间线分组：始终按天，按文件夹浏览交给平级的「文件夹」视图。
 * 时间线不提供排序切换，所以不会再退化成按名称/体积的扁平网格。
 */
const timelineGroups = computed<MediaGroup[]>(() => groupByDay(photoItems.value))

/**
 * 影视「全部影片」始终是按天分组的时间线；按目录浏览交给平级的「文件夹」视图。
 * 不再提供流内分组切换，否则与顶层视图语义重复（同照片时间线的收敛口径）。
 */
const cinemaVideoGroups = computed<MediaGroup[]>(() => groupByDay(videos.value))

// ---------------- 照片库双视图（设计文档 3.4.3） ----------------
//
// 时间线 = 主视图（v4.6.19 起默认，Immich 那种「按天 + 等高行」的媒体流）；
// 文件夹 = 全库文件夹墙（按目录路径升序，同父目录相邻）。两个视图平级、用户显式切换，
// 绝不允许以「优化」为由只留一种（设计文档 1.4 第 9 条）。
type PhotoView = 'albums' | 'timeline'
/** v4.6.19 换过默认值：键名带 v2，老用户存量偏好不会再把人按回文件夹墙 */
const PHOTO_VIEW_KEY = 'asmoday.photos.view.v2'
/**
 * 文件夹墙排序（v4.6.23，对齐 Immich 顶部的排序下拉）。
 * path = 相近目录相邻（默认，翻找有方位感）；mtime = 最近有图的在前。
 */
const FOLDER_SORT_KEY = 'asmoday.gallery.folderSort.v2'
const GRID_SORT_KEY = 'asmoday.gallery.gridSort.v1'

/** 文件夹墙支持哪些维度：名称（同父相邻）、时间、体积、条目数 */
const FOLDER_SORT_KEYS: SortKey[] = ['name', 'mtime', 'size', 'count']
/** 网格 / 时间线支持哪些维度：时间、名称、体积 */
const GRID_SORT_KEYS: SortKey[] = ['mtime', 'name', 'size']

const ALL_SORTS = new Set<string>([
  'mtime_desc',
  'mtime_asc',
  'name_asc',
  'name_desc',
  'size_desc',
  'size_asc',
  'count_desc',
  'count_asc',
])

/**
 * 读本地偏好，顺手折算 v4.6.23 的老值（`path` / `mtime`）。
 * 老值语义没变，但新的存储键带了 v2 —— 旧键继续读一次，读完就让新键接管。
 */
function readSort(storageKey: string, legacyKey: string, fallback: SortValue): SortValue {
  const raw = localStorage.getItem(storageKey) ?? (legacyKey ? localStorage.getItem(legacyKey) : null)
  if (raw === 'path') return 'name_asc'
  if (raw === 'mtime') return 'mtime_desc'
  return raw && ALL_SORTS.has(raw) ? (raw as SortValue) : fallback
}

/** 文件夹墙排序（默认名称升序：同父目录相邻，v4.6.18 的口径） */
const folderSort = ref<SortValue>(
  readSort(FOLDER_SORT_KEY, 'asmoday.gallery.folderSort.v1', 'name_asc'),
)
/** 时间线 / 册内网格排序（默认最近在前） */
const gridSort = ref<SortValue>(readSort(GRID_SORT_KEY, '', 'mtime_desc'))

/** 当前看到的是「文件夹墙」吗（墙用文件夹维度，网格用媒体维度） */
const folderSortVisible = computed(
  () =>
    (tab.value === 'photos' && photoView.value === 'albums' && !activeAlbum.value) ||
    (tab.value === 'cinema' && cinemaView.value === 'folders' && !activeCinemaAlbum.value),
)

function setFolderSort(next: SortValue) {
  if (folderSort.value === next) return
  folderSort.value = next
  localStorage.setItem(FOLDER_SORT_KEY, next)
  // 排序键变了，旧游标就作废：必须从第一页重来
  albumsCursor.value = null
  cinemaAlbumsCursor.value = null
  const flip = tab.value === 'cinema' ? cinemaFolderFlip : photoFolderFlip
  const scroller = tab.value === 'cinema' ? cinemaAlbumsEl.value : photoAlbumsEl.value
  flip.capture()
  void Promise.all([loadAlbums(), loadCinemaAlbums()]).then(() => {
    scroller?.scrollTo({ top: 0 })
    void flip.play()
  })
}

const photoView = ref<PhotoView>(
  localStorage.getItem(PHOTO_VIEW_KEY) === 'albums' ? 'albums' : 'timeline',
)

const albums = ref<Album[]>([])
const albumsLoading = ref(false)
const albumsError = ref('')
const albumsSkeleton = useDeferredLoading(albumsLoading)
/** 相册卡片同样分页（一个媒体根下几千本相册是常态） */
const albumsCursor = ref<string | null>(null)
const albumsHasMore = ref(false)
const albumsTotal = ref(0)
/** 已经点进去的那本相册；非空时相册视图展示册内图片 */
const activeAlbum = ref<Album | null>(null)
const albumItems = ref<MediaItem[]>([])
/** 相册详情里真正渲染的那批：收藏筛选只作用于展示，不影响分页游标与去重 */
const visibleAlbumItems = computed(() => albumItems.value.filter(favoriteVisible))
const albumLoading = ref(false)
const albumError = ref('')
const albumSkeleton = useDeferredLoading(albumLoading)
const albumCursor = ref<string | null>(null)
const albumHasMore = ref(false)
/** 相册封面加载失败（坏图）时回退纯色，不再重复请求 */
const albumCoverFailed = ref(new Set<string>())

/**
 * 主媒体流的排序：照片时间线与影视「全部影片」都是按天时间线，恒为最近在前
 * （都不给排序按钮）；册内网格 / 文件夹视图仍沿用各自的 gridSort / folderSort 偏好。
 */
function streamSort(): SortValue {
  const timeline =
    (tab.value === 'photos' && photoView.value === 'timeline' && !activeAlbum.value) ||
    (tab.value === 'cinema' && cinemaView.value === 'videos')
  return timeline ? 'mtime_desc' : gridSort.value
}

/**
 * 正在加载时又来的请求：记下它带没带 refresh，等这一轮结束按原样重跑。
 * 以前直接丢弃，工具栏「重新扫描」会白点一次（而重扫恰恰是最需要它生效的那次）。
 */
let albumsQueued: boolean | null = null

async function loadAlbums(refresh = false) {
  if (albumsLoading.value) {
    albumsQueued = refresh
    return
  }
  albumsLoading.value = true
  albumsError.value = ''
  // 连点排序时会同时有两个请求在飞：回来的旧排序结果绝不能覆盖新的
  const sort = folderSort.value
  try {
    const result = await browseAlbums(undefined, 3, { limit: PAGE_SIZE, sort, refresh })
    if (sort !== folderSort.value) return
    albums.value = result.items
    albumsTotal.value = result.total
    albumsCursor.value = result.next_cursor ?? null
    albumsHasMore.value = result.has_more && Boolean(result.next_cursor)
    saveAlbumsSnapshot()
  } catch (err) {
    albumsError.value = err instanceof Error ? err.message : t('gallery.toolbar.loadFailed')
  } finally {
    albumsLoading.value = false
    if (albumsQueued !== null) {
      const next = albumsQueued
      albumsQueued = null
      void loadAlbums(next)
    }
  }
}

async function loadMoreAlbums() {
  const cursor = albumsCursor.value
  if (!albumsHasMore.value || !cursor || albumsLoading.value || loadingMore.value) return
  const sort = folderSort.value
  loadingMore.value = true
  try {
    const result = await browseAlbums(undefined, 3, { limit: PAGE_SIZE, sort, cursor })
    // 切排序会把游标置 null 重拉：回来的还是旧游标就属于旧的流，丢弃
    if (sort !== folderSort.value || albumsCursor.value !== cursor) return
    const seen = new Set(albums.value.map((album) => album.path))
    albums.value = [...albums.value, ...result.items.filter((album) => !seen.has(album.path))]
    albumsTotal.value = result.total
    albumsCursor.value = result.next_cursor ?? null
    albumsHasMore.value = result.has_more && Boolean(result.next_cursor)
    saveAlbumsSnapshot()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    loadingMore.value = false
  }
}

function setPhotoView(view: PhotoView) {
  if (photoView.value === view) return
  photoView.value = view
  localStorage.setItem(PHOTO_VIEW_KEY, view)
  closeAlbum()
  // 切到文件夹墙一律静默刷新（v4.8.1）：快照只保证第一帧有东西看，
  // 但不能拿它当答案 —— 换挂载点后旧相册会一直赖着不走。
  if (view === 'albums') void loadAlbums()
}

// ---------------- 分组选择（v4.6.16，v4.6.18 收敛铺法） ----------------
//
// v4.6.16 给文件夹视图加过「平铺 / 分层」二选一，分层 = 从挂载根逐层下钻。
// 实际用下来这套下钻很别扭：面包屑 + 每层把「当前目录自己」也画成一张卡片、
// 点击后整页换一批内容，用户要的只是「文件夹堆在一起」（v4.6.18 反馈）。
// 现在铺法只有一种：全库文件夹一面墙，按目录路径升序（同父目录相邻），
// 点卡片进册。媒体流固定按天时间线（照片「时间线」/ 影视「全部影片」），
// 不再提供流内分组切换——按目录浏览交给平级的「文件夹」视图。

function persisted<T extends string>(key: string, allowed: readonly T[], fallback: T) {
  const saved = localStorage.getItem(key) as T | null
  return ref(allowed.includes(saved as T) ? (saved as T) : fallback)
}

/** 影视库顶层视图：videos=全部影片媒体流（v4.6.19 起默认），folders=文件夹卡片 */
const cinemaView = persisted<'folders' | 'videos'>(
  'asmoday.cinema.view.v2',
  ['folders', 'videos'],
  'videos',
)
function setCinemaView(view: 'folders' | 'videos') {
  if (cinemaView.value === view) return
  cinemaView.value = view
  localStorage.setItem('asmoday.cinema.view.v2', view)
  if (view === 'folders') {
    closeCinemaAlbum()
    void loadCinemaAlbums()
  }
}

/** 分段开关（按时间/按文件夹、文件夹/全部影片）共用的选项与样式 */
const SEG_CLASS = 'rounded px-2.5 py-1 transition-colors'
function segActive(active: boolean): string {
  return active ? 'bg-accent-soft text-accent' : 'text-muted hover:text-ink'
}

// ---------------- 等高行布局 + 年份刻度（v4.6.19） ----------------
//
// 时间线从「等宽方格网格」换成 Immich 那一屏的样子：按天一段，每段里是若干**等高行**，
// 同一行每张图按自己的真实宽高比占宽，行高由「排满容器宽度」反推出来 —— 横图竖图
// 都完整、不裁不拉伸，也不会像方格那样把竖图裁成方图。
//
// 行宽必须依赖容器实测宽度，所以两个滚动区各自挂一个 ResizeObserver；
// 图片真实宽高由后端 `dims=1` 附带（见 src/api/media.rs 的 image_dims）。
function measureWidth(el: HTMLElement): number {
  const style = getComputedStyle(el)
  const pad = Number.parseFloat(style.paddingLeft) + Number.parseFloat(style.paddingRight)
  const width = el.clientWidth - (Number.isFinite(pad) ? pad : 0)
  return Math.max(0, width)
}

const timelineEl = ref<HTMLElement | null>(null)
const timelineWidth = ref(0)
const cinemaAllEl = ref<HTMLElement | null>(null)
const cinemaWidth = ref(0)
let timelineRo: ResizeObserver | null = null
let cinemaRo: ResizeObserver | null = null

watch(timelineEl, (el) => {
  timelineRo?.disconnect()
  timelineRo = null
  if (!el) return
  timelineWidth.value = measureWidth(el)
  timelineRo = new ResizeObserver((entries) => {
    const entry = entries[0]
    if (entry) timelineWidth.value = entry.contentRect.width
  })
  timelineRo.observe(el)
})

watch(cinemaAllEl, (el) => {
  cinemaRo?.disconnect()
  cinemaRo = null
  if (!el) return
  cinemaWidth.value = measureWidth(el)
  cinemaRo = new ResizeObserver((entries) => {
    const entry = entries[0]
    if (entry) cinemaWidth.value = entry.contentRect.width
  })
  cinemaRo.observe(el)
})

// ---------------- 排序重排动画（v4.9.0，FLIP） ----------------
//
// 容器必须是滚动容器本身（时间线）或它的直接子层（各种网格墙）。`useFlip` 用
// 「相对容器的内容坐标」记录位置，所以滚动位置变了也不会算错位移。
const photoAlbumsEl = ref<HTMLElement | null>(null)
const cinemaAlbumsEl = ref<HTMLElement | null>(null)
const albumGridEl = ref<HTMLElement | null>(null)
const cinemaGridEl = ref<HTMLElement | null>(null)

const timelineFlip = useFlip(timelineEl)
const cinemaFlowFlip = useFlip(cinemaAllEl)
const photoFolderFlip = useFlip(photoAlbumsEl)
const cinemaFolderFlip = useFlip(cinemaAlbumsEl)
const albumGridFlip = useFlip(albumGridEl)
const cinemaGridFlip = useFlip(cinemaGridEl)

/** 行高：窄屏矮一点一屏能多放两行，宽屏拉高让单张更有存在感 */
function targetRowHeight(width: number): number {
  if (width < 640) return 132
  if (width < 1100) return 168
  return 196
}

/** 行内格子间距，对齐 Immich 的紧凑感 */
const ROW_GAP = 3

const timelineRows = computed(() =>
  timelineGroups.value.map((group) => ({
    group,
    rows: justifiedRows(group.items, tileRatio, timelineWidth.value, {
      targetHeight: targetRowHeight(timelineWidth.value || 1200),
      gap: ROW_GAP,
    }),
  })),
)

const cinemaRows = computed(() =>
  cinemaVideoGroups.value.map((group) => ({
    group,
    rows: justifiedRows(group.items, tileRatio, cinemaWidth.value, {
      targetHeight: targetRowHeight(cinemaWidth.value || 1200),
      gap: ROW_GAP,
    }),
  })),
)

// 尺子浮层的月份名跟语言走：zh「2025年3月」、en「March 2025」，与 Immich 一致
const railMonthFormat = computed(() =>
  new Intl.DateTimeFormat(locale.value, { year: 'numeric', month: 'long' }),
)
const railMonthTitle = (year: number, month: number) =>
  railMonthFormat.value.format(new Date(year, month - 1, 1))

// 照片库与影视库各一条独立滚动流，虚拟尺共用同一个组合式函数（解构出来给模板用）
const timelineRail = useYearRail(timelineEl, timelineGroups, { monthTitle: railMonthTitle })
const {
  track: timelineRailTrack,
  segments: timelineRailSegments,
  active: timelineRailActiveYear,
  activeTitle: timelineRailActiveTitle,
  activeIndex: timelineRailIndex,
  indicatorTop: timelineRailIndicatorTop,
  dragging: timelineRailDragging,
  hovering: timelineRailHovering,
  hoverY: timelineRailHoverY,
  hoverTitle: timelineRailHoverTitle,
  scrolling: timelineRailScrolling,
  isCoarse: timelineRailCoarse,
  setEl: setGroupEl,
  onScroll: onTimelineScroll,
  onPointerDown: onTimelineRailDown,
  onPointerMove: onTimelineRailMove,
  onPointerUp: onTimelineRailUp,
  onPointerLeave: onTimelineRailLeave,
  onKeydown: onTimelineRailKey,
} = timelineRail

const cinemaRail = useYearRail(cinemaAllEl, cinemaVideoGroups, { monthTitle: railMonthTitle })
const {
  track: cinemaRailTrack,
  segments: cinemaRailSegments,
  active: cinemaRailActiveYear,
  activeTitle: cinemaRailActiveTitle,
  activeIndex: cinemaRailIndex,
  indicatorTop: cinemaRailIndicatorTop,
  dragging: cinemaRailDragging,
  hovering: cinemaRailHovering,
  hoverY: cinemaRailHoverY,
  hoverTitle: cinemaRailHoverTitle,
  scrolling: cinemaRailScrolling,
  isCoarse: cinemaRailCoarse,
  setEl: setCinemaGroupEl,
  onScroll: onCinemaScroll,
  onPointerDown: onCinemaRailDown,
  onPointerMove: onCinemaRailMove,
  onPointerUp: onCinemaRailUp,
  onPointerLeave: onCinemaRailLeave,
  onKeydown: onCinemaRailKey,
} = cinemaRail

// Immich 口径：触屏设备空闲时整条尺淡出，滚动/拖拽时浮现；桌面常显
const timelineRailVisible = computed(
  () => !timelineRailCoarse.value || timelineRailScrolling.value || timelineRailDragging.value,
)
const cinemaRailVisible = computed(
  () => !cinemaRailCoarse.value || cinemaRailScrolling.value || cinemaRailDragging.value,
)

// 模板 ref 用 setter 形式：vue-tsc 才能识别为已使用，且不接受 null 直接绑 :ref
function setTimelineRailTrack(el: unknown) {
  timelineRailTrack.value = el instanceof HTMLElement ? el : null
}
function setCinemaRailTrack(el: unknown) {
  cinemaRailTrack.value = el instanceof HTMLElement ? el : null
}

// 首屏、续页、窗口缩放都会改变各组的纵向位置，重排后重新认一次当前年份
watch([() => timelineRows.value.length, timelineWidth], () => {
  void nextTick(timelineRail.update)
})
watch([() => cinemaRows.value.length, cinemaWidth], () => {
  void nextTick(cinemaRail.update)
})

onBeforeUnmount(() => {
  timelineRo?.disconnect()
  cinemaRo?.disconnect()
  if (mountTimer !== null) window.clearInterval(mountTimer)
  mountTimer = null
  document.removeEventListener('visibilitychange', onVisibilityChange)
})

async function openAlbum(album: Album) {
  activeAlbum.value = album
  await loadAlbumItems(album)
}

/** 相册详情只要图片与视频：后端 `kind=media` 会连音频一起返回（v4.9.67） */
function albumMedia(list: MediaItem[]): MediaItem[] {
  return list.filter((item) => item.kind === 'image' || item.kind === 'video')
}

/**
 * 拉册内第一屏（重试按钮也走这里，避免失败只能退出再进）。
 *
 * `silent` 用于「只换排序」：不清列表、不进骨架态，否则网格会被卸载一瞬，
 * 排序动画（FLIP）就没地方播了。数据到了直接整体替换。
 */
async function loadAlbumItems(album: Album, options: { silent?: boolean } = {}) {
  const silent = options.silent === true && albumItems.value.length > 0
  if (!silent) {
    albumLoading.value = true
    albumItems.value = []
    albumCursor.value = null
    albumHasMore.value = false
  }
  albumError.value = ''
  const sort = gridSort.value
  try {
    // 只列册内第一层（depth=0 = 不进子目录，与后端统计 count 的口径一致，
    // v2.8 相册视图同款；递归会把子目录的图也算进来，条数就对不上了）。
    // v4.9.67：改拉 image+video 混流，翻页序列里才有同目录视频；音频不属于相册。
    const result = await browseMedia(album.path, 'media', 0, {
      limit: PAGE_SIZE,
      sort,
    })
    if (sort !== gridSort.value) return
    albumItems.value = albumMedia(result.items)
    albumCursor.value = result.next_cursor ?? null
    albumHasMore.value = result.has_more && Boolean(result.next_cursor)
  } catch (err) {
    albumError.value = err instanceof Error ? err.message : t('gallery.toolbar.loadFailed')
  } finally {
    if (!silent) albumLoading.value = false
  }
}

async function loadMoreAlbumItems() {
  const album = activeAlbum.value
  const cursor = albumCursor.value
  if (!album || !albumHasMore.value || !cursor || loadingMore.value) return
  const sort = gridSort.value
  loadingMore.value = true
  try {
    const result = await browseMedia(album.path, 'media', 0, {
      limit: PAGE_SIZE,
      cursor,
      sort,
    })
    // 册被关掉/换册、或排序已换 → 这页属于旧的上下文，丢弃（v4.9.13 审查修复）
    if (sort !== gridSort.value || activeAlbum.value !== album || albumCursor.value !== cursor) {
      return
    }
    const seen = new Set(albumItems.value.map((item) => item.path))
    albumItems.value = [
      ...albumItems.value,
      ...albumMedia(result.items).filter((item) => !seen.has(item.path)),
    ]
    albumCursor.value = result.next_cursor ?? null
    albumHasMore.value = result.has_more && Boolean(result.next_cursor)
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    loadingMore.value = false
  }
}

function closeAlbum() {
  activeAlbum.value = null
  albumItems.value = []
  albumError.value = ''
  albumLoading.value = false
  albumCursor.value = null
  albumHasMore.value = false
}

// ---------------- 影视库文件夹（v4.4.8：与照片相册同构） ----------------
//
// 照片库的相册卡片来自 `/api/media/albums?kind=image`——后端统一算「直接含这类媒体的
// 目录」，count 只数第一层。影视库此前是在前端拿「已加载那几页里每个视频的 folder」
// 现场分区，两边口径完全不一致：同一棵树，图片是一张卡片，视频却按完整相对路径各占
// 一区，深目录还会把同一部剧拆成好几段。现在同样走 albums 接口（kind=video），
// 层级、计数、卡片样式都与照片库对齐。
const cinemaAlbums = ref<Album[]>([])
const cinemaAlbumsLoading = ref(false)
const cinemaAlbumsError = ref('')
const cinemaAlbumsSkeleton = useDeferredLoading(cinemaAlbumsLoading)
const cinemaAlbumsCursor = ref<string | null>(null)
const cinemaAlbumsHasMore = ref(false)
const cinemaAlbumsTotal = ref(0)
const activeCinemaAlbum = ref<Album | null>(null)
const cinemaItems = ref<MediaItem[]>([])
/** 影视文件夹详情里真正渲染的那批：与时间线同口径支持收藏筛选 */
const visibleCinemaItems = computed(() => cinemaItems.value.filter(favoriteVisible))
const cinemaLoading = ref(false)
const cinemaSkeleton = useDeferredLoading(cinemaLoading)
const cinemaCursor = ref<string | null>(null)
const cinemaHasMore = ref(false)
const cinemaCoverFailed = ref(new Set<string>())

function markCinemaCoverFailed(path: string) {
  cinemaCoverFailed.value = new Set(cinemaCoverFailed.value).add(path)
}

let cinemaAlbumsQueued: boolean | null = null

async function loadCinemaAlbums(refresh = false) {
  if (cinemaAlbumsLoading.value) {
    cinemaAlbumsQueued = refresh
    return
  }
  cinemaAlbumsLoading.value = true
  cinemaAlbumsError.value = ''
  const sort = folderSort.value
  try {
    const result = await browseAlbums(undefined, 3, {
      kind: 'video',
      limit: PAGE_SIZE,
      sort,
      refresh,
    })
    if (sort !== folderSort.value) return
    cinemaAlbums.value = result.items
    cinemaAlbumsTotal.value = result.total
    cinemaAlbumsCursor.value = result.next_cursor ?? null
    cinemaAlbumsHasMore.value = result.has_more && Boolean(result.next_cursor)
    saveCinemaAlbumsSnapshot()
  } catch (err) {
    cinemaAlbumsError.value = err instanceof Error ? err.message : t('gallery.toolbar.loadFailed')
  } finally {
    cinemaAlbumsLoading.value = false
    if (cinemaAlbumsQueued !== null) {
      const next = cinemaAlbumsQueued
      cinemaAlbumsQueued = null
      void loadCinemaAlbums(next)
    }
  }
}

async function loadMoreCinemaAlbums() {
  const cursor = cinemaAlbumsCursor.value
  if (!cinemaAlbumsHasMore.value || !cursor || cinemaAlbumsLoading.value || loadingMore.value) return
  const sort = folderSort.value
  loadingMore.value = true
  try {
    const result = await browseAlbums(undefined, 3, {
      kind: 'video',
      limit: PAGE_SIZE,
      sort,
      cursor,
    })
    if (sort !== folderSort.value || cinemaAlbumsCursor.value !== cursor) return
    const seen = new Set(cinemaAlbums.value.map((album) => album.path))
    cinemaAlbums.value = [
      ...cinemaAlbums.value,
      ...result.items.filter((album) => !seen.has(album.path)),
    ]
    cinemaAlbumsTotal.value = result.total
    cinemaAlbumsCursor.value = result.next_cursor ?? null
    cinemaAlbumsHasMore.value = result.has_more && Boolean(result.next_cursor)
    saveCinemaAlbumsSnapshot()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    loadingMore.value = false
  }
}

async function openCinemaAlbum(album: Album, options: { silent?: boolean } = {}) {
  const silent = options.silent === true && cinemaItems.value.length > 0
  activeCinemaAlbum.value = album
  if (!silent) {
    cinemaLoading.value = true
    cinemaItems.value = []
    cinemaCursor.value = null
    cinemaHasMore.value = false
  }
  const sort = gridSort.value
  try {
    // depth=0：只列这一层，与卡片上的 count 口径一致（同照片相册）
    const result = await browseMedia(album.path, 'video', 0, {
      limit: PAGE_SIZE,
      sort,
    })
    if (sort !== gridSort.value) return
    cinemaItems.value = result.items
    cinemaCursor.value = result.next_cursor ?? null
    cinemaHasMore.value = result.has_more && Boolean(result.next_cursor)
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    if (!silent) cinemaLoading.value = false
  }
}

async function loadMoreCinemaItems() {
  const album = activeCinemaAlbum.value
  const cursor = cinemaCursor.value
  if (!album || !cinemaHasMore.value || !cursor || loadingMore.value) return
  const sort = gridSort.value
  loadingMore.value = true
  try {
    const result = await browseMedia(album.path, 'video', 0, {
      limit: PAGE_SIZE,
      cursor,
      sort,
    })
    if (
      sort !== gridSort.value ||
      activeCinemaAlbum.value !== album ||
      cinemaCursor.value !== cursor
    ) {
      return
    }
    const seen = new Set(cinemaItems.value.map((item) => item.path))
    cinemaItems.value = [...cinemaItems.value, ...result.items.filter((item) => !seen.has(item.path))]
    cinemaCursor.value = result.next_cursor ?? null
    cinemaHasMore.value = result.has_more && Boolean(result.next_cursor)
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    loadingMore.value = false
  }
}

function closeCinemaAlbum() {
  activeCinemaAlbum.value = null
  cinemaItems.value = []
  cinemaLoading.value = false
  cinemaCursor.value = null
  cinemaHasMore.value = false
}

/** 影视文件夹标题：根目录那本显示「根目录」，其余用目录名（与照片相册同口径） */
function cinemaAlbumLabel(album: Album): string {
  return album.is_root ? t('gallery.photos.rootFolder') : album.name
}

function cinemaAlbumSubtitle(album: Album): string {
  return t('gallery.cinema.albumItems', { count: album.count })
}

function cinemaAlbumColor(album: Album): string {
  return album.cover_color ?? placeholderColor(album.path)
}

function cinemaAlbumHash(album: Album): string | null {
  return thumbHashToDataUrl(album.cover_hash)
}

// 相册详情与视频全屏在真机上都是一层历史：返回键先退这一层，
// 而不是把整个媒体库都退掉（此前按返回直接离开页面，返回过后还要重新载入列表）
useBackClose(computed(() => Boolean(activeAlbum.value)), closeAlbum)
useBackClose(computed(() => Boolean(activeCinemaAlbum.value)), closeCinemaAlbum)
// 灯箱自己挂 useBackClose：一层浮层一条历史哨兵，这里不能再压一层（v4.9.67）

/** 当前正在浏览的照片列表：相册详情与时间线各自独立 */
function currentPhotoList(): MediaItem[] {
  return photoView.value === 'albums' && activeAlbum.value
    ? visibleAlbumItems.value
    : photoItems.value
}

function albumColor(album: Album): string {
  return album.cover_color ?? placeholderColor(album.path)
}

/** 相册封面也没有缩略图时（首次浏览），用封面 ThumbHash 打底 */
function albumHash(album: Album): string | null {
  return thumbHashToDataUrl(album.cover_hash)
}

/**
 * 相册时间范围（v4.6.23，Immich 口径）：`2002/1 – 2012/6`，同一个月只写一次。
 * 时间戳缺失（0）就整段省略，退回只显示条目数。
 */
function albumRange(album: Album): string {
  const first = album.first_modified
  const last = album.modified
  if (!first || !last) return ''
  const fmt = (sec: number) => {
    const date = new Date(sec * 1000)
    return `${date.getFullYear()}/${date.getMonth() + 1}`
  }
  const start = fmt(Math.min(first, last))
  const end = fmt(Math.max(first, last))
  return start === end ? start : `${start} – ${end}`
}

/** 相册卡第二行：时间范围 · N 项（没有时间范围就只报数量） */
function albumMetaLabel(album: Album): string {
  const count = t('gallery.photos.albumItems', { count: album.count })
  const range = albumRange(album)
  return range ? `${range} · ${count}` : count
}

function cinemaMetaLabel(album: Album): string {
  const count = t('gallery.cinema.albumItems', { count: album.count })
  const range = albumRange(album)
  return range ? `${range} · ${count}` : count
}

/**
 * 相册标题（v2.8 口径）：挂载目录本身那本册显示「根目录」，其余用目录名。
 */
function albumLabel(album: Album): string {
  return album.is_root ? t('gallery.photos.rootFolder') : album.name
}

/**
 * 相册副标题（对齐 v2.9 的「N 张 · 路径」）。
 * 根目录相册与册名重复时只显示数量，避免「根目录 · 根目录」。
 */
function albumSubtitle(album: Album): string {
  if (album.is_root) return t('gallery.photos.albumItems', { count: album.count })
  const folder = relativeFolder(album.path)
  return folder === album.name
    ? t('gallery.photos.albumItems', { count: album.count })
    : t('gallery.photos.albumMeta', { count: album.count, folder })
}

/**
 * 文件夹墙卡片的副标题（v4.6.18，照片库与影视库共用）：只写「它在库里哪一层」。
 * 数量已经在角标上，路径才是同名文件夹之间唯一的区别；库根没有更有用的上级，留空。
 */
function folderPathHint(album: Album): string {
  if (album.is_root) return ''
  const folder = relativeFolder(album.path)
  return folder === album.name ? '' : folder
}

function markAlbumCoverFailed(path: string) {
  albumCoverFailed.value = new Set(albumCoverFailed.value).add(path)
}

/** 点开图片/视频：交给全局灯箱（设计文档 3.2：严禁重复造轮子） */
function openViewer(list: MediaItem[], index: number) {
  openLightbox(
    list.map((item) => ({
      path: item.path,
      name: item.name,
      kind: item.kind,
      subtitle: item.subtitle ?? null,
      size: item.size,
      modified: item.modified,
      // 统一查看器后，影视库的续播起点也得带进灯箱（v4.9.67）
      startAt: item.kind === 'video' ? resumeAt(item.path) : 0,
    })),
    index,
    { onProgress: savePosition },
  )
}

/**
 * 影视库点卡片：与照片库共用同一个灯箱，翻页序列就是当前视图里那批视频。
 * 以前这里直接把 `playing` 置成一条，等于另开了一套只有播放控制的查看器。
 */
function currentCinemaList(): MediaItem[] {
  return cinemaView.value === 'videos' ? videos.value : visibleCinemaItems.value
}

function openCinemaItem(video: MediaItem) {
  const list = currentCinemaList()
  const index = list.findIndex((item) => item.path === video.path)
  openViewer(index >= 0 ? list : [video], index >= 0 ? index : 0)
}

/** 长按弹出菜单后紧跟的那次 click 不该顺手开灯箱（与照片格同一口径） */
function onCinemaPlay(video: MediaItem) {
  if (press.takeFired()) return
  openCinemaItem(video)
}

// ---------------- 媒体库右键菜单（设计文档 3.2.5 / 8.4.13） ----------------
//
// 相册时间线、影视海报墙、音乐列表都复用全局 ContextMenu —— 媒体库不允许
// 变成「只能看不能操作」的死水。除了播放/下载/分享，**文件管理的整套变更动作
// （重命名 / 移动 / 复制 / 删除 / 属性）也必须原地可达**：弹窗来自
// components/FileOpsDialogs.vue，与文件管理是同一份实现，口径不会分叉。
const mediaMenu = ref<{ x: number; y: number; item: MediaItem; context: MediaTab } | null>(null)

/** 变更弹窗（与文件管理共用） */
const ops = ref<InstanceType<typeof FileOpsDialogs> | null>(null)

/**
 * 挂载点清单：媒体接口不返回 readonly，只能从挂载点配置反推。
 * 取「最长前缀命中」，避免 `/mnt/a` 与 `/mnt/ab` 互相误判。
 */
const mounts = ref<MountPoint[]>([])

function mountForPath(path: string): MountPoint | null {
  const normalized = path.replace(/\\/g, '/')
  let matched: MountPoint | null = null
  let matchedLength = -1
  for (const mount of mounts.value) {
    const prefix = mount.path.replace(/\\/g, '/').replace(/\/+$/, '')
    if (
      prefix &&
      normalized.toLowerCase().startsWith(prefix.toLowerCase()) &&
      prefix.length > matchedLength
    ) {
      matched = mount
      matchedLength = prefix.length
    }
  }
  return matched
}

/** 只读挂载点：变更项统一置灰并带原因（设计文档 3.2.6） */
function readonlyAt(path: string): boolean {
  return mountForPath(path)?.readonly ?? false
}

/** 变更弹窗的默认目标目录：当前打开的册，否则库根 */
const opsStartDir = computed(
  () => activeAlbum.value?.path ?? activeCinemaAlbum.value?.path ?? root.value,
)

function openMediaMenu(event: MouseEvent, item: MediaItem, context: MediaTab) {
  mediaMenu.value = { x: event.clientX, y: event.clientY, item, context }
}

/**
 * 触屏没有右键：长按 = 打开同一个菜单（窄屏下 ContextMenu 自己会变成底部面板）。
 * 长按后紧跟的那次 click 由 `press.takeFired()` 吞掉，避免「弹菜单的同时打开大图/开始播放」。
 */
const press = useLongPress<{ item: MediaItem; context: MediaTab }>(({ item, context }) => {
  mediaMenu.value = { x: 0, y: 0, item, context }
})

/** 照片单击：长按已经弹过菜单就不再打开大图 */
function openPhotoTile(list: MediaItem[], index: number) {
  if (press.takeFired()) return
  openViewer(list, index)
}

/**
 * 等高行里点某一格（v4.6.19）：分组只是视觉切段，灯箱序列取当前照片视图的
 * 完整列表——时间线跨天/跨文件夹也能一路翻下去，不再只困在点击那一天那一组。
 */
function openPhotoCell(item: MediaItem) {
  const list = currentPhotoList()
  const index = list.findIndex((entry) => entry.path === item.path)
  if (index >= 0) openPhotoTile(list, index)
}

/**
 * 音乐行单击：同上。
 *
 * 已经在放的那一首再点一次 = 暂停 / 继续（v4.6.8）。以前不管点什么都走
 * `player.play()`，它只会把 `playing` 置成 true —— 于是正在放的那行点下去毫无反应，
 * 想暂停只能去摸底部的悬浮播放条。
 */
function playTrackAt(track: MediaItem) {
  if (press.takeFired()) return
  if (player.isCurrent(track.path)) {
    player.toggle()
    return
  }
  // 队列就是屏幕上这一份（从专辑点进来时只播这张专辑）
  const queue = visibleTracks.value
  const index = queue.findIndex((item) => item.path === track.path)
  player.play(queue, index > 0 ? index : 0)
}

/** 媒体条目 → 变更弹窗的作用对象（媒体库里的条目一律是文件） */
function mediaTarget(item: MediaItem) {
  return { name: item.name, path: item.path, is_dir: false }
}

const mediaMenuItems = computed<ContextMenuItem[]>(() => {
  const current = mediaMenu.value
  if (!current) return []
  const item = current.item
  const hint = t('files.readonly.tooltip')
  const readonly = readonlyAt(item.path)
  const items: ContextMenuItem[] = []
  items.push({
    id: 'open',
    label:
      current.context === 'photos' ? t('files.mediaMenu.open') : t('files.mediaMenu.play'),
    icon: current.context === 'photos' ? 'eye' : 'play',
  })
  items.push({ id: 'download', label: t('files.mediaMenu.download'), icon: 'download' })
  items.push({ id: 'share', label: t('files.mediaMenu.share'), icon: 'share' })
  if (item.kind === 'image') {
    items.push({ id: 'directLink', label: t('files.mediaMenu.directLink'), icon: 'link' })
  }
  items.push({
    id: 'favorite',
    label: isFavorite(item.path) ? t('gallery.favorite.remove') : t('gallery.favorite.add'),
    icon: 'heart',
    divider: true,
  })
  // 下面是文件操作：与文件管理同一套弹窗、同一套置灰口径
  items.push({
    id: 'rename',
    label: t('files.menu.rename'),
    icon: 'edit',
    divider: true,
    disabled: readonly,
    hint,
  })
  items.push({
    id: 'move',
    label: t('files.menu.moveTo'),
    icon: 'arrowRight',
    disabled: readonly,
    hint,
  })
  items.push({
    id: 'copy',
    label: t('files.menu.copyTo'),
    icon: 'gallery',
    disabled: readonly,
    hint,
  })
  items.push({ id: 'properties', label: t('files.menu.properties'), icon: 'chip', divider: true })
  items.push({
    id: 'delete',
    label: t('files.menu.delete'),
    icon: 'trash',
    danger: true,
    disabled: readonly,
    hint,
  })
  return items
})

async function onMediaMenuSelect(id: string) {
  const current = mediaMenu.value
  mediaMenu.value = null
  if (!current) return
  const item = current.item
  switch (id) {
    case 'open': {
      if (current.context === 'photos') {
        const list = currentPhotoList()
        const index = list.findIndex((entry) => entry.path === item.path)
        openViewer(list, index > 0 ? index : 0)
      } else if (current.context === 'cinema') {
        openCinemaItem(item)
      } else {
        const index = audios.value.findIndex((entry) => entry.path === item.path)
        player.play(audios.value, index > 0 ? index : 0)
      }
      break
    }
    case 'download':
      window.open(rawUrl(item.path), '_blank', 'noopener')
      break
    case 'share':
      openShare(item.path, item.name)
      break
    case 'directLink':
      await copyDirectLink(item)
      break
    case 'favorite':
      await toggleFavorite(item)
      break
    case 'rename':
      ops.value?.openRename(mediaTarget(item))
      break
    case 'move':
      ops.value?.openTransfer('move', [mediaTarget(item)])
      break
    case 'copy':
      ops.value?.openTransfer('copy', [mediaTarget(item)])
      break
    case 'properties':
      ops.value?.openStat(mediaTarget(item))
      break
    case 'delete':
      ops.value?.openDelete([mediaTarget(item)])
      break
    default:
      break
  }
}

// ---------------- 文件夹右键菜单（相册 / 影视文件夹 / 音乐分区标题） ----------------
//
// 媒体库里的相册就是目录：改名、移动到别的挂载点、删掉空册，都必须能在这里做，
// 否则用户只能切回文件管理重走一遍路径。
const folderMenu = ref<{ x: number; y: number; album: Album; context: MediaTab } | null>(null)

function openFolderMenu(event: MouseEvent, album: Album, context: MediaTab) {
  folderMenu.value = { x: event.clientX, y: event.clientY, album, context }
}

/** 卡片长按 = 同一个菜单（触屏没有右键） */
const folderPress = useLongPress<{ album: Album; context: MediaTab }>(({ album, context }) => {
  folderMenu.value = { x: 0, y: 0, album, context }
})

/** 文件夹卡片单击：长按已经弹过菜单就不再进册 */
function openAlbumCard(album: Album) {
  if (folderPress.takeFired()) return
  void openAlbum(album)
}

function openCinemaCard(album: Album) {
  if (folderPress.takeFired()) return
  void openCinemaAlbum(album)
}

/** 目录 → 变更弹窗的作用对象 */
function folderTarget(album: Album) {
  return { name: album.name, path: album.path, is_dir: true }
}

const folderMenuItems = computed<ContextMenuItem[]>(() => {
  const current = folderMenu.value
  if (!current) return []
  const album = current.album
  // 库根 = 挂载点本身：改名/移动/删除都会把整个库挪走，一律不给（不是权限问题）
  const locked = album.is_root
  const readonly = readonlyAt(album.path)
  const hint = locked ? t('gallery.folder.rootLocked') : t('files.readonly.tooltip')
  const blocked = locked || readonly
  const items: ContextMenuItem[] = []
  if (current.context !== 'music') {
    // 「打开」永远可用：库根也只是一个目录，进得去
    items.push({ id: 'open', label: t('files.menu.openDir'), icon: 'folderOpen' })
  }
  items.push({ id: 'download', label: t('files.menu.download'), icon: 'archive' })
  items.push({
    id: 'rename',
    label: t('files.menu.rename'),
    icon: 'edit',
    divider: true,
    disabled: blocked,
    hint,
  })
  items.push({
    id: 'move',
    label: t('files.menu.moveTo'),
    icon: 'arrowRight',
    disabled: blocked,
    hint,
  })
  items.push({
    id: 'copy',
    label: t('files.menu.copyTo'),
    icon: 'gallery',
    disabled: locked,
    hint: locked ? t('gallery.folder.rootLocked') : t('files.readonly.tooltip'),
  })
  items.push({ id: 'properties', label: t('files.menu.properties'), icon: 'chip', divider: true })
  items.push({
    id: 'delete',
    label: t('files.menu.delete'),
    icon: 'trash',
    danger: true,
    disabled: blocked,
    hint,
  })
  return items
})

function onFolderMenuSelect(id: string) {
  const current = folderMenu.value
  folderMenu.value = null
  if (!current) return
  const album = current.album
  switch (id) {
    case 'open':
      if (current.context === 'photos') void openAlbum(album)
      else if (current.context === 'cinema') void openCinemaAlbum(album)
      break
    case 'download':
      triggerDownload(filesApi.archiveUrl(album.path))
      break
    case 'rename':
      ops.value?.openRename(folderTarget(album))
      break
    case 'move':
      ops.value?.openTransfer('move', [folderTarget(album)])
      break
    case 'copy':
      ops.value?.openTransfer('copy', [folderTarget(album)])
      break
    case 'properties':
      ops.value?.openStat(folderTarget(album))
      break
    case 'delete':
      ops.value?.openDelete([folderTarget(album)])
      break
    default:
      break
  }
}

/**
 * 变更完成后的刷新：**留在原地**。
 * 册内改名/删除只重拉册内一屏，不把用户踢回相册墙（那等于把上下文弄丢了）。
 */
async function refreshAfterOps() {
  if (tab.value === 'photos') {
    if (photoView.value === 'albums' && activeAlbum.value) {
      await loadAlbumItems(activeAlbum.value)
      void loadAlbums()
    } else {
      await load()
    }
    return
  }
  if (tab.value === 'cinema') {
    if (cinemaView.value === 'videos') {
      await load()
      return
    }
    if (activeCinemaAlbum.value) {
      await openCinemaAlbum(activeCinemaAlbum.value)
      void loadCinemaAlbums()
    } else {
      await load()
    }
    return
  }
  await load()
}

async function onOpsDone(_payload: FileOpDone) {
  await refreshAfterOps()
}

/** 图床直链：永久、无口令的 raw 分享地址（与文件管理里的同名动作一致） */
async function copyDirectLink(item: MediaItem) {
  try {
    const created = await sharesApi.create(item.path, { days: 0, allow_download: true })
    await navigator.clipboard.writeText(`${location.origin}${sharesApi.rawUrl(created.token)}`)
    showToast(t('files.menu.directLinkCopied'))
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('files.menu.directLinkFailed'))
  }
}

function onKey(event: KeyboardEvent) {
  const target = event.target as HTMLElement | null
  // 输入框里不抢键
  if (target && /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName)) return

  // 全局灯箱打开时按键归它：页面层一律不碰，避免 Esc 同时关灯箱又退出相册/影视文件夹
  if (lightboxState.open) return
  // 菜单与变更弹窗自己收 Esc：这一下只该关最上面那层，不能顺手把相册也退了
  if (event.key === 'Escape' && (mediaMenu.value || folderMenu.value || ops.value?.isOpen)) return
  // 相册详情里按 Esc 退回相册列表（对齐 v2.9）；灯箱会先消费掉 Esc 并 preventDefault，
  // 这里判 defaultPrevented，避免一次 Esc 连退两层
  if (event.key === 'Escape' && !event.defaultPrevented && activeAlbum.value) {
    closeAlbum()
  }
  if (event.key === 'Escape' && !event.defaultPrevented && activeCinemaAlbum.value) {
    closeCinemaAlbum()
  }
}

/**
 * 首屏加载。`refresh` 只由工具栏的「重新扫描」按钮传 true：
 * 后端其余时候都读目录快照（毫秒级），只有用户明确要求时才整树重扫。
 *
 * 屏幕上已经有内容（会话缓存贴回来的上一帧，或上一次的列表）时走**静默刷新**：
 * 不再进骨架态，失败也只轻提示，不把整页换成错误页（v4.6.8）。
 */
async function load(options: { refresh?: boolean } = {}) {
  const kind = streamKind.value
  // 换了分区就是换了一条数据流：静默刷新的前提是「屏幕上这堆东西本来就是这条流的」
  const silent = hasContent.value && loadedKind.value === kind
  if (silent) refreshing.value = true
  else loading.value = true
  error.value = ''
  // 文件夹墙 / 影视墙与时间线**并行**发起（v4.8.1）。以前排在 `browseMedia` 之后，
  // NAS 上时间线要走两分钟的树，用户切到「文件夹」就一直盯着上一帧的旧相册
  // ——「换了挂载点还显示旧目录」最直接的来源就是这个先后顺序。
  if (tab.value === 'photos') void loadAlbums(options.refresh)
  if (tab.value === 'cinema') void loadCinemaAlbums(options.refresh)
  try {
    const result = await browseMedia(undefined, kind, 2, {
      limit: PAGE_SIZE,
      sort: streamSort(),
      refresh: options.refresh,
      // 等高行布局要真实宽高比（时间线与影视都不例外）；音乐库是列表，省下这批文件头
      dims: kind !== 'audio',
    })
    // 连点分区时可能同时有两条流在飞：回来的不是当前这条就丢弃
    if (kind !== streamKind.value) return
    items.value = []
    loadedPaths.clear()
    appendItems(result.items)
    loadedKind.value = kind
    root.value = result.root
    total.value = result.total
    counts.value = result.counts
    nextCursor.value = result.next_cursor ?? null
    hasMore.value = result.has_more && Boolean(result.next_cursor)
    hasContent.value = true
    saveMediaSnapshot()
    // 刷新时间线时退出已打开的册（数据可能整批变了）
    if (tab.value === 'photos') closeAlbum()
    if (tab.value === 'cinema') closeCinemaAlbum()
  } catch (err) {
    const message = err instanceof Error ? err.message : t('gallery.toolbar.loadFailed')
    // 有旧内容就只提示：让用户继续看已经加载好的部分，别把屏幕清空
    if (silent) showToast(message)
    else error.value = message
  } finally {
    loading.value = false
    refreshing.value = false
  }
}

async function loadMoreMedia() {
  const cursor = nextCursor.value
  const kind = loadedKind.value ?? streamKind.value
  // 分区刚切过来、这条流还没换好时不能续页：旧游标配新 kind 会拉出错位的数据
  if (kind !== streamKind.value) return
  if (!hasMore.value || !cursor || loading.value || loadingMore.value) return
  // 请求时快照排序：回来时排序已换（切排序）或游标已被重拉覆盖（刷新），
  // 这页就属于旧的流，append 进去是错序数据（v4.9.13 审查修复）
  const sort = streamSort()
  loadingMore.value = true
  try {
    const result = await browseMedia(undefined, kind, 2, {
      limit: PAGE_SIZE,
      cursor,
      sort,
      // 与 load() 同口径：音乐是列表，省下这批文件头（v4.9.14 审查补齐）
      dims: kind !== 'audio',
    })
    if (sort !== streamSort() || nextCursor.value !== cursor) return
    appendItems(result.items)
    total.value = result.total
    counts.value = result.counts
    nextCursor.value = result.next_cursor ?? null
    hasMore.value = result.has_more && Boolean(result.next_cursor)
    saveMediaSnapshot()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  } finally {
    loadingMore.value = false
  }
}

// ---------------- 挂载点监测（v4.9.2） ----------------
//
// 配置热重载只换后端内存里的那份配置，浏览器这边毫无感知：用户改完挂载点回到页面，
// 看到的还是旧库，只能去「更多 → 重新扫描」碰运气 —— 而那个按钮藏得连入口都找不到。
// 现在每 10s 轻量拉一次 `/api/files/mounts` 比对 `revision`（几十字节的响应），
// 一变就作废快照、重拉清单与列表；后端那边收到配置变更会同时唤醒索引器，
// 所以用户看到的不是「等 5 分钟」，而是「几秒后新挂载点的内容自己出现」。
const MOUNT_POLL_MS = 10_000
let mountTimer: number | null = null
let mountRevision: number | null = null
/** 刚发现挂载点变了、索引还在补：工具栏给一条看得见的说明 */
const indexingMounts = ref(false)

async function syncMounts() {
  if (document.visibilityState !== 'visible') return
  let data: Awaited<ReturnType<typeof filesApi.mounts>>
  try {
    data = await filesApi.mounts()
  } catch {
    // 网络抖动不是「挂载点变了」，别把正在看的库清掉
    return
  }
  const nextRevision = data.revision ?? null
  const revisionChanged =
    mountRevision !== null && nextRevision !== null && nextRevision !== mountRevision
  mountRevision = nextRevision
  mounts.value = data.mounts
  const live = mountsSignature()
  const fingerprintChanged = Boolean(snapshotMounts && live && snapshotMounts !== live)
  if (!revisionChanged && !fingerprintChanged) return

  dropSnapshots()
  indexingMounts.value = true
  try {
    await Promise.all([
      load(),
      tab.value === 'photos' ? loadAlbums() : Promise.resolve(),
      tab.value === 'cinema' ? loadCinemaAlbums() : Promise.resolve(),
    ])
  } finally {
    indexingMounts.value = false
  }
}

function onVisibilityChange() {
  if (document.visibilityState === 'visible') void syncMounts()
}

/** 「重新扫描」：用户显式要求穿透快照，重扫整棵树 */
function rescan() {
  if (refreshing.value) return
  void load({ refresh: true })
}

/**
 * 排序换了：时间线（以及影院的影片流）从第一页重来。
 *
 * 不复用 `load()` 是刻意的 —— `load()` 会顺带重拉相册墙并关掉已打开的册子，
 * 而用户只是换了个排序，不该被踢出当前相册。
 */
async function reloadTimeline() {
  nextCursor.value = null
  const sort = streamSort()
  const kind = loadedKind.value ?? streamKind.value
  try {
    const result = await browseMedia(undefined, kind, 2, {
      limit: PAGE_SIZE,
      sort,
      dims: kind !== 'audio',
    })
    if (sort !== streamSort() || kind !== streamKind.value) return
    items.value = []
    loadedPaths.clear()
    appendItems(result.items)
    total.value = result.total
    counts.value = result.counts
    nextCursor.value = result.next_cursor ?? null
    hasMore.value = result.has_more && Boolean(result.next_cursor)
    saveMediaSnapshot()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('gallery.toolbar.loadFailed'))
  }
}

/** 排序换了：正打开着的册子也要按新顺序重铺（照片册与影视册各自独立） */
async function reloadOpenAlbums() {
  if (activeAlbum.value) await loadAlbumItems(activeAlbum.value, { silent: true })
  if (activeCinemaAlbum.value) await openCinemaAlbum(activeCinemaAlbum.value, { silent: true })
}

function setGridSort(next: SortValue) {
  if (gridSort.value === next) return
  gridSort.value = next
  localStorage.setItem(GRID_SORT_KEY, next)
  timelineFlip.capture()
  albumGridFlip.capture()
  cinemaGridFlip.capture()
  cinemaFlowFlip.capture()
  void Promise.all([reloadTimeline(), reloadOpenAlbums()]).then(() => {
    // 排序变了，原来的滚动位置在内容坐标里已失去意义，回到顶部再看
    timelineEl.value?.scrollTo({ top: 0 })
    cinemaAllEl.value?.scrollTo({ top: 0 })
    void timelineFlip.play()
    void albumGridFlip.play()
    void cinemaGridFlip.play()
    void cinemaFlowFlip.play()
  })
}

/** 触底续接：按当前视图决定续哪条流（媒体列表 / 文件夹卡片 / 册内图片） */
async function loadMore() {
  if (loading.value || loadingMore.value) return
  if (tab.value === 'photos' && photoView.value === 'albums') {
    if (activeAlbum.value) await loadMoreAlbumItems()
    else await loadMoreAlbums()
    return
  }
  if (tab.value === 'cinema') {
    // 「全部影片」与媒体流共用同一条分页流（videos 只是 items 的过滤视图）
    if (cinemaView.value === 'videos') {
      await loadMoreMedia()
      return
    }
    if (activeCinemaAlbum.value) await loadMoreCinemaItems()
    else await loadMoreCinemaAlbums()
    return
  }
  await loadMoreMedia()
}

// ---------------- 触底观察器 ----------------
//
// 每个可滚动列表末尾放一个 1px 的 sentinel；只 observe 当前挂载的那一个
// （v-if 分支互斥，模板 ref 同时只有一个实例）。
const sentinel = ref<HTMLElement | null>(null)
let observer: IntersectionObserver | null = null

function observeSentinel(el: HTMLElement | null) {
  observer?.disconnect()
  if (el) observer?.observe(el)
}

// ---------------- 会话缓存：进页面先把上一帧贴出来（v4.6.8） ----------------
//
// 媒体库一次进入要同时拉「媒体列表 + 相册卡片」两条流，任何一条慢都会让首屏先闪
// 一下骨架。这里把两条流最后一次成功的结果记在内存里，下次进页面直接贴出来，
// 同时照旧重新拉取覆盖 —— 缓存只决定第一帧画什么（见 lib/view-cache.ts）。
interface MediaSnapshot {
  items: MediaItem[]
  root: string
  total: number
  counts: KindCounts
  nextCursor: string | null
  hasMore: boolean
  /** 保存时的挂载点集合指纹（v4.8.1）：对不上说明换了库，这一帧必须作废 */
  mounts?: string
}

interface AlbumsSnapshot {
  items: Album[]
  total: number
  cursor: string | null
  hasMore: boolean
  mounts?: string
}

const STREAM_KINDS = ['media', 'video', 'audio'] as const
type StreamKind = (typeof STREAM_KINDS)[number]
/** 媒体流快照按 kind 分开存：切分区时贴回来的是**这一区**的上一帧，不是别人的 */
const mediaSnapshotKey = (kind: StreamKind) => `gallery:media:${kind}`
const ALBUMS_SNAPSHOT_KEY = 'gallery:albums:image'
const CINEMA_ALBUMS_SNAPSHOT_KEY = 'gallery:albums:video'

/**
 * 挂载点集合指纹：排序后的路径拼一串。
 *
 * 快照只对「同一套挂载点」有意义。改了挂载点后如果还贴上一帧，用户看到的就是
 * 别的库的目录（v4.8.1 反馈：换了挂载点图片库仍显示旧相册）。挂载点清单还没
 * 拉回来时返回空串 —— 那表示「还不知道」，不参与判定。
 */
function mountsSignature(): string {
  return mounts.value
    .map((mount) => mount.path.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase())
    .sort()
    .join('|')
}

/** 保存快照时记下当时的挂载点指纹（列表为空说明还没拉到，留空不判定） */
function currentSignature(): string | undefined {
  return mountsSignature() || undefined
}

function saveMediaSnapshot() {
  writeCache(mediaSnapshotKey(loadedKind.value ?? streamKind.value), {
    items: items.value,
    root: root.value,
    total: total.value,
    counts: counts.value,
    nextCursor: nextCursor.value,
    hasMore: hasMore.value,
    mounts: currentSignature(),
  } satisfies MediaSnapshot)
}

function saveAlbumsSnapshot() {
  writeCache(ALBUMS_SNAPSHOT_KEY, {
    items: albums.value,
    total: albumsTotal.value,
    cursor: albumsCursor.value,
    hasMore: albumsHasMore.value,
    mounts: currentSignature(),
  } satisfies AlbumsSnapshot)
}

function saveCinemaAlbumsSnapshot() {
  writeCache(CINEMA_ALBUMS_SNAPSHOT_KEY, {
    items: cinemaAlbums.value,
    total: cinemaAlbumsTotal.value,
    cursor: cinemaAlbumsCursor.value,
    hasMore: cinemaAlbumsHasMore.value,
    mounts: currentSignature(),
  } satisfies AlbumsSnapshot)
}

/** 上一帧快照属于哪套挂载点（`undefined` = 快照里没记 / 还没拉到清单，不判定） */
let snapshotMounts: string | undefined

/** 有上一帧就贴上去并返回 true；此时 `loading` 保持 false，骨架整屏不出现 */
function seedFromCache(): boolean {
  const media = readCache<MediaSnapshot>(mediaSnapshotKey(streamKind.value))
  const photos = readCache<AlbumsSnapshot>(ALBUMS_SNAPSHOT_KEY)
  const cinema = readCache<AlbumsSnapshot>(CINEMA_ALBUMS_SNAPSHOT_KEY)
  if (!media && !photos && !cinema) return false
  snapshotMounts = media?.mounts ?? photos?.mounts ?? cinema?.mounts

  if (media) {
    items.value = media.items
    loadedKind.value = streamKind.value
    loadedPaths.clear()
    for (const item of media.items) loadedPaths.add(item.path)
    root.value = media.root
    total.value = media.total
    counts.value = media.counts
    nextCursor.value = media.nextCursor
    hasMore.value = media.hasMore
  }
  if (photos) {
    albums.value = photos.items
    albumsTotal.value = photos.total
    albumsCursor.value = photos.cursor
    albumsHasMore.value = photos.hasMore
  }
  if (cinema) {
    cinemaAlbums.value = cinema.items
    cinemaAlbumsTotal.value = cinema.total
    cinemaAlbumsCursor.value = cinema.cursor
    cinemaAlbumsHasMore.value = cinema.hasMore
  }
  // 有内容就不该再进骨架态；列表为空也算「已知结果」，照样直接画（空态页不是骨架）
  hasContent.value = true
  loading.value = false
  return true
}

/** 作废上一帧（挂载点变了，画面里那些目录已经不属于当前库） */
function dropSnapshots() {
  for (const kind of STREAM_KINDS) writeCache(mediaSnapshotKey(kind), null)
  writeCache(ALBUMS_SNAPSHOT_KEY, null)
  writeCache(CINEMA_ALBUMS_SNAPSHOT_KEY, null)
  items.value = []
  albums.value = []
  cinemaAlbums.value = []
  loadedPaths.clear()
  hasContent.value = false
  snapshotMounts = undefined
}

async function loadLibraryState() {
  try {
    const [favPaths, history] = await Promise.all([libraryApi.favorites(), libraryApi.history()])
    favorites.value = new Set(favPaths)
    progressMap.value = new Map(
      history
        .filter((entry) => (entry.progress ?? 0) > 0)
        .map((entry) => [entry.path, entry.progress ?? 0]),
    )
  } catch {
    /* 收藏/历史加载失败不阻塞画廊 */
  }
}

onMounted(() => {
  observer = new IntersectionObserver(
    (entries) => {
      if (entries.some((entry) => entry.isIntersecting)) void loadMore()
    },
    // 提前一屏预取：等真的滚到底才请求，用户会看到明显的空白等待
    { rootMargin: '800px 0px' },
  )
  observeSentinel(sentinel.value)
  // 先把上一次的画出来（有就完全不出现骨架），再照旧全量拉一次覆盖
  seedFromCache()
  void load()
  void loadLibraryState()
  // 挂载点清单：既给「只读挂载点置灰」用，也用来判断上一帧是不是别的库的。
  // v4.9.2 起改成轮询（配置热重载后前端必须能自己发现），切回标签页时也补一次。
  void syncMounts()
  mountTimer = window.setInterval(() => void syncMounts(), MOUNT_POLL_MS)
  document.addEventListener('visibilitychange', onVisibilityChange)
})

// 切换视图会换掉 sentinel 元素（v-if 分支互斥），这里跟着重新 observe
watch(sentinel, (el) => observeSentinel(el), { flush: 'post' })

// 快捷键：挂载/卸载由 useEventListener 成对处理
// v4.9.68：顶栏「更多」下拉已删，Esc 只剩「相册/影视文件夹 → 页面」一层归退，
// 灯箱仍由自己消费 Esc，不会再出现一次按键连退两层。
useEventListener(window, 'keydown', onKey)
</script>

<template>
  <section class="flex h-full min-h-0 flex-col">
    <!-- 顶部：照片子视图 + 控制区 -->
    <header class="flex shrink-0 flex-wrap items-center gap-4 border-b border-line px-4 py-2 md:px-6">
      <!-- 照片库双视图（设计文档 3.4.3）：[时间线]（默认）与 [文件夹]，两个平级视图缺一不可 -->
      <div
        v-if="tab === 'photos'"
        class="flex items-center gap-0.5 rounded-lg border border-line p-0.5 text-xs"
        data-testid="photo-view-switch"
      >
        <button
          class="rounded px-2.5 py-1 transition-colors"
          :class="
            photoView === 'timeline'
              ? 'bg-accent-soft text-accent'
              : 'text-muted hover:text-ink'
          "
          @click="setPhotoView('timeline')"
        >
          {{ t('gallery.photos.timeline') }}
        </button>
        <button
          class="rounded px-2.5 py-1 transition-colors"
          :class="
            photoView === 'albums'
              ? 'bg-accent-soft text-accent'
              : 'text-muted hover:text-ink'
          "
          @click="setPhotoView('albums')"
        >
          {{ t('gallery.photos.folders') }}
        </button>
      </div>

      <!-- 影视库顶层视图：全部影片媒体流（默认）/ 文件夹卡片 -->
      <div
        v-if="tab === 'cinema'"
        class="flex items-center gap-0.5 rounded-lg border border-line p-0.5 text-xs"
        data-testid="cinema-view-switch"
      >
        <button :class="[SEG_CLASS, segActive(cinemaView === 'videos')]" @click="setCinemaView('videos')">
          {{ t('gallery.view.allVideos') }}
        </button>
        <button :class="[SEG_CLASS, segActive(cinemaView === 'folders')]" @click="setCinemaView('folders')">
          {{ t('gallery.view.folders') }}
        </button>
      </div>

      <!-- 排序（v4.9.0）：文件夹墙给「名称/时间/体积/条目数」，网格给「时间/名称/体积」。
           以前这里是原生 select，只有两项、没有方向、展开也没动画 -->
      <SortMenu
        v-if="folderSortVisible"
        :model-value="folderSort"
        :keys="FOLDER_SORT_KEYS"
        data-testid="folder-sort"
        @update:model-value="setFolderSort"
      />
      <!-- 时间线恒为最近在前，不给排序按钮；册内网格仍可排序 -->
      <SortMenu
        v-else-if="tab !== 'music' && !(tab === 'photos' && photoView === 'timeline' && !activeAlbum) && !(tab === 'cinema' && cinemaView === 'videos')"
        :model-value="gridSort"
        :keys="GRID_SORT_KEYS"
        data-testid="grid-sort"
        @update:model-value="setGridSort"
      />

      <!-- 收藏筛选（v4.9.68）：常驻顶栏、带激活态，不再藏在「更多」下拉里。
           目录墙看的是目录卡片，不是媒体条目，此时禁用并说明原因，避免「打了勾没反应」。 -->
      <button
        type="button"
        class="flex h-7 shrink-0 items-center gap-1.5 rounded-md border px-2 text-[12px] transition-colors disabled:cursor-not-allowed disabled:opacity-40"
        :class="
          onlyFavorites
            ? 'border-accent/40 bg-accent-soft text-accent'
            : 'border-line text-muted hover:bg-elevated hover:text-ink'
        "
        :aria-pressed="onlyFavorites"
        :disabled="folderSortVisible"
        :title="
          folderSortVisible
            ? t('gallery.toolbar.favoritesWallHint')
            : t('gallery.toolbar.onlyFavoritesHint')
        "
        data-testid="gallery-favorites"
        @click="onlyFavorites = !onlyFavorites"
      >
        <AppIcon name="heart" :size="13" :class="onlyFavorites ? 'fill-current' : ''" />
        {{ t('gallery.toolbar.onlyFavorites') }}
        <!-- 激活态自带清除出口：筛选后空列表时不用回头找开关 -->
        <AppIcon v-if="onlyFavorites" name="close" :size="11" class="opacity-70" />
      </button>

      <div class="ml-auto flex items-center gap-2 text-[12px] text-muted">
        <!-- 改完挂载点能看见「系统在干活」，而不是一排没来的空骨架 -->
        <span
          v-if="indexingMounts"
          class="hidden items-center gap-1.5 text-accent md:flex"
          data-testid="indexing-mounts"
        >
          <span class="size-3 animate-spin rounded-full border-2 border-accent/30 border-t-accent" />
          {{ t('gallery.toolbar.indexingMounts') }}
        </span>
        <span
          v-else-if="showProgress"
          class="hidden text-[11px] md:inline"
          data-testid="gallery-progress"
        >
          {{ t('gallery.toolbar.loadedOf', { loaded: progress.loaded, total: progress.total }) }}
        </span>
        <!-- 重新扫描（v4.9.2）：以前塞在「更多」里，改完挂载点根本找不到入口 -->
        <button
          class="grid size-8 place-items-center rounded-lg transition-colors hover:bg-elevated hover:text-ink disabled:opacity-50"
          :title="t('gallery.toolbar.rescan')"
          :disabled="refreshing"
          data-testid="gallery-rescan"
          @click="rescan"
        >
          <AppIcon name="refresh" :size="15" :class="refreshing || indexingMounts ? 'animate-spin' : ''" />
        </button>
      </div>
    </header>

    <!-- 加载中：骨架形状跟真实内容对齐（相册 4:3 / 照片方块 / 影视 16:9 / 音乐行），
         内容接上来时不会「跳一下版」；180ms 内出结果则完全不显示骨架 -->
    <div v-if="loading" class="min-h-0 flex-1 p-2 md:p-3">
      <div v-if="!loadingSkeleton" class="h-full" />
      <template v-else-if="tab === 'photos'">
        <div
          v-if="photoView === 'albums'"
          class="grid grid-cols-[repeat(auto-fill,minmax(140px,1fr))] gap-3 md:grid-cols-[repeat(auto-fill,minmax(190px,1fr))]"
        >
          <div v-for="i in 8" :key="i">
            <div class="skeleton aspect-[4/3] rounded-xl" />
            <div class="skeleton mt-2 h-3 w-2/3 rounded" />
            <div class="skeleton mt-1.5 h-2.5 w-1/3 rounded" />
          </div>
        </div>
        <div
          v-else
          class="grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-1.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-2"
        >
          <div v-for="i in 18" :key="i" class="skeleton aspect-square rounded-lg md:rounded-xl" />
        </div>
      </template>
      <div v-else-if="tab === 'cinema'">
        <!-- 页面标题也占位：否则卡片先出现、标题后到，整屏会往下跳一下 -->
        <div class="mb-4 flex items-center justify-between px-2 md:px-3">
          <div class="skeleton h-6 w-24 rounded-md" />
          <div class="skeleton h-3 w-16 rounded" />
        </div>
        <div
          class="grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] gap-4 md:grid-cols-[repeat(auto-fill,minmax(260px,1fr))]"
        >
          <div v-for="i in 6" :key="i">
            <div class="skeleton aspect-video rounded-xl" />
            <div class="skeleton mt-2 h-3 w-3/4 rounded" />
            <div class="skeleton mt-1.5 h-2.5 w-1/3 rounded" />
          </div>
        </div>
      </div>
      <div v-else class="space-y-1">
        <div v-for="i in 9" :key="i" class="flex items-center gap-3 px-2 py-2">
          <div class="skeleton size-10 shrink-0 rounded-lg" />
          <div class="min-w-0 flex-1">
            <div class="skeleton h-3 rounded" :style="{ width: `${54 + ((i * 11) % 34)}%` }" />
            <div class="skeleton mt-2 h-2.5 w-1/4 rounded" />
          </div>
        </div>
      </div>
    </div>

    <!-- 加载失败不能只报错不给路：重新扫描一次往往就恢复（快照没建好 / 索引重建中） -->
    <div v-else-if="error" class="grid min-h-0 flex-1 place-items-center px-6 text-center">
      <div>
        <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
          <AppIcon name="alert" :size="22" />
        </span>
        <p class="text-sm text-ink">{{ t('gallery.toolbar.loadFailed') }}</p>
        <p class="mt-1 max-w-xs text-xs text-muted">{{ error }}</p>
        <button
          class="mt-4 rounded-md border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50"
          data-testid="gallery-retry"
          @click="load({ refresh: true })"
        >
          {{ t('gallery.toolbar.rescan') }}
        </button>
      </div>
    </div>

    <!-- 照片：相册 / 时间线 两个平级视图（设计文档 3.4.3） -->
    <div v-else-if="tab === 'photos'" class="min-h-0 flex-1">
      <!-- 相册详情：只看当前这本相册里的图片 -->
      <div v-if="photoView === 'albums' && activeAlbum" class="flex h-full flex-col">
        <!-- 相册详情头（对齐 v2.9 交互）：返回 + 册名/册内路径 + 幻灯片，滚动时始终可见 -->
        <header
          class="sticky top-0 z-10 flex shrink-0 items-center gap-3 border-b border-line bg-canvas/85 px-4 py-2 backdrop-blur md:px-6"
        >
          <button
            class="flex shrink-0 items-center gap-0.5 rounded-md px-2 py-1 text-xs text-muted transition-colors hover:bg-elevated hover:text-ink"
            data-testid="album-back"
            @click="closeAlbum"
          >
            <AppIcon name="chevronLeft" :size="13" />
            {{ t('gallery.photos.backToFoldersView') }}
          </button>
          <div class="min-w-0 flex-1">
            <p class="truncate text-sm font-semibold text-ink">{{ albumLabel(activeAlbum) }}</p>
            <p class="truncate text-[12px] text-muted">{{ albumSubtitle(activeAlbum) }}</p>
          </div>
          <button
            class="shrink-0 rounded-md px-2 py-1 text-xs text-muted transition-colors hover:bg-elevated hover:text-ink disabled:cursor-not-allowed disabled:opacity-40"
            :disabled="albumLoading || visibleAlbumItems.length === 0"
            data-testid="album-slideshow"
            @click="openViewer(visibleAlbumItems, 0)"
          >
            {{ t('gallery.photos.slideshow') }}
          </button>
        </header>

        <div class="min-h-0 flex-1 overflow-y-auto p-2 md:p-3">
          <!-- 失败要能看见、能重试：以前只弹个 toast，然后界面显示成「相册是空的」 -->
          <div v-if="albumError" class="grid h-full place-items-center px-6 text-center">
            <div>
              <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
                <AppIcon name="alert" :size="22" />
              </span>
              <p class="text-sm text-ink">{{ t('gallery.toolbar.loadFailed') }}</p>
              <p class="mt-1 max-w-xs text-xs text-muted">{{ albumError }}</p>
              <button
                class="mt-4 rounded-md border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50"
                data-testid="album-retry"
                @click="activeAlbum && loadAlbumItems(activeAlbum)"
              >
                {{ t('gallery.toolbar.retry') }}
              </button>
            </div>
          </div>
          <div
            v-else-if="albumLoading"
            class="grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-1.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-2"
          >
            <template v-if="albumSkeleton">
              <div v-for="i in 12" :key="i" class="skeleton aspect-square rounded-lg md:rounded-xl" />
            </template>
            <div v-else class="h-24" />
          </div>
          <div
            v-else-if="visibleAlbumItems.length === 0"
            class="grid h-full place-items-center text-center"
          >
            <p class="text-sm text-muted">{{ emptyLabel }}</p>
          </div>
          <div
            v-else
            ref="albumGridEl"
            class="fade-in grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-1.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-2"
            data-testid="album-photos"
          >
            <PhotoTile
              v-for="(item, index) in visibleAlbumItems"
              :key="item.path"
              :data-flip-key="item.path"
              :item="item"
              @click="openPhotoTile(visibleAlbumItems, index)"
              @contextmenu.prevent="openMediaMenu($event, item, 'photos')"
              @touchstart.passive="press.start($event, { item, context: 'photos' })"
              @touchmove.passive="press.move"
              @touchend="press.cancel"
              @touchcancel="press.cancel"
            />
          </div>
          <!-- 触底续接（游标分页）：滚到这里自动取下一页 -->
          <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
            <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
            {{ t('gallery.toolbar.loadingMore') }}
          </div>
          <div v-if="albumHasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
          <p v-else-if="visibleAlbumItems.length > 0 && !loadingMore" class="py-4 text-center text-[11px] text-muted">
            {{ t('gallery.toolbar.allLoaded') }}
          </p>
        </div>
      </div>

      <!-- 相册卡片：封面取册内最新一张图，空相册后端已剔除 -->
      <!-- 文件夹墙（v4.6.18）：全库所有含图目录按路径升序铺一面墙，同父目录自然相邻；
           卡片是紧凑的「文件夹」样式（图标 + 名字 + 数量，封面只做淡背景），不再用大封面
           把人骗成「点开能看这组照片」的相册封皮 -->
      <div
        v-else-if="photoView === 'albums'"
        ref="photoAlbumsEl"
        class="h-full overflow-y-auto p-2 md:p-3"
        data-testid="photo-albums"
      >
        <!-- 首次加载：骨架连「标题 + 副标题」两行一起占位，真卡片接上来高度不跳 -->
        <div
          v-if="albums.length === 0 && albumsSkeleton"
          class="grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-2.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-3"
        >
          <div v-for="i in 12" :key="i">
            <div class="skeleton aspect-[4/3] rounded-lg" />
            <div class="skeleton mt-1.5 h-3 w-2/3 rounded" />
            <div class="skeleton mt-1 h-2.5 w-1/2 rounded" />
          </div>
        </div>

        <!-- 骨架还没到（180ms 内）：先留白，别闪一下「还没有相册」的空态 -->
        <div v-else-if="albums.length === 0 && albumsLoading" class="h-full" />

        <div
          v-else-if="albums.length === 0"
          class="grid h-full place-items-center px-6 text-center"
        >
          <div>
            <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
              <AppIcon :name="albumsError || counts.image > 0 ? 'alert' : 'gallery'" :size="22" />
            </span>
            <p class="text-sm text-ink">
              {{
                albumsError
                  ? t('gallery.toolbar.loadFailed')
                  : counts.image > 0
                    ? t('gallery.photos.albumStale')
                    : t('gallery.photos.albumEmpty')
              }}
            </p>
            <p class="mt-1 max-w-xs text-xs text-muted">
              {{
                albumsError
                  ? albumsError
                  : counts.image > 0
                    ? t('gallery.photos.albumStaleHint', { count: counts.image })
                    : t('gallery.photos.albumEmptyHint')
              }}
            </p>
            <!-- 明明索引里有图却没有相册 = 清单没拿到，给一个能自己救回来的入口 -->
            <button
              v-if="albumsError || counts.image > 0"
              class="mt-4 rounded-md border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50"
              data-testid="albums-retry"
              @click="loadAlbums(true)"
            >
              {{ t('gallery.toolbar.rescan') }}
            </button>
          </div>
        </div>

        <div
          v-else
          class="fade-in grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-2.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-3"
        >
          <button
            v-for="album in albums"
            :key="album.path"
            type="button"
            class="group min-w-0 text-left"
            :data-album="album.name"
            :data-flip-key="album.path"
            :title="folderPathHint(album) || albumLabel(album)"
            @click="openAlbumCard(album)"
            @contextmenu.prevent="openFolderMenu($event, album, 'photos')"
            @touchstart.passive="folderPress.start($event, { album, context: 'photos' })"
            @touchmove.passive="folderPress.move"
            @touchend="folderPress.cancel"
            @touchcancel="folderPress.cancel"
          >
            <!-- Immich 式封面卡（v4.6.23）：封面铺满 + 名称 + 「时间范围 · N 项」，
                 不再叠文件夹图标、模糊底纹和数量角标 —— 那些是文件管理器的语言 -->
            <div
              class="relative aspect-[4/3] overflow-hidden rounded-xl border border-line bg-elevated"
              :style="{ backgroundColor: albumColor(album) }"
            >
              <!-- ThumbHash 打底：封面还没到时先铺一层模糊色块，和 Immich 的占位一致 -->
              <img
                v-if="albumHash(album)"
                :src="albumHash(album)!"
                class="absolute inset-0 size-full object-cover"
                aria-hidden="true"
                alt=""
              />
              <img
                v-if="album.cover && !albumCoverFailed.has(album.path)"
                :src="thumbUrl(album.cover, THUMB_WIDTH.tile, album.modified)"
                class="absolute inset-0 size-full object-cover transition-transform duration-300 group-hover:scale-[1.02]"
                loading="lazy"
                alt=""
                @error="markAlbumCoverFailed(album.path)"
              />
              <span
                v-else
                class="absolute inset-0 grid place-items-center text-muted/60"
              >
                <AppIcon name="gallery" :size="22" />
              </span>
            </div>
            <p class="mt-2 truncate text-[13px] font-medium text-ink">{{ albumLabel(album) }}</p>
            <p class="mt-0.5 truncate text-[11px] text-muted">{{ albumMetaLabel(album) }}</p>
          </button>
        </div>
          <!-- 触底续接（游标分页）：滚到这里自动取下一页 -->
          <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
            <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
            {{ t('gallery.toolbar.loadingMore') }}
          </div>
          <div v-if="albumsHasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
          <p v-else-if="albums.length > 0 && !loadingMore" class="py-4 text-center text-[11px] text-muted">
            {{ t('gallery.toolbar.allLoaded') }}
          </p>
      </div>

      <!-- 时间线（v4.6.19，主视图）：按天分段 + 等高行，右侧年份刻度，对齐 Immich -->
      <div v-else class="relative h-full min-h-0">
        <div
          ref="timelineEl"
          class="h-full overflow-y-auto pr-6 md:pr-9"
          data-testid="photo-timeline"
          @scroll.passive="onTimelineScroll"
        >
          <div v-if="photoItems.length === 0" class="grid h-full place-items-center text-center">
            <div>
              <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
                <AppIcon name="gallery" :size="22" />
              </span>
              <p class="text-sm text-ink">{{ emptyLabel }}</p>
              <p class="mt-1 text-xs text-muted">{{ t('gallery.photos.emptyHint') }}</p>
            </div>
          </div>

          <template v-else>
            <section
              v-for="block in timelineRows"
              :key="block.group.key"
              :ref="(el) => setGroupEl(block.group.key, el)"
              class="pb-1.5"
              :data-day="block.group.key"
            >
              <!-- 非时间排序时是扁平组（label 为空）：没有「哪一天」可言，标题整行不出现 -->
              <h2
                v-if="block.group.label"
                class="sticky top-0 z-10 flex items-baseline gap-2 bg-canvas/85 px-3 pt-2.5 pb-1.5 text-[13px] font-semibold text-ink backdrop-blur md:px-4 md:text-sm"
              >
                {{ block.group.label }}
                <span class="text-[11px] font-normal text-muted">
                  {{ t('gallery.photos.albumItems', { count: block.group.items.length }) }}
                </span>
              </h2>
              <div class="flex flex-col gap-[3px] px-1 md:px-2">
                <div v-for="(row, rowIndex) in block.rows" :key="rowIndex" class="flex gap-[3px]">
                  <PhotoTile
                    v-for="cell in row.cells"
                    :key="cell.item.path"
                    :data-flip-key="cell.item.path"
                    :item="cell.item"
                    :cell-width="cell.width"
                    :cell-height="cell.height"
                    @click="openPhotoCell(cell.item)"
                    @contextmenu.prevent="openMediaMenu($event, cell.item, 'photos')"
                    @touchstart.passive="press.start($event, { item: cell.item, context: 'photos' })"
                    @touchmove.passive="press.move"
                    @touchend="press.cancel"
                    @touchcancel="press.cancel"
                  />
                </div>
              </div>
            </section>
          </template>
          <!-- 触底续接（游标分页）：滚到这里自动取下一页 -->
          <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
            <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
            {{ t('gallery.toolbar.loadingMore') }}
          </div>
          <div v-if="hasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
          <p v-else-if="photoItems.length > 0 && !loadingMore" class="py-4 text-center text-[11px] text-muted">
            {{ t('gallery.toolbar.allLoaded') }}
          </p>
        </div>

        <!-- 时间线虚拟尺标（Immich 口径）：按内容高度等比分月段，拖拽整屏可抓，
             悬停/拖拽浮层跟手，滚动时指示线旁挂当前月份气泡 -->
        <aside
          v-if="timelineRailSegments.length > 0"
          class="absolute inset-y-0 right-0.5 z-20"
          data-testid="timeline-years"
        >
          <div
            :ref="setTimelineRailTrack"
            class="relative h-full w-5 cursor-row-resize touch-none select-none outline-none transition-opacity duration-300 focus-visible:ring-1 focus-visible:ring-accent/50 md:w-11"
            :class="timelineRailVisible ? 'opacity-100' : 'pointer-events-none opacity-0'"
            role="slider"
            tabindex="0"
            aria-label="时间线"
            :aria-valuemin="1"
            :aria-valuemax="timelineRailSegments.length"
            :aria-valuenow="timelineRailIndex >= 0 ? timelineRailIndex + 1 : undefined"
            :aria-valuetext="timelineRailActiveTitle"
            @pointerdown="onTimelineRailDown"
            @pointermove="onTimelineRailMove"
            @pointerup="onTimelineRailUp"
            @pointercancel="onTimelineRailUp"
            @pointerleave="onTimelineRailLeave"
            @keydown="onTimelineRailKey"
          >
            <div class="absolute top-[30px] bottom-[10px] right-2 w-px bg-line md:right-4" />
            <template v-for="seg in timelineRailSegments" :key="seg.key">
              <!-- 年份标签：年份交界、自下而上防挤压；当前年份高亮 -->
              <span
                v-if="seg.showYearLabel"
                class="pointer-events-none absolute right-3.5 hidden -translate-y-full font-mono text-[11px] leading-none text-muted/80 md:block md:right-5"
                :class="timelineRailActiveYear === seg.year ? 'font-semibold text-accent' : ''"
                :style="{ top: `${seg.railTop + seg.railHeight - 1}px` }"
              >{{ seg.year }}</span>
              <!-- 月点：逐月一颗，太挤让位 -->
              <span
                v-if="seg.showDot"
                class="pointer-events-none absolute right-1.5 size-1 -translate-y-1/2 rounded-full bg-line md:right-3"
                :style="{ top: `${seg.railTop + seg.railHeight}px` }"
              />
            </template>
            <!-- 当前位置指示线；纯滚动时在旁边挂出月份气泡 -->
            <div
              class="pointer-events-none absolute right-1 h-0.5 w-6 bg-accent md:right-3"
              :style="{ top: `${timelineRailIndicatorTop}px` }"
            >
              <span
                v-if="timelineRailScrolling && !timelineRailHovering && !timelineRailDragging"
                class="absolute top-1/2 right-5 -translate-y-1/2 whitespace-nowrap rounded border border-line bg-canvas px-1.5 py-0.5 text-[11px] text-ink"
              >{{ timelineRailActiveTitle }}</span>
            </div>
            <!-- 跟手浮层：悬停/拖拽都显示，位置跟随指针 -->
            <div
              v-if="(timelineRailHovering || timelineRailDragging) && timelineRailHoverTitle"
              class="pointer-events-none absolute right-5 z-10 -translate-y-1/2 rounded border bg-canvas px-1.5 py-0.5 text-[11px] whitespace-nowrap text-ink"
              :class="timelineRailDragging ? 'border-b-2 border-b-accent border-line' : 'border-line'"
              :style="{ top: `${timelineRailHoverY}px` }"
            >{{ timelineRailHoverTitle }}</div>
          </div>
        </aside>
      </div>
    </div>

    <!-- 影视库（v4.4.8：与照片库同构，先文件夹卡片、点进去看影片） -->
    <div v-else-if="tab === 'cinema'" class="flex min-h-0 min-w-0 flex-1 flex-col">
      <!-- 文件夹详情 -->
      <div v-if="cinemaView === 'folders' && activeCinemaAlbum" class="flex h-full flex-col" data-testid="cinema-album">
        <header
          class="sticky top-0 z-10 flex shrink-0 items-center gap-3 border-b border-line bg-canvas/85 px-4 py-2 backdrop-blur md:px-6"
        >
          <button
            class="flex shrink-0 items-center gap-0.5 rounded-md px-2 py-1 text-xs text-muted transition-colors hover:bg-elevated hover:text-ink"
            data-testid="cinema-album-back"
            @click="closeCinemaAlbum"
          >
            <AppIcon name="chevronLeft" :size="13" />
            {{ t('gallery.cinema.backToFolders') }}
          </button>
          <div class="min-w-0 flex-1">
            <p class="truncate text-sm font-semibold text-ink">{{ cinemaAlbumLabel(activeCinemaAlbum) }}</p>
            <p class="truncate text-[12px] text-muted">{{ cinemaAlbumSubtitle(activeCinemaAlbum) }}</p>
          </div>
        </header>

        <div class="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6 md:py-6">
          <div
            v-if="cinemaLoading"
            class="grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] gap-4 md:grid-cols-[repeat(auto-fill,minmax(260px,1fr))]"
          >
            <template v-if="cinemaSkeleton">
              <div v-for="i in 6" :key="i">
                <div class="skeleton aspect-video rounded-xl" />
                <div class="skeleton mt-2 h-3 w-3/4 rounded" />
              </div>
            </template>
            <div v-else class="h-24" />
          </div>
          <div v-else-if="visibleCinemaItems.length === 0" class="grid h-full place-items-center text-center">
            <p class="text-sm text-muted">{{ emptyLabel }}</p>
          </div>
          <div
            v-else
            ref="cinemaGridEl"
            class="fade-in grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] gap-4 md:grid-cols-[repeat(auto-fill,minmax(260px,1fr))]"
            data-testid="cinema-videos"
          >
            <VideoCard
              v-for="video in visibleCinemaItems"
              :key="video.path"
              :data-flip-key="video.path"
              :video="video"
              :favorite="isFavorite(video.path)"
              :resume-at="resumeAt(video.path)"
              @play="onCinemaPlay(video)"
              @menu="openMediaMenu($event, video, 'cinema')"
              @favorite="toggleFavorite(video)"
              @touchstart.passive="press.start($event, { item: video, context: 'cinema' })"
              @touchmove.passive="press.move"
              @touchend="press.cancel"
              @touchcancel="press.cancel"
            />
          </div>
          <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
            <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
            {{ t('gallery.toolbar.loadingMore') }}
          </div>
          <div v-if="cinemaHasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
          <p
            v-else-if="visibleCinemaItems.length > 0 && !loadingMore"
            class="py-4 text-center text-[11px] text-muted"
          >
            {{ t('gallery.toolbar.allLoaded') }}
          </p>
        </div>
      </div>

      <!-- 文件夹卡片：封面取文件夹里最新的视频首帧，空文件夹后端已剔除 -->
      <!-- 文件夹墙（v4.6.18）：与照片库同一套紧凑卡片，按路径升序 -->
      <div
        v-else-if="cinemaView === 'folders'"
        ref="cinemaAlbumsEl"
        class="h-full overflow-y-auto px-4 py-4 md:px-6 md:py-6"
        data-testid="cinema-albums"
      >
        <div class="mb-4 flex items-center justify-between">
          <h1 class="text-xl font-bold text-ink md:text-2xl">{{ t('gallery.cinema.title') }}</h1>
          <span class="hidden text-sm text-muted md:block">
            {{ t('gallery.cinema.count', { count: cinemaAlbumsTotal || counts.video }) }}
          </span>
        </div>

        <div
          v-if="cinemaAlbums.length === 0 && cinemaAlbumsSkeleton"
          class="grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-2.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-3"
        >
          <div v-for="i in 12" :key="i">
            <div class="skeleton aspect-[4/3] rounded-lg" />
            <div class="skeleton mt-1.5 h-3 w-2/3 rounded" />
            <div class="skeleton mt-1 h-2.5 w-1/2 rounded" />
          </div>
        </div>

        <div v-else-if="cinemaAlbums.length === 0 && cinemaAlbumsLoading" class="h-24" />

        <div
          v-else-if="cinemaAlbums.length === 0"
          class="grid h-full place-items-center px-6 text-center"
        >
          <div>
            <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
              <AppIcon :name="cinemaAlbumsError ? 'alert' : 'video'" :size="22" />
            </span>
            <p class="text-sm text-ink">
              {{
                cinemaAlbumsError
                  ? t('gallery.toolbar.loadFailed')
                  : t('gallery.cinema.folderEmpty')
              }}
            </p>
            <p class="mt-1 max-w-xs text-xs text-muted">
              {{ cinemaAlbumsError || t('gallery.cinema.folderEmptyHint') }}
            </p>
            <button
              v-if="cinemaAlbumsError"
              class="mt-4 rounded-md border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50"
              data-testid="cinema-albums-retry"
              @click="loadCinemaAlbums(true)"
            >
              {{ t('gallery.toolbar.retry') }}
            </button>
          </div>
        </div>

        <div
          v-else
          class="fade-in grid grid-cols-[repeat(auto-fill,minmax(112px,1fr))] gap-2.5 md:grid-cols-[repeat(auto-fill,minmax(150px,1fr))] md:gap-3"
        >
          <button
            v-for="album in cinemaAlbums"
            :key="album.path"
            type="button"
            class="group min-w-0 text-left"
            :data-cinema-album="album.name"
            :data-flip-key="album.path"
            :title="folderPathHint(album) || cinemaAlbumLabel(album)"
            @click="openCinemaCard(album)"
            @contextmenu.prevent="openFolderMenu($event, album, 'cinema')"
            @touchstart.passive="folderPress.start($event, { album, context: 'cinema' })"
            @touchmove.passive="folderPress.move"
            @touchend="folderPress.cancel"
            @touchcancel="folderPress.cancel"
          >
            <div
              class="relative aspect-[4/3] overflow-hidden rounded-xl border border-line bg-elevated"
              :style="{ backgroundColor: cinemaAlbumColor(album) }"
            >
              <img
                v-if="cinemaAlbumHash(album)"
                :src="cinemaAlbumHash(album)!"
                class="absolute inset-0 size-full object-cover"
                aria-hidden="true"
                alt=""
              />
              <img
                v-if="album.cover && !cinemaCoverFailed.has(album.path)"
                :src="thumbUrl(album.cover, THUMB_WIDTH.tile, album.modified)"
                class="absolute inset-0 size-full object-cover transition-transform duration-300 group-hover:scale-[1.02]"
                loading="lazy"
                alt=""
                @error="markCinemaCoverFailed(album.path)"
              />
              <span
                v-else
                class="absolute inset-0 grid place-items-center text-muted/60"
              >
                <AppIcon name="film" :size="22" />
              </span>
            </div>
            <p class="mt-2 truncate text-[13px] font-medium text-ink">{{ cinemaAlbumLabel(album) }}</p>
            <p class="mt-0.5 truncate text-[11px] text-muted">{{ cinemaMetaLabel(album) }}</p>
          </button>
        </div>

        <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
          <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
          {{ t('gallery.toolbar.loadingMore') }}
        </div>
        <div v-if="cinemaAlbumsHasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
        <p
          v-else-if="cinemaAlbums.length > 0 && !loadingMore"
          class="py-4 text-center text-[11px] text-muted"
        >
          {{ t('gallery.toolbar.allLoaded') }}
        </p>
      </div>

      <!-- 全部影片（v4.6.19）：不分文件夹的媒体流，按天分段 + 等高行，右侧年份刻度 -->
      <div v-else class="relative h-full min-h-0">
        <div
          ref="cinemaAllEl"
          class="h-full overflow-y-auto px-4 py-4 pr-6 md:px-6 md:py-6 md:pr-9"
          data-testid="cinema-videos-all"
          @scroll.passive="onCinemaScroll"
        >
          <div class="mb-3 flex items-center justify-between">
            <h1 class="text-xl font-bold text-ink md:text-2xl">{{ t('gallery.view.allVideos') }}</h1>
            <span class="hidden text-sm text-muted md:block">
              {{ t('gallery.cinema.count', { count: videos.length || counts.video }) }}
            </span>
          </div>

          <div v-if="videos.length === 0" class="grid h-full place-items-center text-center">
            <div>
              <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
                <AppIcon name="video" :size="22" />
              </span>
              <p class="text-sm text-ink">{{ emptyLabel }}</p>
            </div>
          </div>

          <template v-else>
            <section
              v-for="block in cinemaRows"
              :key="block.group.key"
              :ref="(el) => setCinemaGroupEl(block.group.key, el)"
              class="pb-1.5"
              :data-day="block.group.key"
            >
              <h2
                v-if="block.group.label"
                class="sticky top-0 z-10 flex items-baseline gap-2 bg-canvas/85 pt-2.5 pb-1.5 text-[13px] font-semibold text-ink backdrop-blur md:text-sm"
              >
                {{ block.group.label }}
                <span class="text-[11px] font-normal text-muted">
                  {{ t('gallery.cinema.albumItems', { count: block.group.items.length }) }}
                </span>
              </h2>
              <div class="flex flex-col gap-[3px]">
                <div v-for="(row, rowIndex) in block.rows" :key="rowIndex" class="flex gap-[3px]">
                  <div
                    v-for="cell in row.cells"
                    :key="cell.item.path"
                    class="shrink-0"
                    :data-flip-key="cell.item.path"
                    :style="{ width: `${cell.width}px` }"
                  >
                    <VideoCard
                      :video="cell.item"
                      :favorite="isFavorite(cell.item.path)"
                      :resume-at="resumeAt(cell.item.path)"
                      @play="onCinemaPlay(cell.item)"
                      @menu="openMediaMenu($event, cell.item, 'cinema')"
                      @favorite="toggleFavorite(cell.item)"
                      @touchstart.passive="press.start($event, { item: cell.item, context: 'cinema' })"
                      @touchmove.passive="press.move"
                      @touchend="press.cancel"
                      @touchcancel="press.cancel"
                    />
                  </div>
                </div>
              </div>
            </section>
          </template>
          <div v-if="loadingMore" class="flex items-center justify-center gap-2 py-4 text-xs text-muted">
            <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
            {{ t('gallery.toolbar.loadingMore') }}
          </div>
          <div v-if="hasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
          <p
            v-else-if="videos.length > 0 && !loadingMore"
            class="py-4 text-center text-[11px] text-muted"
          >
            {{ t('gallery.toolbar.allLoaded') }}
          </p>
        </div>

        <!-- 虚拟时间尺：与照片库同一套（影视「全部影片」固定按天分组） -->
        <aside
          v-if="cinemaRailSegments.length > 0"
          class="absolute inset-y-0 right-0.5 z-20"
          data-testid="cinema-years"
        >
          <div
            :ref="setCinemaRailTrack"
            class="relative h-full w-5 cursor-row-resize touch-none select-none outline-none transition-opacity duration-300 focus-visible:ring-1 focus-visible:ring-accent/50 md:w-11"
            :class="cinemaRailVisible ? 'opacity-100' : 'pointer-events-none opacity-0'"
            role="slider"
            tabindex="0"
            aria-label="影片时间线"
            :aria-valuemin="1"
            :aria-valuemax="cinemaRailSegments.length"
            :aria-valuenow="cinemaRailIndex >= 0 ? cinemaRailIndex + 1 : undefined"
            :aria-valuetext="cinemaRailActiveTitle"
            @pointerdown="onCinemaRailDown"
            @pointermove="onCinemaRailMove"
            @pointerup="onCinemaRailUp"
            @pointercancel="onCinemaRailUp"
            @pointerleave="onCinemaRailLeave"
            @keydown="onCinemaRailKey"
          >
            <div class="absolute top-[30px] bottom-[10px] right-2 w-px bg-line md:right-4" />
            <template v-for="seg in cinemaRailSegments" :key="seg.key">
              <span
                v-if="seg.showYearLabel"
                class="pointer-events-none absolute right-3.5 hidden -translate-y-full font-mono text-[11px] leading-none text-muted/80 md:block md:right-5"
                :class="cinemaRailActiveYear === seg.year ? 'font-semibold text-accent' : ''"
                :style="{ top: `${seg.railTop + seg.railHeight - 1}px` }"
              >{{ seg.year }}</span>
              <span
                v-if="seg.showDot"
                class="pointer-events-none absolute right-1.5 size-1 -translate-y-1/2 rounded-full bg-line md:right-3"
                :style="{ top: `${seg.railTop + seg.railHeight}px` }"
              />
            </template>
            <div
              class="pointer-events-none absolute right-1 h-0.5 w-6 bg-accent md:right-3"
              :style="{ top: `${cinemaRailIndicatorTop}px` }"
            >
              <span
                v-if="cinemaRailScrolling && !cinemaRailHovering && !cinemaRailDragging"
                class="absolute top-1/2 right-5 -translate-y-1/2 whitespace-nowrap rounded border border-line bg-canvas px-1.5 py-0.5 text-[11px] text-ink"
              >{{ cinemaRailActiveTitle }}</span>
            </div>
            <div
              v-if="(cinemaRailHovering || cinemaRailDragging) && cinemaRailHoverTitle"
              class="pointer-events-none absolute right-5 z-10 -translate-y-1/2 rounded border bg-canvas px-1.5 py-0.5 text-[11px] whitespace-nowrap text-ink"
              :class="cinemaRailDragging ? 'border-b-2 border-b-accent border-line' : 'border-line'"
              :style="{ top: `${cinemaRailHoverY}px` }"
            >{{ cinemaRailHoverTitle }}</div>
          </div>
        </aside>
      </div>
    </div>

    <!-- 音乐库（v4.9.5）：歌曲 / 专辑 / 艺术家 三视图，参照 Navidrome 的主干结构 -->
    <div
      v-else
      class="min-h-0 flex-1 overflow-y-auto pb-24"
      data-testid="music-library"
    >
      <div class="mx-auto max-w-5xl px-4 py-4 md:px-6 md:py-6">
        <!-- 视图切换 + 排序（音乐库的排序按曲目维度，与图片/影视那套分开） -->
        <div class="mb-4 flex flex-wrap items-center gap-2">
          <div
            class="flex items-center gap-0.5 rounded-lg border border-line p-0.5 text-xs"
            data-testid="music-view-switch"
          >
            <button
              :class="[SEG_CLASS, segActive(musicView === 'songs')]"
              :data-music-view="'songs'"
              @click="setMusicView('songs')"
            >
              {{ t('gallery.music.viewSongs') }}
            </button>
            <button
              :class="[SEG_CLASS, segActive(musicView === 'albums')]"
              :data-music-view="'albums'"
              @click="setMusicView('albums')"
            >
              {{ t('gallery.music.viewAlbums') }}
            </button>
            <button
              :class="[SEG_CLASS, segActive(musicView === 'artists')]"
              :data-music-view="'artists'"
              @click="setMusicView('artists')"
            >
              {{ t('gallery.music.viewArtists') }}
            </button>
          </div>
          <!-- 排序只对「歌曲」有意义：专辑墙与艺术家列表都是按名称聚合的，
               放个时间/大小排序在那里只会让人以为它没用 -->
          <SortMenu
            v-if="musicView === 'songs'"
            class="ml-auto"
            :model-value="gridSort"
            :keys="GRID_SORT_KEYS"
            @update:model-value="setGridSort"
          />
        </div>

        <div v-if="audios.length === 0" class="grid h-64 place-items-center text-center">
          <div>
            <span class="mb-3 inline-grid size-12 place-items-center rounded-full bg-elevated text-muted">
              <AppIcon name="audio" :size="22" />
            </span>
            <p class="text-sm text-ink">{{ emptyLabel }}</p>
            <p class="mt-1 text-xs text-muted">{{ t('gallery.music.emptyHint') }}</p>
          </div>
        </div>

        <template v-else>
          <!-- 库头：真实专辑封面 2×2 拼贴 + 统计 + 播放全部 / 随机 -->
          <div class="mb-6 flex flex-col gap-4 md:flex-row md:items-end md:gap-6">
            <div
              v-if="heroCovers.length"
              class="size-20 shrink-0 overflow-hidden rounded-xl sm:size-28 md:size-32"
              data-testid="music-hero-covers"
            >
              <div class="grid size-full grid-cols-2 grid-rows-2 gap-px">
                <img
                  v-for="cover in heroCovers"
                  :key="cover.path"
                  :src="coverUrl(cover.path)"
                  alt=""
                  class="size-full object-cover"
                  @error="markCoverFailed(cover.path)"
                />
              </div>
            </div>
            <div
              v-else
              class="grid size-20 shrink-0 place-items-center rounded-xl bg-gradient-to-br from-indigo-500 to-purple-600 text-white sm:size-28 md:size-32"
            >
              <AppIcon name="audio" :size="40" class="opacity-60" />
            </div>
            <div class="min-w-0">
              <p class="mb-1 text-[11px] font-bold tracking-wide text-muted uppercase">
                {{ t('gallery.music.title') }}
              </p>
              <h1 class="mb-1 text-2xl font-bold text-ink md:text-3xl">
                {{ t('gallery.music.count', { count: counts.audio }) }}
              </h1>
              <p class="mb-3 text-xs text-muted" data-testid="music-stats">{{ musicStats }}</p>
              <div class="flex flex-wrap gap-2">
                <button
                  class="inline-flex items-center rounded-full bg-accent px-5 py-2 text-sm font-medium text-white transition-opacity hover:opacity-90"
                  data-testid="music-play-all"
                  @click="player.play(visibleTracks, 0)"
                >
                  <AppIcon name="playSolid" :size="12" class="mr-2" />
                  {{ t('gallery.music.playAll') }}
                </button>
                <button
                  class="inline-flex items-center rounded-full border border-line px-4 py-2 text-sm text-ink transition-colors hover:border-accent/50"
                  data-testid="music-shuffle"
                  @click="playShuffled"
                >
                  <AppIcon name="shuffle" :size="12" class="mr-2" />
                  {{ t('gallery.music.shuffle') }}
                </button>
              </div>
            </div>
          </div>

          <!-- 从专辑/艺术家点进来的返回条 -->
          <div
            v-if="musicFilter && musicView === 'songs'"
            class="mb-2 flex items-center gap-2 text-xs text-muted"
          >
            <button
              class="inline-flex items-center gap-1 rounded px-1.5 py-1 transition-colors hover:bg-elevated hover:text-ink"
              data-testid="music-filter-back"
              @click="clearMusicFilter"
            >
              <AppIcon name="chevronLeft" :size="12" />
              {{ t('gallery.music.backToAll') }}
            </button>
            <span class="truncate text-ink">{{ musicFilter.value }}</span>
          </div>

          <!-- 歌曲 -->
          <div v-if="musicView === 'songs'" data-testid="music-songs">
            <div class="flex items-center gap-3 px-2 pb-1.5 text-[11px] text-muted">
              <span class="w-6 text-center">#</span>
              <span class="size-10 shrink-0"></span>
              <span class="min-w-0 flex-1">{{ t('gallery.music.columnTitle') }}</span>
              <span class="w-14 shrink-0 text-right">{{ t('gallery.music.columnDuration') }}</span>
              <span class="w-7 shrink-0"></span>
              <span class="hidden w-7 shrink-0 sm:block"></span>
            </div>
            <div class="border-t border-line/60">
              <MusicTrackRow
                v-for="(track, index) in visibleTracks"
                :key="track.path"
                :item="track"
                :index="index"
                :active="player.isCurrent(track.path)"
                :playing="player.state.playing"
                :favorite="isFavorite(track.path)"
                :cover-failed="failedCovers.has(track.path)"
                @play="playTrackAt(track)"
                @menu="openMediaMenu($event, track, 'music')"
                @favorite="toggleFavorite(track)"
                @cover-error="markCoverFailed(track.path)"
              />
            </div>
          </div>

          <!-- 专辑：封面墙，点一张只看这张 -->
          <div
            v-else-if="musicView === 'albums'"
            class="grid grid-cols-2 gap-4 sm:grid-cols-3 md:grid-cols-4 lg:grid-cols-5"
            data-testid="music-albums"
          >
            <button
              v-for="album in musicAlbums"
              :key="album.key"
              type="button"
              class="group min-w-0 text-left"
              :data-album-name="album.name"
              @click="openMusicCollection('album', album.key)"
            >
              <div
                class="relative aspect-square overflow-hidden rounded-xl border border-line bg-elevated"
                :style="{ backgroundColor: placeholderColor(album.key) }"
              >
                <img
                  v-if="album.cover"
                  :src="coverUrl(album.cover.path)"
                  alt=""
                  loading="lazy"
                  class="size-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
                  @error="markCoverFailed(album.cover.path)"
                />
                <span v-else class="absolute inset-0 grid place-items-center text-muted/60">
                  <AppIcon name="audio" :size="26" />
                </span>
                <span
                  class="absolute right-2 bottom-2 grid size-9 place-items-center rounded-full bg-accent text-white opacity-0 transition-opacity group-hover:opacity-100"
                >
                  <AppIcon name="playSolid" :size="14" />
                </span>
              </div>
              <p class="mt-2 truncate text-[13px] font-medium text-ink">{{ album.name }}</p>
              <p class="mt-0.5 truncate text-[11px] text-muted">{{ album.sub }}</p>
            </button>
          </div>

          <!-- 艺术家：圆形头像行，点一位只看这位 -->
          <div v-else class="divide-y divide-line/60" data-testid="music-artists">
            <button
              v-for="artist in musicArtists"
              :key="artist.key"
              type="button"
              class="flex w-full items-center gap-3 px-2 py-2.5 text-left transition-colors hover:bg-elevated/60"
              :data-artist="artist.name"
              @click="openMusicCollection('artist', artist.key)"
            >
              <span
                class="grid size-11 shrink-0 place-items-center overflow-hidden rounded-full bg-elevated text-muted"
              >
                <img
                  v-if="artist.cover"
                  :src="coverUrl(artist.cover.path)"
                  alt=""
                  loading="lazy"
                  class="size-full object-cover"
                  @error="markCoverFailed(artist.cover.path)"
                />
                <AppIcon v-else name="audio" :size="16" />
              </span>
              <span class="min-w-0 flex-1">
                <span class="block truncate text-[13px] text-ink">{{ artist.name }}</span>
                <span class="mt-0.5 block truncate text-[11px] text-muted">{{ artist.sub }}</span>
              </span>
            </button>
          </div>
        </template>
      </div>

      <!-- 触底续接（游标分页）：曲目多到一页放不下时接着取 -->
      <div
        v-if="loadingMore"
        class="flex items-center justify-center gap-2 py-4 text-xs text-muted"
      >
        <span class="size-3 animate-spin rounded-full border-2 border-line border-t-accent" />
        {{ t('gallery.toolbar.loadingMore') }}
      </div>
      <div v-if="hasMore" ref="sentinel" class="h-px w-full" aria-hidden="true" />
      <p
        v-else-if="audios.length > 0 && !loadingMore"
        class="py-4 text-center text-[11px] text-muted"
      >
        {{ t('gallery.toolbar.allLoaded') }}
      </p>
    </div>

    <!-- 全屏查看统一由 App.vue 的全局 MediaLightbox 承担（v4.9.67）；
         这里不再自建播放器遮罩，避免两个库两套翻页 / 关闭 / 工具栏。 -->

    <!-- 全局右键菜单（设计文档 8.4.13：媒体库与文件管理共用同一组件） -->
    <ContextMenu
      :open="!!mediaMenu"
      :x="mediaMenu?.x ?? 0"
      :y="mediaMenu?.y ?? 0"
      :items="mediaMenuItems"
      :title="mediaMenu?.item.name"
      @select="onMediaMenuSelect"
      @close="mediaMenu = null"
    />

    <!-- 文件夹右键菜单：相册 / 影视文件夹 / 音乐分区标题（同一个 ContextMenu 组件） -->
    <ContextMenu
      :open="!!folderMenu"
      :x="folderMenu?.x ?? 0"
      :y="folderMenu?.y ?? 0"
      :items="folderMenuItems"
      :title="folderMenu ? folderMenu.album.name : undefined"
      @select="onFolderMenuSelect"
      @close="folderMenu = null"
    />

    <!-- 变更弹窗（重命名 / 移动复制 / 删除 / 属性）：与文件管理共用同一个实现 -->
    <FileOpsDialogs
      ref="ops"
      :start-dir="opsStartDir"
      :roots="mounts"
      @done="onOpsDone"
      @toast="showToast"
    />

    <!-- 轻提示（坏文件 / 不支持格式） -->
    <Transition name="fade">
      <div
        v-if="toast"
        class="pointer-events-none fixed bottom-20 left-1/2 z-[60] -translate-x-1/2 rounded-full border border-line bg-panel px-4 py-2 text-xs text-ink shadow-lg"
      >
        {{ toast }}
      </div>
    </Transition>
  </section>
</template>
