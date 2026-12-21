/**
 * 文件管理 API 客户端。所有路径一律使用后端返回的 POSIX 风格绝对路径。
 *
 * 变更类接口（设计文档 6.2）统一返回逐项结果 + summary，前端按 `summary` 汇总，
 * 按 `error_code` 逐项翻译，绝不把后端的英文 message 直接甩给用户。
 */
import { ApiError, messageFromBody, readApiError } from '../lib/errors'
import type { ApiErrorBody } from '../lib/errors'
import { withBase } from '../lib/base'

export { ApiError }

export type FileKind = 'dir' | 'image' | 'video' | 'audio' | 'text' | 'archive' | 'other'

/** 挂载点（`GET /api/files/mounts`，设计文档 6.1） */
export interface MountPoint {
  id: string
  name: string
  path: string
  readonly: boolean
  online: boolean
  implicit: boolean
}

/** 兼容旧接口形状（roots） */
export interface RootEntry {
  name: string
  path: string
  exists: boolean
  implicit: boolean
}

export interface RootsResponse {
  roots: RootEntry[]
  implicit: boolean
  default: string | null
}

export interface EntryInfo {
  name: string
  path: string
  is_dir: boolean
  is_symlink?: boolean
  /** 软链接目标的原始写法（悬停展示）；仅软链接条目返回 */
  symlink_target?: string
  /** 跟随后目标是否目录；缺省/null = 断链或逃出挂载点（前端标记断链） */
  target_is_dir?: boolean | null
  size: number
  modified: number | null
  kind: FileKind
  ext: string
  editable: boolean
  /** 单条 stat 失败（权限 / 断链），前端显示占位而不是整页报错 */
  stat_error?: boolean
  /**
   * 搜索命中的相对路径（相对搜索根，POSIX）。
   * 只有搜索结果带这个字段 —— 目录列表里条目的位置由当前目录决定，
   * 而搜索结果可能来自任意子目录，不标出来用户不知道它藏在哪。
   */
  rel?: string
}

export interface Listing {
  path: string
  parent: string | null
  page: number
  page_size: number
  total: number
  has_more: boolean
  /** 下一页游标（设计文档 3.2.4：固定排序 + 游标分页） */
  next_cursor?: string
  /** 所在挂载点只读：全部变更入口置灰 */
  readonly?: boolean
  entries: EntryInfo[]
}

/** 覆盖策略：后端不接受 ask，由弹窗在客户端解析成具体值 */
export type OnConflict = 'overwrite' | 'rename' | 'skip'

/** 一条搜索命中（设计文档 4.6） */
export interface SearchHit {
  name: string
  path: string
  /** 相对搜索根的 POSIX 路径：告诉用户这条命中的在哪个子目录 */
  rel: string
  is_dir: boolean
  size: number
  kind: FileKind
  ext: string
  editable: boolean
}

/**
 * 一页搜索结果。
 *
 * `has_more` 为真时把 `next_cursor` 原样带回来继续搜 —— 结果没有条数上限，
 * 只有「一页多少条」。`scanned` 是本页实际扫过的条目数（结果是它的子集），
 * 关键词极窄时用户能看出「还在往里翻」而不是「没有」。
 */
export interface SearchPage {
  items: SearchHit[]
  scanned: number
  has_more: boolean
  next_cursor: string | null
  recursive: boolean
}

export interface ItemResult {
  path: string
  source?: string
  ok: boolean
  new_path?: string
  error_code?: string
  message?: string
  skipped?: boolean
}

export interface BatchResponse {
  results: ItemResult[]
  summary: { ok: number; failed: number; skipped: number }
}

/** 解压结果（zip / tar / tar.gz） */
export interface ExtractResponse {
  ok: boolean
  /** 实际落盘目录 */
  dest: string
  files: number
  dirs: number
  skipped: number
  bytes: number
}

export interface FileStat {
  path: string
  name: string
  is_dir: boolean
  is_symlink: boolean
  symlink_target: string | null
  size: number
  mtime: number | null
  mime: string
  real_path: string | null
  readonly: boolean
  /** 媒体专属（v2.9）：图片/视频的像素尺寸，拿不到为 null（前端隐藏整行） */
  width: number | null
  height: number | null
  /** 以下三项 Windows 下拿不到，后端回 null，前端直接隐藏行而不是画「—」 */
  mode: number | null
  inode: number | null
  owner: string | null
}

/** 编辑器支持的字符编码（设计文档 3.2.2.1） */
export type TextEncoding = 'utf-8' | 'gbk' | 'utf-16le' | 'utf-16be'

/** 换行符风格：lf = Linux/macOS，crlf = Windows */
export type EolType = 'lf' | 'crlf'

