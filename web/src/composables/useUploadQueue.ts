import { computed, reactive, ref } from 'vue'
import { i18n } from '../lib/i18n'
import { tusApi } from '../api/files'
import { ApiError, messageFromBody } from '../lib/errors'
import { withBase } from '../lib/base'

export type UploadStatus = 'queued' | 'uploading' | 'done' | 'error' | 'cancelled'

export interface UploadTask {
  id: number
  name: string
  size: number
  loaded: number
  status: UploadStatus
  error?: string
  file?: File
  dir: string
}

export interface UploadStats {
  totalBytes: number
  loadedBytes: number
  percent: number
  /** 排队 + 上传中 */
  pendingCount: number
  /** 正在传输 */
  activeCount: number
  queuedCount: number
  doneCount: number
  failedCount: number
  cancelledCount: number
  /** 平滑后的字节/秒；无传输时为 0 */
  speed: number
  /** 剩余毫秒；算不出为 null */
  etaMs: number | null
}

export interface UploadQueueConfig {
  /** 分块阈值（MiB）；0 = 整包 PUT */
  chunkMb: number
  /** 单个分片/整包失败后的自动重试次数；0 = 不重试（默认 5，上限 20） */
  retryCount: number
}

/**
 * 并发闸：浏览器同源 HTTP/1.1 默认 6 条连接，留 2 条给目录列表等页面请求，
 * 避免大文件上传把界面自己的请求全部堵在连接队列里。
 */
const UPLOAD_CONCURRENCY = 4
const SPEED_INTERVAL_MS = 500
const SPEED_ALPHA = 0.3
const DONE_LINGER_MS = 4000
const CANCELLED_LINGER_MS = 2000
/** 重试退避：首次立即重试，之后 1s 起翻倍，单次最长 20s（对齐 FileBrowser tus） */
const RETRY_BASE_DELAY_MS = 1000
const RETRY_MAX_DELAY_MS = 20000
const MAX_RETRY_COUNT = 20

function t(key: string): string {
  return i18n.global.t(key)
}

/**
 * 上传队列实现。
 *
 * 传输状态活在页面组件之外（模块级单例，`useUploadQueue()` 取用），
 * 参考 FileBrowser 的 UploadManager：路由切换只会卸载进度 UI，
 * 不会中断 XHR/tus 请求，也不会丢掉队列；进度浮层挂在 App 层。
 * 只有刷新/关闭标签页才会随页面销毁（beforeunload 仍有未完成任务时提示）。
 */
