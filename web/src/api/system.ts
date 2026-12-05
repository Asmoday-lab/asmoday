/** 系统状态 API（设计文档 6.2）：外部媒体工具探测 / 测试连通性 */

import { ApiError, readApiError } from '../lib/errors'

export type ToolStatus = 'ok' | 'missing' | 'invalid'

/** 路径来源，与后端 `core::ffmpeg::FfmpegSource` 一一对应 */
export type FfmpegSource = 'config' | 'env' | 'path' | 'none'

/** 一个外部媒体工具：ffmpeg 或 ffmpegthumbnailer */
export interface MediaToolInfo {
  status: ToolStatus
  kind: 'ffmpeg' | 'thumbnailer' | null
  version: string | null
  path: string | null
  source: FfmpegSource
  /** 该构建是否带 libwebp 编码器（只对 ffmpeg 有意义） */
  webp_support: boolean
}

/** 设置页只看这一个：封面走谁、FFmpeg 能不能用、填进去的路径是什么工具 */
export interface MediaToolsInfo {
  explicit: MediaToolInfo | null
  cover: MediaToolInfo | null
  ffmpeg: MediaToolInfo
}

/** 预生成进度（v4.9.11）：与「重建」共用同一份结构 */
export interface PreheatStatus {
  is_running: boolean
  total: number
  completed: number
  /** 其中真解码出新图的条数；缓存命中只算 completed（v4.9.16） */
  generated: number
  failed: number
}

export const systemApi = {
  /** 一次拿全：填的路径是什么工具、封面实际用谁、FFmpeg 是否可用 */
  async mediaTools(): Promise<MediaToolsInfo> {
    const res = await fetch('/api/system/media-tools')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as MediaToolsInfo
  },

  /** 启动预生成：把最近 N 天的图片提前渲好（幂等，已生成的会跳过） */
  async preheatStart(): Promise<void> {
    const res = await fetch('/api/system/preheat-thumbnails', { method: 'POST' })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
  },

  /** 预生成进度 */
  async preheatStatus(): Promise<PreheatStatus> {
    const res = await fetch('/api/system/preheat-thumbnails/status')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as PreheatStatus
  },

  /** 请求停止（正在跑的那张会跑完） */
  async preheatStop(): Promise<void> {
    const res = await fetch('/api/system/preheat-thumbnails/stop', { method: 'POST' })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
  },

  /** 只测指定路径（不回落）；留空等价于探测当前生效的那个 */
  async testMediaTool(path: string): Promise<MediaToolInfo> {
    const res = await fetch('/api/system/test-media-tool', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as MediaToolInfo
  },
}
