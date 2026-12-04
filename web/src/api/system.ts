/** 系统状态 API（设计文档 6.2）：FFmpeg 探测 / 测试连通性 */

import { ApiError, readApiError } from '../lib/errors'

export type FfmpegStatus = 'ok' | 'missing'

/** 路径来源，与后端 `core::ffmpeg::FfmpegSource` 一一对应 */
export type FfmpegSource = 'config' | 'env' | 'path' | 'none'

export interface FfmpegInfo {
  status: FfmpegStatus
  version: string | null
  path: string | null
  source: FfmpegSource
  /** 该构建是否带 libwebp 编码器（决定缩略图/封面能否输出 WebP） */
  webp_support: boolean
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
  /** 按「设置页 > 环境变量 > PATH」三层优先级探测当前生效的 FFmpeg */
  async ffmpegStatus(): Promise<FfmpegInfo> {
    const res = await fetch('/api/system/ffmpeg-status')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as FfmpegInfo
  },

  /** 探测可选的 ffmpegthumbnailer（找不到不影响使用，会回退 FFmpeg） */
  async thumbnailerStatus(): Promise<FfmpegInfo> {
    const res = await fetch('/api/system/thumbnailer-status')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as FfmpegInfo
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

  /** 只测指定路径；留空则等价于探测当前生效的那个 */
  async testFfmpeg(path: string): Promise<FfmpegInfo> {
    const res = await fetch('/api/system/test-ffmpeg', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as FfmpegInfo
  },

  /** 只测 ffmpegthumbnailer 路径；留空等价于探测当前生效的那个 */
  async testThumbnailer(path: string): Promise<FfmpegInfo> {
    const res = await fetch('/api/system/test-thumbnailer', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ path }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    return (await res.json()) as FfmpegInfo
  },
}
