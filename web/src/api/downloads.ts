/**
 * 下载页 API（v4.9.31，设计文档 3.10）。
 *
 * 走 Cookie 会话的 `/api/downloads*`；`/jsonrpc` 那条 aria2 通道仍是给外部
 * 客户端用的，浏览器不碰（密钥不进前端存储）。
 */
import { readApiError } from '../lib/errors'

/** aria2 `tellStatus` 的任务形状（后端直出，字段名保持一致，缺数据填 0/空） */
export interface TaskFile {
  index: number
  path: string
  length: number
  completedLength: number
  selected: boolean
}

export interface DownloadTask {
  gid: string
  /** 列表展示名：BT 用种子名，HTTP 用落盘文件名（magnet 解析前为空） */
  name: string
  kind: 'http' | 'bt'
  status: 'active' | 'waiting' | 'paused' | 'error' | 'complete' | 'removed'
  totalLength: number
  completedLength: number
  uploadLength: number
  downloadSpeed: number
  uploadSpeed: number
  connections: number
  errorCode: number
  errorMessage: string
  dir: string
  files: TaskFile[]
  seeder?: boolean
  numPieces?: number
  pieceLength?: number
  bittorrent?: { info?: { name?: string } }
}

export interface RemoveResult {
  gid: string
  /** 实际删掉的文件数（含 `.aria2` 控制文件）；没勾选时为 0 */
  deletedFiles?: number
  /** 删不掉 / 不敢删的路径，交给页面提示 */
  failedFiles?: string[]
}

export interface GlobalStat {
  downloadSpeed: number
  uploadSpeed: number
  numActive: number
  numWaiting: number
  numStopped: number
  numStoppedTotal: number
}

export interface Snapshot {
  enabled: boolean
  bt: boolean
  global?: GlobalStat
  tasks?: {
    active: DownloadTask[]
    waiting: DownloadTask[]
    stopped: DownloadTask[]
  }
}

/** 允许的保存目录：挂载点 + 子路径（v4.9.37） */
export interface EngineRoot {
  mount_id: string
  mount_name: string
  rel: string
  /** 页面显示用：`电影 / downloads`（根目录只有名字），不含绝对路径 */
  label: string
  /** 绝对路径：只用来填新建下载的 `dir`，不渲染 */
  path: string
  online: boolean
}

/** Tracker 订阅源状态（内置源：默认不启用、不联网） */
export interface TrackerSourceState {
  id: string
  name: string
  enabled: boolean
  /** 上次成功抓取的条数（无缓存为 0） */
  count: number
  /** 上次成功抓取的时间（Unix 秒）；null 表示从未成功 */
  fetched_at: number | null
  /** 最近一次更新失败原因；成功后清空 */
  error: string | null
}

/** Tracker 订阅配置 + 各源缓存视图 */
export interface TrackerSyncInfo {
  /** 内置源 + 末尾固定一条 id=custom 的自定义源状态 */
  sources: TrackerSourceState[]
  /** 自定义订阅地址（单 URL，空串表示未配置） */
  custom_url: string
  auto_update: boolean
  interval_hours: number
  /** 最近一次更新尝试时间（Unix 秒） */
  last_check: number | null
  manual_count: number
  effective_count: number
}

export interface TrackerPayload {
  status: string
  /** 生效列表：手动列表 + 已启用订阅源去重合并 */
  trackers: string[]
  /** 手动列表（文本框里保存的那份） */
  tracker_manual: string[]
  tracker_sync: TrackerSyncInfo
}

export interface TrackerUpdateResult extends TrackerPayload {
  updated: string[]
  failed: { id: string; message: string }[]
}

export interface EngineInfo {
  enabled: boolean
  bt: boolean
  /** 入站 peer 端口；未监听为 null（只在出站模式下） */
  bt_port: number | null
  /** 最近一次 BT 会话启动/重建失败原因 */
  bt_error: string | null
  /** 仍需要重启进程才生效的参数键 */
  restart_required: string[]
  segments: number
  max_concurrent: number
  roots: EngineRoot[]
  /** 生效 Tracker 列表：追加到新任务 announce 列表（aria2 bt-tracker 语义） */
  trackers: string[]
  /** 手动列表；订阅源结果与它合并后才成为 trackers */
  tracker_manual: string[]
  tracker_sync: TrackerSyncInfo
  rpc_path: string
  /** 仅管理端返回：给用户填 AriaNg */
  rpc_secret: string
}