function createUploadQueue() {
  const tasks = ref<UploadTask[]>([])
  const speed = ref(0)
  const config: UploadQueueConfig = { chunkMb: 0, retryCount: 5 }
  const uploadedListeners = new Set<(dir: string) => void>()

  const pending: number[] = []
  const active = new Set<number>()
  const taskById = new Map<number, UploadTask>()
  const controllers = new Map<number, AbortController>()
  const removalTimers = new Map<number, number>()

  let nextId = 0
  let speedTimer: number | null = null
  let lastSampleAt = 0
  let lastSampleBytes = 0
  /** 本次会话已确认发出的字节（只增不减，重试时仍能算出真实瞬时速度） */
  let transferred = 0

  const stats = computed<UploadStats>(() => {
    let totalBytes = 0
    let loadedBytes = 0
    let queuedCount = 0
    let activeCount = 0
    let doneCount = 0
    let failedCount = 0
    let cancelledCount = 0
    for (const task of tasks.value) {
      if (task.status === 'cancelled') {
        cancelledCount += 1
        continue
      }
      totalBytes += task.size
      loadedBytes += Math.min(task.loaded, task.size)
      if (task.status === 'queued') queuedCount += 1
      else if (task.status === 'uploading') activeCount += 1
      else if (task.status === 'done') doneCount += 1
      else if (task.status === 'error') failedCount += 1
    }
    const pendingCount = queuedCount + activeCount
    const percent =
      totalBytes > 0
        ? Math.min(100, Math.round((loadedBytes / totalBytes) * 100))
        : pendingCount === 0 && doneCount > 0
          ? 100
          : 0
    const remaining = Math.max(0, totalBytes - loadedBytes)
    const etaMs =
      pendingCount > 0 && speed.value > 0 && remaining > 0
        ? (remaining / speed.value) * 1000
        : null
    return {
      totalBytes,
      loadedBytes,
      percent,
      pendingCount,
      activeCount,
      queuedCount,
      doneCount,
      failedCount,
      cancelledCount,
      speed: speed.value,
      etaMs,
    }
  })

  function abortError(): DOMException {
    return new DOMException('Upload cancelled', 'AbortError')
  }

  function isCancelled(task: UploadTask, signal: AbortSignal): boolean {
    return signal.aborted || task.status === 'cancelled'
  }

  /** 本次自动重试上限；配置值异常时夹到合法区间，防止失控长等 */
  function maxRetries(): number {
    const value = Math.floor(Number(config.retryCount) || 0)
    return Math.max(0, Math.min(MAX_RETRY_COUNT, value))
  }

  /** 第 retryIndex 次重试前的等待：0s, 1s, 2s, 4s … 封顶 20s */
  function retryDelayMs(retryIndex: number): number {
    if (retryIndex <= 0) return 0
    return Math.min(RETRY_BASE_DELAY_MS * 2 ** (retryIndex - 1), RETRY_MAX_DELAY_MS)
  }

  function isRetryable(err: unknown): boolean {
    if (err instanceof DOMException && err.name === 'AbortError') return false
    // 4xx 是确定性拒绝（409 偏移/冲突、403 权限、413 超限）：重试只会白等；
    // 408 / 429、5xx 与网络层错误才值得自动再试
    if (err instanceof ApiError) {
      return err.status >= 500 || err.status === 408 || err.status === 429
    }
    return true
  }

  /** 可取消的退避等待：点取消/全部取消立刻中断，不把任务吊在计时器上 */
  function retrySleep(ms: number, signal: AbortSignal): Promise<void> {
    if (signal.aborted) return Promise.reject(abortError())
    if (ms <= 0) return Promise.resolve()
    return new Promise((resolve, reject) => {
      let timer = 0
      const onAbort = () => {
        window.clearTimeout(timer)
        reject(abortError())
      }
      timer = window.setTimeout(() => {
        signal.removeEventListener('abort', onAbort)
        resolve()
      }, ms)
      signal.addEventListener('abort', onAbort, { once: true })
    })
  }

  function advanceLoaded(task: UploadTask, next: number) {
    const clamped = Math.max(0, Math.min(task.size, next))
    if (clamped > task.loaded) transferred += clamped - task.loaded
    task.loaded = clamped
  }

  function describeError(err: unknown): string {
    if (err instanceof TypeError) return t('files.upload.network')
    if (err instanceof Error && err.message) {
      if (err.message === 'tus: network error' || err.message === 'Failed to fetch') {
        return t('files.upload.network')
      }
      return err.message
    }
    return t('files.upload.error')
  }

  // ---------------- tus 续传凭证（localStorage 只存会话地址） ----------------

  function tusResumeKey(dir: string, file: File): string {
    return `asmoday.tus.${[dir, file.name, file.size, file.lastModified]
      .map((part) => encodeURIComponent(String(part)))
      .join('|')}`
  }

  function readTusSession(dir: string, file: File): string | null {
    try {
      return localStorage.getItem(tusResumeKey(dir, file))
    } catch {
      return null
    }
  }

  function saveTusSession(dir: string, file: File, url: string) {
    try {
      localStorage.setItem(tusResumeKey(dir, file), url)
    } catch {
      /* 隐私模式等 localStorage 不可用：只损失续传能力，不影响上传 */
    }
  }

  function clearTusSession(dir: string, file: File) {
    try {
      localStorage.removeItem(tusResumeKey(dir, file))
    } catch {
      /* ignore */
    }
  }

  // ---------------- 传输实现 ----------------

  /** 整包 PUT 单次尝试：小文件走这条，一次请求完事（比建会话少两趟往返） */
  function sendDirectOnce(
    file: File,
    dir: string,
    task: UploadTask,
    signal: AbortSignal,
  ): Promise<void> {
    return new Promise((resolve, reject) => {
      if (signal.aborted) {
        reject(abortError())
        return
      }
      const xhr = new XMLHttpRequest()
      const onAbort = () => xhr.abort()
      const finish = (callback: () => void) => {
        signal.removeEventListener('abort', onAbort)
        callback()
      }
      signal.addEventListener('abort', onAbort, { once: true })
      xhr.open(
        'PUT',
        withBase(
          `/api/files/upload?dir=${encodeURIComponent(dir)}&name=${encodeURIComponent(file.name)}`,
        ),
      )
      xhr.setRequestHeader('Content-Type', 'application/octet-stream')
      xhr.upload.onprogress = (event) => {
        if (event.lengthComputable) advanceLoaded(task, event.loaded)
      }
      xhr.onload = () => {
        if (xhr.status >= 200 && xhr.status < 300) {
          finish(resolve)
          return
        }
        let message = `HTTP ${xhr.status}`
        try {
          message = messageFromBody(
            JSON.parse(xhr.responseText) as { code?: string; message?: string; error?: string },
            xhr.status,
          )
        } catch {
          /* 非 JSON */
        }
        finish(() => reject(new ApiError(xhr.status, message)))
      }
      xhr.onerror = () => finish(() => reject(new Error(t('files.upload.network'))))
      xhr.onabort = () => finish(() => reject(abortError()))
      xhr.send(file)
    })
  }

  /** 整包 PUT + 自动重试（仅网络错误 / 408 / 429 / 5xx；服务端断开会清掉半成品） */
  async function uploadDirect(
    file: File,
    dir: string,
    task: UploadTask,
    signal: AbortSignal,
  ): Promise<void> {
    const max = maxRetries()
    for (let attempt = 0; ; attempt += 1) {
      try {
        await sendDirectOnce(file, dir, task, signal)
        return
      } catch (err) {
        if (signal.aborted) throw abortError()
        if (attempt >= max || !isRetryable(err)) throw err
        await retrySleep(retryDelayMs(attempt), signal)
        // 整包重传从头开始：服务端旧临时文件已在断开时删除
        task.loaded = 0
      }
    }
  }

  /**
   * tus 分块上传：逐片 PATCH，断点续传。
   *
   * 偏移的权威在服务端临时文件——每次（重）进入都先 HEAD 问真实进度，
   * 本地只保存会话地址当凭证；分片失败保留会话，重试时从服务端断点接着传。
   * 用户取消时反向清理服务端临时会话。
   */
  async function uploadChunked(
    file: File,
    dir: string,
    task: UploadTask,
    signal: AbortSignal,
  ): Promise<void> {
    const chunkSize = Math.max(1, config.chunkMb) * 1024 * 1024
    let sessionUrl = readTusSession(dir, file)
    try {
      let offset = 0
      if (sessionUrl) {
        try {
          offset = await tusApi.offset(sessionUrl, signal)
          // 上次最后一个分片已落盘但响应没回来：服务端已落位，直接当成功
          if (offset >= file.size) {
            clearTusSession(dir, file)
            return
          }
        } catch (err) {
          if (signal.aborted) throw err
          // 会话失效（服务重启 / TTL 过期 / 手动清理）：从头再来
          sessionUrl = null
          offset = 0
        }
      }
      if (!sessionUrl) {
        sessionUrl = await tusApi.init(dir, file.name, file.size, 'fail', signal)
        if (signal.aborted) throw abortError()
        saveTusSession(dir, file, sessionUrl)
        offset = 0
      }
      // 真实进度以服务端 offset 为准；本地从该处接着显示
      task.loaded = Math.min(offset, file.size)
      const max = maxRetries()
      while (offset < file.size) {
        let attempt = 0
        for (;;) {
          const end = Math.min(offset + chunkSize, file.size)
          try {
            await tusApi.patch(
              sessionUrl,
              file.slice(offset, end),
              offset,
              (loaded) => advanceLoaded(task, offset + loaded),
              signal,
            )
            offset = end
            // 小分片可能没有进度事件，以服务端偏移对账
            if (task.loaded < offset) advanceLoaded(task, offset)
            break
          } catch (err) {
            if (signal.aborted) throw err
            if (attempt >= max || !isRetryable(err)) {
              // 会话已保留：点「重试」或重新拖入同一文件都会从断点续传
              throw new Error(`${describeError(err)}（${t('files.upload.resume')}）`)
            }
            // 失败分片可能有一部分已被服务端保留：先把进度退回最后确认偏移，
            // 退避后重新 HEAD 对账——盲目重发旧 offset 只会吃 409
            if (task.loaded > offset) task.loaded = offset
            await retrySleep(retryDelayMs(attempt), signal)
            attempt += 1
            try {
              const synced = await tusApi.offset(sessionUrl, signal)
              if (synced >= file.size) {
                clearTusSession(dir, file)
                return
              }
              if (synced !== offset) {
                offset = synced
                task.loaded = Math.min(synced, file.size)
              }
            } catch (syncErr) {
              if (signal.aborted) throw syncErr
              throw new Error(`${describeError(syncErr)}（${t('files.upload.resume')}）`)
            }
          }
        }
      }
      clearTusSession(dir, file)
    } catch (err) {
      if (signal.aborted || task.status === 'cancelled') {
        if (sessionUrl) {
          clearTusSession(dir, file)
          void tusApi.cancel(sessionUrl).catch(() => {})
        }
        throw abortError()
      }
      throw err
    }
  }

  function uploadOne(
    file: File,
    dir: string,
    task: UploadTask,
    signal: AbortSignal,
  ): Promise<void> {
    const chunkMb = config.chunkMb
    if (chunkMb > 0 && file.size > chunkMb * 1024 * 1024) {
      return uploadChunked(file, dir, task, signal)
    }
    return uploadDirect(file, dir, task, signal)
  }

  // ---------------- 队列调度与统计 ----------------

  function removeTask(id: number) {
    const timer = removalTimers.get(id)
    if (timer !== undefined) {
      window.clearTimeout(timer)
      removalTimers.delete(id)
    }
    taskById.delete(id)
    tasks.value = tasks.value.filter((task) => task.id !== id)
    if (tasks.value.length === 0) {
      speed.value = 0
      transferred = 0
    }
  }

  function scheduleRemoval(id: number, delay: number) {
    const timer = removalTimers.get(id)
    if (timer !== undefined) window.clearTimeout(timer)
    removalTimers.set(
      id,
      window.setTimeout(() => {
        removalTimers.delete(id)
        removeTask(id)
      }, delay),
    )
  }

  function sampleSpeed() {
    if (active.size === 0) {
      speed.value = 0
      stopSpeedTimer()
      return
    }
    const now = performance.now()
    const elapsed = Math.max(0.001, (now - lastSampleAt) / 1000)
    const delta = Math.max(0, transferred - lastSampleBytes)
    lastSampleAt = now
    lastSampleBytes = transferred
    if (delta > 0) {
      const instant = delta / elapsed
      speed.value =
        speed.value > 0 ? speed.value * (1 - SPEED_ALPHA) + instant * SPEED_ALPHA : instant
    } else {
      speed.value *= 0.5
      if (speed.value < 1) speed.value = 0
    }
  }

  function startSpeedTimer() {
    if (speedTimer !== null) return
    lastSampleAt = performance.now()
    lastSampleBytes = transferred
    speedTimer = window.setInterval(sampleSpeed, SPEED_INTERVAL_MS)
  }

  function stopSpeedTimer() {
    if (speedTimer === null) return
    window.clearInterval(speedTimer)
    speedTimer = null
  }

  async function runTask(task: UploadTask) {
    const controller = new AbortController()
    controllers.set(task.id, controller)
    task.status = 'uploading'
    task.error = undefined
    task.loaded = 0
    try {
      if (!task.file) throw new Error(t('files.upload.error'))
      await uploadOne(task.file, task.dir, task, controller.signal)
      if (isCancelled(task, controller.signal)) return
      task.loaded = task.size
      task.status = 'done'
      for (const listener of uploadedListeners) listener(task.dir)
    } catch (err) {
      if (isCancelled(task, controller.signal)) return
      task.status = 'error'
      task.error = describeError(err)
    } finally {
      controllers.delete(task.id)
      active.delete(task.id)
      // 取消可能来自 await 期间的 cancelTask/abortAll，TS 控制流看不到这层外部修改
      const finalStatus = task.status as UploadStatus
      if (finalStatus === 'done') scheduleRemoval(task.id, DONE_LINGER_MS)
      else if (finalStatus === 'cancelled') scheduleRemoval(task.id, CANCELLED_LINGER_MS)
      pump()
    }
  }

  function pump() {
    while (active.size < UPLOAD_CONCURRENCY && pending.length > 0) {
      const id = pending.shift()!
      const task = taskById.get(id)
      if (!task || task.status !== 'queued') continue
      active.add(id)
      void runTask(task)
    }
    if (active.size > 0) startSpeedTimer()
    else {
      stopSpeedTimer()
      speed.value = 0
    }
  }

  function enqueue(files: File[], dir: string) {
    if (!files.length) return
    for (const file of files) {
      const task = reactive<UploadTask>({
        id: ++nextId,
        name: file.name,
        size: file.size,
        loaded: 0,
        status: 'queued',
        file,
        dir,
      })
      tasks.value.push(task)
      taskById.set(task.id, task)
      pending.push(task.id)
    }
    pump()
  }

  function cancelTask(task: UploadTask) {
    if (task.status === 'queued') {
      task.status = 'cancelled'
      scheduleRemoval(task.id, CANCELLED_LINGER_MS)
    } else if (task.status === 'uploading') {
      task.status = 'cancelled'
      task.error = undefined
      controllers.get(task.id)?.abort()
    }
  }

  function abortAll() {
    for (const task of tasks.value) {
      if (task.status === 'queued') {
        task.status = 'cancelled'
        scheduleRemoval(task.id, CANCELLED_LINGER_MS)
      } else if (task.status === 'uploading') {
        task.status = 'cancelled'
        task.error = undefined
        controllers.get(task.id)?.abort()
      }
    }
    pending.length = 0
    speed.value = 0
    stopSpeedTimer()
  }

  function retryTask(task: UploadTask) {
    if (task.status !== 'error' || !task.file) return
    const timer = removalTimers.get(task.id)
    if (timer !== undefined) {
      window.clearTimeout(timer)
      removalTimers.delete(task.id)
    }
    task.status = 'queued'
    task.error = undefined
    task.loaded = 0
    pending.push(task.id)
    pump()
  }

  function clearSettled() {
    for (const task of [...tasks.value]) {
      if (task.status === 'done' || task.status === 'error' || task.status === 'cancelled') {
        removeTask(task.id)
      }
    }
  }

  function hasPending(): boolean {
    return tasks.value.some((task) => task.status === 'queued' || task.status === 'uploading')
  }

  function onBeforeUnload(event: BeforeUnloadEvent) {
    if (!hasPending()) return
    event.preventDefault()
    event.returnValue = ''
  }

  /** 同步服务端下发的分块大小与重试次数（配置保存在队列自身，不依赖发起页存活） */
  function configure(next: Partial<UploadQueueConfig>) {
    if (typeof next.chunkMb === 'number' && Number.isFinite(next.chunkMb)) {
      config.chunkMb = Math.max(0, next.chunkMb)
    }
    if (typeof next.retryCount === 'number' && Number.isFinite(next.retryCount)) {
      config.retryCount = Math.max(0, next.retryCount)
    }
  }

  /** 单文件上传成功通知（并发下可能连续触发，调用方自行防抖）；返回退订函数 */
  function subscribeUploaded(listener: (dir: string) => void): () => void {
    uploadedListeners.add(listener)
    return () => {
      uploadedListeners.delete(listener)
    }
  }

  return {
    tasks,
    stats,
    enqueue,
    cancelTask,
    abortAll,
    retryTask,
    clearSettled,
    configure,
    subscribeUploaded,
    onBeforeUnload,
  }
}

export type UploadQueue = ReturnType<typeof createUploadQueue>

let instance: UploadQueue | null = null

/**
 * 取全局唯一上传队列（懒初始化）。类比 FileBrowser 的模块级 UploadManager：
 * 队列属于应用而不是某个页面，切路由、开关预览都不会动到它。
 */
export function useUploadQueue(): UploadQueue {
  if (!instance) {
    instance = createUploadQueue()
    if (typeof window !== 'undefined') {
      window.addEventListener('beforeunload', instance.onBeforeUnload)
    }
  }
  return instance
}
