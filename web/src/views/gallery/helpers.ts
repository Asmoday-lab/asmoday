/**
 * 媒体画廊视图的纯辅助函数：按天分组、音乐合集聚合、排序偏好与相册时间范围。
 */
import type { Album, MediaItem, SortValue } from '../../api/media'

export interface MusicCollection {
  key: string
  name: string
  sub: string
  cover: MediaItem | null
  tracks: MediaItem[]
}

/** 按某个字段把曲目聚成「一张卡」（专辑 / 艺术家共用） */
export function collectBy(
  audios: MediaItem[],
  locale: string,
  field: (item: MediaItem) => string,
  sub: (tracks: MediaItem[]) => string,
): MusicCollection[] {
  const map = new Map<string, MediaItem[]>()
  for (const track of audios) {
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
    .sort((a, b) => a.name.localeCompare(b.name, locale))
}

export interface MediaGroup {
  key: string
  label: string
  /** 分组所属年份（按时间分组才有），右侧年份刻度尺用 */
  year: number | null
  items: MediaItem[]
}

/** 元信息不可用时的宽高比占位：图片按 4:3、视频按 16:9，排出来不会太离谱 */
export function tileRatio(item: MediaItem): number {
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
export function groupByDay(
  list: MediaItem[],
  locale: string,
  labelFor: (date: Date | null, weekday: string) => string,
): MediaGroup[] {
  const groups = new Map<string, MediaGroup>()
  const weekday = new Intl.DateTimeFormat(locale, { weekday: 'short' })
  for (const item of list) {
    const date = item.modified ? new Date(item.modified * 1000) : null
    const key = date
      ? `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`
      : 'unknown'
    let group = groups.get(key)
    if (!group) {
      group = {
        key,
        label: labelFor(date, date ? weekday.format(date) : ''),
        year: date ? date.getFullYear() : null,
        items: [],
      }
      groups.set(key, group)
    }
    group.items.push(item)
  }
  return [...groups.values()]
}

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
export function readSort(storageKey: string, legacyKey: string, fallback: SortValue): SortValue {
  const raw = localStorage.getItem(storageKey) ?? (legacyKey ? localStorage.getItem(legacyKey) : null)
  if (raw === 'path') return 'name_asc'
  if (raw === 'mtime') return 'mtime_desc'
  return raw && ALL_SORTS.has(raw) ? (raw as SortValue) : fallback
}

/** 行高：窄屏矮一点一屏能多放两行，宽屏拉高让单张更有存在感 */
export function targetRowHeight(width: number): number {
  if (width < 640) return 132
  if (width < 1100) return 168
  return 196
}

/**
 * 相册时间范围（v4.6.23，Immich 口径）：`2002/1 – 2012/6`，同一个月只写一次。
 * 时间戳缺失（0）就整段省略，退回只显示条目数。
 */
export function albumRange(album: Album): string {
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