async function request<T>(input: string, init?: RequestInit): Promise<T> {
  const res = await fetch(input, init)
  if (!res.ok) throw new Error(await readApiError(res))
  return (await res.json()) as T
}

export const downloadsApi = {
  snapshot: () => request<Snapshot>('/api/downloads'),

  engine: () => request<EngineInfo>('/api/downloads/engine'),

  /** 刷新 RPC 密钥：写库 + 换内存，旧密钥下一次请求即 401（v4.9.36） */
  rotateSecret: () =>
    request<{ status: string; rpc_secret: string }>('/api/downloads/secret', { method: 'POST' }),

  /**
   * 保存「允许的保存目录」：挂载点子路径，写库 + 热替换，立即生效（v4.9.37）。
   * 返回解析后的完整条目（含掉线标记与逐条 warning）。
   */
  setRoots: (roots: { mount_id: string; rel: string }[]) =>
    request<{ status: string; roots: EngineRoot[]; warnings: string[] }>('/api/downloads/roots', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ roots }),
    }),

  /**
   * 保存手动 BT Tracker 列表：写库 + 重算生效列表（手动 + 订阅合并），
   * **对新任务立即生效**。`rejected` 是被丢弃的条目（scheme 不合法 / 超上限）。
   */
  setTrackers: (trackers: string[]) =>
    request<TrackerPayload & { rejected: string[] }>('/api/downloads/trackers', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ trackers }),
    }),

  /** 保存订阅源开关 / 自动更新 / 间隔；只改配置，不触发联网 */
  setTrackerSync: (payload: {
    enabled: string[]
    auto_update: boolean
    interval_hours: number
    /** 省略表示不改；空串表示清除自定义订阅地址 */
    custom_url?: string
  }) =>
    request<TrackerPayload>('/api/downloads/tracker-sync', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }),

  /** 立即抓取所有已启用的订阅源并合并进生效列表 */
  updateTrackers: () =>
    request<TrackerUpdateResult>('/api/downloads/tracker-sync/update', { method: 'POST' }),

  addUri: (payload: { uri: string; dir?: string }) =>
    request<{ gid: string }>('/api/downloads', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    }),

  /** `.torrent` 走 base64 JSON：省掉 multipart，与 RPC 的 addTorrent 同一入口 */
  addTorrent: async (file: File, dir?: string) =>
    request<{ gid: string }>('/api/downloads/torrents', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ torrent: await fileToBase64(file), dir }),
    }),

  pause: (gid: string) =>
    request<{ gid: string }>(`/api/downloads/${encodeURIComponent(gid)}/pause`, { method: 'POST' }),

  unpause: (gid: string) =>
    request<{ gid: string }>(`/api/downloads/${encodeURIComponent(gid)}/unpause`, {
      method: 'POST',
    }),

  /**
   * 移除任务；`deleteFiles` 为真时连带删掉任务写出来的文件（v4.9.66）。
   * 后端只删仍在保存目录白名单内的普通文件，删不掉的会列在 `failedFiles`。
   */
  remove: (gid: string, deleteFiles = false) =>
    request<RemoveResult>(
      `/api/downloads/${encodeURIComponent(gid)}${deleteFiles ? '?delete_files=1' : ''}`,
      { method: 'DELETE' },
    ),

  purge: () => request<{ removed: number }>('/api/downloads/stopped', { method: 'DELETE' }),
}

/**
 * File → base64（去掉 `data:...;base64,` 前缀）。
 *
 * 用 FileReader 而不是 `arrayBuffer()` + 手写编码：后者要自己处理 3 字节分组，
 * 种子文件虽然不大，但没必要为它多写一段容易越界的代码。
 */
function fileToBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(new Error('读取种子文件失败'))
    reader.onload = () => {
      const result = String(reader.result ?? '')
      const comma = result.indexOf(',')
      resolve(comma >= 0 ? result.slice(comma + 1) : result)
    }
    reader.readAsDataURL(file)
  })
}
