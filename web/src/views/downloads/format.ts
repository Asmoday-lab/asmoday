/**
 * 下载页的格式化与比对工具：字节/速度显示、任务名与路径、Tracker 文本归一化。
 */
import type { DownloadTask } from '../../api/downloads'

/** 目录草稿的比对键：挂载点 id + 子路径（顺序也算改动，用户可能是故意排的） */
export function rootPairs(list: { mount_id: string; rel: string }[]): string {
  return list.map((root) => `${root.mount_id}\u0000${root.rel}`).join('\u0001')
}

/** Tracker 比对键：换行 / 逗号混写先归一，再比对（粘贴格式不同不算改动） */
export function trackerLines(value: string | string[]): string {
  const lines = Array.isArray(value) ? value : value.split(/[\r\n,]+/)
  return lines
    .map((line) => line.trim())
    .filter(Boolean)
    .join('\n')
}

export function formatBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let size = value
  let unit = 0
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024
    unit += 1
  }
  return `${size >= 100 || unit === 0 ? Math.round(size) : size.toFixed(1)} ${units[unit]}`
}

export const formatSpeed = (value: number) => `${formatBytes(value)}/s`

export function taskName(task: DownloadTask): string {
  if (task.name) return task.name
  const fromBt = task.bittorrent?.info?.name
  if (fromBt) return fromBt
  // magnet 还没拿到元信息：用 GID 前 8 位，别显示「未知任务」这种没法区分的东西
  return task.gid.slice(0, 8)
}

export function percent(task: DownloadTask): number {
  if (task.status === 'complete') return 100
  const total = task.totalLength
  if (!total) return 0
  return Math.min(100, Math.floor((task.completedLength / total) * 100))
}

export function taskPath(task: DownloadTask): string {
  return task.files?.[0]?.path || task.dir
}

/** 缓存时间（Unix 秒）按浏览器本地时间展示；非法值原样兜底 */
export function formatSince(unixSeconds: number): string {
  const date = new Date(unixSeconds * 1000)
  return Number.isNaN(date.getTime()) ? String(unixSeconds) : date.toLocaleString()
}
