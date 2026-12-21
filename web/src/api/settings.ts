/**
 * 运行时设置 API（数据库权威）。
 *
 * 与 `[media]` 里只做一次性种子的旧字段不同，这里读写的是 SQLite `settings`
 * 表里的当前值（启动时导入一次后配置字段不再生效），保存即热换内存状态。
 */
import { ApiError, readApiError } from '../lib/errors'

export interface UploadSettings {
  /** 分片大小（MiB）；0 = 关闭分块，整包 PUT */
  chunk_size_mb: number
  /** 分片失败自动重试次数；0 = 不重试 */
  retry_count: number
}

async function getJson<T>(url: string): Promise<T> {
  const res = await fetch(url, { headers: { Accept: 'application/json' } })
  if (!res.ok) throw new ApiError(res.status, await readApiError(res))
  return (await res.json()) as T
}

export const settingsApi = {
  upload: () => getJson<UploadSettings>('/api/settings/upload'),

  async saveUpload(value: UploadSettings): Promise<UploadSettings> {
    const res = await fetch('/api/settings/upload', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      body: JSON.stringify(value),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    const data = (await res.json()) as UploadSettings
    return { chunk_size_mb: data.chunk_size_mb, retry_count: data.retry_count }
  },
}