/** `GET /api/files/text` 的返回：正文 + 编码/换行/BOM 元信息 */
export interface EditorFile {
  path: string
  name: string
  /** 换行符已由后端统一成 `\n`，保存时按 eol_type 还原 */
  content: string
  encoding: TextEncoding
  encoding_label: string
  eol_type: EolType
  eol_label: string
  has_bom: boolean
  /** 原文同时存在 LF 与 CRLF（保存后统一成 eol_type） */
  mixed_eol: boolean
  /**
   * 原文含无法按 UTF-8 / GBK 严格解码的字节：正文里每个无法解码的原始字节
   * 对应一个 U+F00XX 占位字符（前端显示为 `\xNN` 标签），保存时后端原样还原。
   */
  lossy: boolean
  size: number
  readonly: boolean
}

export interface SaveTextOptions {
  encoding?: TextEncoding
  eol?: EolType
  bom?: boolean
}

export interface SaveTextResult {
  status: string
  size: number
  encoding: TextEncoding
  encoding_label: string
  eol_type: EolType
  has_bom: boolean
  /** 保存后文件是否仍含无法解码的原始字节（占位字符未全部删掉） */
  lossy: boolean
}

async function getJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: { Accept: 'application/json', ...(init?.headers ?? {}) },
  })
  if (!res.ok) throw new ApiError(res.status, await readApiError(res))
  return (await res.json()) as T
}

async function postJson<T>(url: string, body: unknown): Promise<T> {
  const res = await fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
    body: JSON.stringify(body),
  })
  if (!res.ok) throw new ApiError(res.status, await readApiError(res))
  return (await res.json()) as T
}

const encodePath = (path: string) => encodeURIComponent(path)

