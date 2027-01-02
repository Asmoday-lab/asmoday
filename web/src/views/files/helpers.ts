/**
 * 文件管理视图的纯辅助函数：条目展示、路径/路由映射、排序偏好与搜索命中转换。
 *
 * 与组件状态解耦，便于单测与跨视图复用；视图内只保留响应式状态与副作用。
 */
import type { EntryInfo, MountPoint, SearchHit } from '../../api/files'
import type { IconName } from '../../components/common/icons'

/** 可解压的压缩包：与后端 archive_extract 支持的扩展名一致 */
const EXTRACT_NAME_RE = /\.(zip|tar\.gz|tgz|tar)$/i

export function canExtractEntry(entry: EntryInfo): boolean {
  return !isFolderEntry(entry) && EXTRACT_NAME_RE.test(entry.name)
}

/** 挂载点 + 绝对路径 → 路由目标（`/files/:mountId/<相对段>`） */
export function routeFor(mount: MountPoint, path: string) {
  const base = mount.path.replace(/\\/g, '/').replace(/\/+$/, '')
  const normalized = path.replace(/\\/g, '/')
  const rest = base && normalized.toLowerCase().startsWith(base.toLowerCase())
    ? normalized.slice(base.length)
    : ''
  const segments = rest.split('/').filter(Boolean)
  return { name: 'files-mount' as const, params: { mountId: mount.id, pathMatch: segments } }
}

/** 路由参数 → 绝对路径（vue-router 已对 params 解码，这里不做二次解码） */
export function pathFromRoute(mount: MountPoint, raw: unknown): string {
  const segments = Array.isArray(raw) ? raw.map(String) : raw ? [String(raw)] : []
  const base = mount.path.replace(/\\/g, '/').replace(/\/+$/, '')
  return segments.length ? `${base}/${segments.filter(Boolean).join('/')}` : mount.path
}

// ---------------- 排序（设计文档 v2.7.0 3.2.1 / 8.4.5） ----------------
export type SortKey = 'name' | 'mtime' | 'size'
export type SortDir = 'asc' | 'desc'
export const SORT_OPTIONS: { key: SortKey }[] = [{ key: 'name' }, { key: 'mtime' }, { key: 'size' }]

/** 排序偏好持久化到 localStorage，刷新后保持 */
export function loadSortPref(): { key: SortKey; dir: SortDir } {
  try {
    const raw = JSON.parse(localStorage.getItem('asmoday.files.sort') ?? '{}') as {
      key?: string
      dir?: string
    }
    if (
      SORT_OPTIONS.some((option) => option.key === raw.key) &&
      (raw.dir === 'asc' || raw.dir === 'desc')
    ) {
      return { key: raw.key as SortKey, dir: raw.dir }
    }
  } catch {
    // 损坏的本地值直接回落默认
  }
  return { key: 'name', dir: 'asc' }
}

export function menuPlacement(
  trigger: HTMLElement | null,
  width: number,
  items: number,
): Record<string, string> {
  const rect = trigger?.getBoundingClientRect()
  if (!rect) return {}
  const maxLeft = Math.max(8, window.innerWidth - width - 8)
  const left = Math.min(Math.max(8, rect.right - width), maxLeft)
  const estimated = 12 + items * 36
  const below = rect.bottom + 4
  const top =
    below + estimated > window.innerHeight ? Math.max(8, rect.top - 4 - estimated) : below
  return { left: `${Math.round(left)}px`, top: `${Math.round(top)}px`, width: `${width}px` }
}

export function toSearchEntry(hit: SearchHit): EntryInfo {
  return {
    name: hit.name,
    path: hit.path,
    rel: hit.rel,
    is_dir: hit.is_dir,
    size: hit.size,
    modified: null,
    kind: hit.kind,
    ext: hit.ext,
    editable: hit.editable,
  }
}

/** 搜索结果里这条命中的所在目录（相对搜索根；根下条目返回空串） */
export function searchParent(entry: EntryInfo): string {
  const rel = entry.rel ?? ''
  const index = rel.lastIndexOf('/')
  return index < 0 ? '' : rel.slice(0, index)
}

/** 断链：后端无法跟随解析（目标不存在或逃出挂载点），target_is_dir 缺省/null */
export function linkBroken(entry: EntryInfo): boolean {
  return Boolean(entry.is_symlink) && entry.target_is_dir == null
}

/** 软链接指向目录：按目录渲染（可进入），图标叠快捷方式箭头 */
export function linkToDir(entry: EntryInfo): boolean {
  return Boolean(entry.is_symlink) && entry.target_is_dir === true
}

/**
 * 目录语义：真实目录，或目标解析为目录的软链接。
 *
 * lstat 下软链接自身的 `is_dir` 永远是 false，目标类型只在 `target_is_dir`；
 * 分组、大小占位、缩略图与菜单都必须按目标类型判断，否则 Nas 这类
 * 目录链接会掉进「文件」区块并显示 0 B（FileBrowser 同口径：跟随目标）。
 */
export function isFolderEntry(entry: EntryInfo): boolean {
  return entry.is_dir || linkToDir(entry)
}

/** FileBrowser 参考：按扩展名 / 类型区分图标，文件夹用实心图标并跟随项目主色 accent */
const FONT_EXTS = new Set(['ttf', 'otf', 'ttc', 'woff', 'woff2', 'eot'])
const SHELL_EXTS = new Set(['sh', 'bash', 'zsh', 'fish', 'ksh', 'csh', 'bat', 'cmd', 'ps1'])
const CODE_EXTS = new Set([
  'js', 'mjs', 'cjs', 'ts', 'tsx', 'jsx', 'vue', 'svelte',
  'py', 'go', 'rs', 'c', 'h', 'cc', 'cpp', 'hpp', 'java', 'kt', 'kts',
  'rb', 'php', 'lua', 'pl', 'sql', 'css', 'scss', 'less', 'html', 'htm',
  'json', 'yaml', 'yml', 'toml', 'xml',
])
const DOC_EXTS = new Set([
  'txt', 'md', 'markdown', 'rst', 'log', 'properties', 'conf', 'cfg', 'ini', 'env', 'csv', 'tsv',
])

export function extensionOf(name: string): string {
  const dot = name.lastIndexOf('.')
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : ''
}

export function iconFor(entry: EntryInfo): IconName {
  // 软链接指向目录时也按文件夹渲染，箭头角标在模板里叠
  if (isFolderEntry(entry)) return 'folder'

  const ext = extensionOf(entry.name)
  if (ext === '') return 'fileSolid'
  if (FONT_EXTS.has(ext)) return 'fontSolid'
  if (SHELL_EXTS.has(ext)) return 'terminalSolid'
  if (CODE_EXTS.has(ext)) return 'codeSolid'
  if (DOC_EXTS.has(ext)) return 'textSolid'

  switch (entry.kind) {
    case 'image':
      return 'imageSolid'
    case 'video':
      return 'videoSolid'
    case 'audio':
      return 'audioSolid'
    case 'archive':
      return 'archiveSolid'
    case 'text':
      return 'textSolid'
    default:
      return 'fileSolid'
  }
}

/** 文件夹走实心主色（accent），文件图标保持中性色；断链整体降透明度 */
export function toneFor(entry: EntryInfo) {
  if (linkBroken(entry)) return 'text-muted'
  if (isFolderEntry(entry)) return 'text-accent'
  return 'text-muted'
}