export const filesApi = {
  /** 挂载点清单：每次进入文件管理都要重新拉，禁止缓存（设计文档 3.2.1） */
  mounts: () =>
    getJson<{
      mounts: MountPoint[]
      implicit: boolean
      upload_chunk_size_mb?: number
      /** 分片失败自动重试次数（数据库权威，设置页可改；缺省按 0 处理） */
      upload_retry_count?: number
      /** 挂载点版本号（v4.9.2）：配置热重载后 +1，前端靠它发现「清单换了」 */
      revision?: number
    }>('/api/files/mounts'),

  roots: () => getJson<RootsResponse>('/api/files/roots'),

  /** 当前目录所在文件系统的容量（字节）；口径与 FileBrowser 一致 */
  storage: (path: string) => {
    const params = new URLSearchParams({ path })
    return getJson<{ total: number; used: number; available: number }>(
      `/api/files/storage?${params.toString()}`,
    )
  },

  /**
   * 目录列表（设计文档 3.2.4：游标分页）。
   *
   * 首次打开不传 `cursor`（后端从第一页开始并回 `next_cursor`），
   * 之后一律带上一页的游标——目录内容在翻页途中变化也不会重复或漏项。
   * `page` 只为兼容老链接保留。
   */
  list: (
    path: string,
    page = 1,
    showHidden = false,
    sort = 'name',
    order = 'asc',
    cursor?: string | null,
    signal?: AbortSignal,
  ) => {
    const params = new URLSearchParams({
      path,
      show_hidden: String(showHidden),
      sort,
      order,
    })
    if (cursor) params.set('cursor', cursor)
    else params.set('page', String(page))
    return getJson<Listing>(`/api/files/list?${params.toString()}`, { signal })
  },

  /**
   * 文件名搜索（设计文档 4.6）。`recursive` 打开就是搜整棵子树。
   *
   * 分页靠游标：第一页不带 `cursor`，之后带上一页的 `next_cursor`，
   * 直到 `has_more` 为假。没有结果条数上限，只有单页扫描预算。
   */
  search: (
    q: string,
    path: string | null,
    options: { recursive?: boolean; cursor?: string | null; limit?: number } = {},
    signal?: AbortSignal,
  ) => {
    const params = new URLSearchParams({ q })
    if (path) params.set('path', path)
    if (options.recursive) params.set('recursive', 'true')
    if (options.cursor) params.set('cursor', options.cursor)
    if (options.limit) params.set('limit', String(options.limit))
    return getJson<SearchPage>(`/api/files/search?${params.toString()}`, { signal })
  },

  /** 直接给 <img>/<video> 用（不经过 fetch 补丁，必须自己带部署前缀）；同样走挂载点校验 */
  rawUrl: (path: string, options: { download?: boolean } = {}) =>
    withBase(
      `/api/files/raw?path=${encodePath(path)}${options.download ? '&download=1' : ''}`,
    ),

  /**
   * 打包下载：后端 store 模式流式 zip（不压缩、不落临时文件）。
   *
   * 单个路径走 `path=`（目录按 `<目录名>/…` 打包，与历史行为一致）；
   * 多选走 `paths=`（JSON 数组，逗号/重复 key 在路径里都不安全），
   * 由后端打进同一个 zip —— 逐个触发下载会被浏览器当成「多文件下载」拦掉。
   */
  archiveUrl: (paths: string | string[]) => {
    const list = typeof paths === 'string' ? [paths] : paths
    if (list.length === 1) return withBase(`/api/files/archive?path=${encodePath(list[0])}`)
    return withBase(`/api/files/archive?paths=${encodeURIComponent(JSON.stringify(list))}`)
  },

  async readText(path: string): Promise<string> {
    const res = await fetch(filesApi.rawUrl(path))
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return res.text()
  },

  /**
   * 只读前缀（CSV 大文件截断预览用）：走 HTTP Range，避免把几百 MB 全塞进内存。
   * 服务端返回 200（不支持或忽略 Range）时也按 limit 截断。
   */
  async readTextPrefix(path: string, limit: number): Promise<string> {
    const res = await fetch(filesApi.rawUrl(path), {
      headers: { Range: `bytes=0-${Math.max(0, limit - 1)}` },
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    const buffer = await res.arrayBuffer()
    return new TextDecoder('utf-8', { fatal: false }).decode(buffer.slice(0, limit))
  },

  /**
   * 编辑器加载：带编码 / 换行符 / BOM 元信息（设计文档 3.2.2.1）。
   * 严格 UTF-8 / GBK 都解不干净的非二进制文本按逐字节占位无损打开
   * （`lossy: true`），含 NUL 的二进制仍直接报错（E_ENCODING）。
   */
  readEditorFile: (path: string) => getJson<EditorFile>(`/api/files/text?path=${encodePath(path)}`),

  /**
   * 保存文本。`options` 必须带上读文件时拿到的编码/换行符/BOM，
   * 否则服务端会按磁盘现状推断 —— 任何情况下都不会把 LF 文件强转成 CRLF。
   */
  async saveText(
    path: string,
    content: string,
    options: SaveTextOptions = {},
  ): Promise<SaveTextResult> {
    const params = new URLSearchParams({ path })
    if (options.encoding) params.set('encoding', options.encoding)
    if (options.eol) params.set('eol', options.eol)
    if (options.bom !== undefined) params.set('bom', options.bom ? '1' : '0')
    const res = await fetch(`/api/files/raw?${params.toString()}`, {
      method: 'PUT',
      headers: { 'Content-Type': 'text/plain; charset=utf-8' },
      body: content,
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as SaveTextResult
  },

  // -------------------------------------------------------------------------
  // 变更操作（设计文档 6.2）
  // -------------------------------------------------------------------------

  mkdir: (parent: string, name: string) =>
    postJson<{ ok: boolean; path: string }>('/api/files/mkdir', { path: parent, name }),

  touch: (parent: string, name: string) =>
    postJson<{ ok: boolean; path: string }>('/api/files/touch', { path: parent, name }),

  rename: (path: string, newName: string) =>
    postJson<{ ok: boolean; path: string; new_path: string }>('/api/files/rename', {
      path,
      new_name: newName,
    }),

  move: (paths: string[], destPath: string, onConflict: OnConflict) =>
    postJson<BatchResponse>('/api/files/move', {
      paths,
      dest_path: destPath,
      on_conflict: onConflict,
    }),

  copy: (paths: string[], destPath: string, onConflict: OnConflict) =>
    postJson<BatchResponse>('/api/files/copy', {
      paths,
      dest_path: destPath,
      on_conflict: onConflict,
    }),

  /**
   * 解压压缩包（zip / tar / tar.gz）。
   * `destFolder` 为压缩包所在目录下的子目录名，空串表示直接解压到当前目录。
   */
  extract: (path: string, destFolder: string, onConflict: OnConflict) =>
    postJson<ExtractResponse>('/api/files/extract', {
      path,
      dest_folder: destFolder,
      on_conflict: onConflict,
    }),

  /** 批量删除必须先取一次性令牌（60 秒、用后即删） */
  deleteToken: (paths: string[]) =>
    postJson<{ token: string; expires_in: number }>('/api/files/delete-token', { paths }),

  async remove(paths: string[], confirmName?: string): Promise<BatchResponse> {
    const body: Record<string, unknown> = { paths }
    if (paths.length > 1) {
      body.confirm_token = (await filesApi.deleteToken(paths)).token
    } else if (confirmName) {
      body.confirm_name = confirmName
    }
    return postJson<BatchResponse>('/api/files/delete', body)
  },

  /**
   * 删除前统计：项数 / 总字节 / 是否触达上限（设计文档 3.2.6.5）。
   * 只读接口，不产生任何变更，因此不消耗 delete-token。
   */
  measure: (paths: string[]) =>
    postJson<{ items: number; bytes: number; truncated: boolean }>('/api/files/measure', {
      paths,
    }),

  stat: (path: string) =>
    getJson<FileStat>(`/api/files/stat?path=${encodePath(path)}`),

  hash: (path: string) =>
    postJson<{ path: string; algorithm: string; hash: string; size: number }>(
      '/api/files/hash',
      { path },
    ),
}

/**
 * 一次变更操作的结果汇总：成功/失败/跳过。
 * 失败项带上后端 error_code，由调用方翻译成用户可读文案。
 */
export function summarizeResults(response: BatchResponse) {
  const failed = response.results.filter((item) => !item.ok && !item.skipped)
  return {
    ok: response.summary.ok,
    failed: response.summary.failed,
    skipped: response.summary.skipped,
    firstError: failed[0]?.error_code ?? null,
    failures: failed,
  }
}

// ---------------------------------------------------------------------------
// tus 1.0.0 子集：分块上传与断点续传（设计文档 3.2.3.1）
//
// 偏移的权威在服务端临时文件：任何一次失败后都先 `offset()` 问服务端，
// 从真实落盘进度接着传，绝不信任本地计数。
// ---------------------------------------------------------------------------

export type TusConflict = 'fail' | 'overwrite' | 'rename'

/** 分片上传进度：`loaded` 是当前分片内已发出的字节 */
export type TusChunkProgress = (loaded: number, chunkTotal: number) => void

export const tusApi = {
  /** 建会话：返回相对会话地址（`/api/files/upload/tus/<id>`，放 localStorage 里当续传凭证） */
  async init(
    dir: string,
    name: string,
    size: number,
    conflict: TusConflict = 'fail',
    signal?: AbortSignal,
  ): Promise<string> {
    const res = await fetch(
      `/api/files/upload/tus?dir=${encodePath(dir)}&name=${encodePath(name)}&conflict=${conflict}`,
      { method: 'POST', headers: { 'Upload-Length': String(size) }, signal },
    )
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    const location = res.headers.get('location')
    if (!location) throw new Error('tus: missing Location header')
    return location
  },

  /** 查服务端已收偏移。会话已失效时抛 ApiError(404)，调用方应重新 init */
  async offset(url: string, signal?: AbortSignal): Promise<number> {
    const res = await fetch(url, { method: 'HEAD', signal })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return Number(res.headers.get('upload-offset') ?? '0')
  },

  /** 追加分片（XHR：需要逐片进度、稳定读取状态码与中途取消） */
  patch(
    url: string,
    blob: Blob,
    offset: number,
    onprogress?: TusChunkProgress,
    signal?: AbortSignal,
  ): Promise<void> {
    return new Promise((resolve, reject) => {
      if (signal?.aborted) {
        reject(new DOMException('Upload cancelled', 'AbortError'))
        return
      }
      const xhr = new XMLHttpRequest()
      const onAbort = () => xhr.abort()
      const finish = (callback: () => void) => {
        signal?.removeEventListener('abort', onAbort)
        callback()
      }
      signal?.addEventListener('abort', onAbort, { once: true })
      xhr.open('PATCH', withBase(url))
      xhr.setRequestHeader('Content-Type', 'application/offset+octet-stream')
      xhr.setRequestHeader('Upload-Offset', String(offset))
      xhr.upload.onprogress = (event) => {
        if (event.lengthComputable) onprogress?.(event.loaded, event.total)
      }
      xhr.onload = () => {
        if (xhr.status >= 200 && xhr.status < 300) {
          finish(resolve)
          return
        }
        let message = `HTTP ${xhr.status}`
        try {
          const body = JSON.parse(xhr.responseText) as ApiErrorBody
          message = messageFromBody(body, xhr.status)
        } catch {
          /* 非 JSON */
        }
        // 保留状态码：上传队列按 4xx/5xx 决定要不要自动重试（409 偏移/冲突不重试）
        finish(() => reject(new ApiError(xhr.status, message)))
      }
      xhr.onerror = () => finish(() => reject(new Error('tus: network error')))
      xhr.onabort = () =>
        finish(() => reject(new DOMException('Upload cancelled', 'AbortError')))
      xhr.send(blob)
    })
  },

  /** 取消会话并清理服务端临时文件（尽力而为，失败不抛） */
  async cancel(url: string): Promise<void> {
    await fetch(url, { method: 'DELETE' }).catch(() => {})
  },
}
