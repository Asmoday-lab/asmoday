<script setup lang="ts">
/**
 * 系统设置（设计文档 3.5，v4.4.11 重排）：按功能分 Tab —— 通用 / 媒体 / 安全 / 高级。
 * 桌面端左侧竖排导航常驻，移动端横向滑动；生态推荐已独立为 /ecosystem 页面。
 *
 * 三条硬约束：
 * 1. `[[system.mounts]]` 与 `[[services]]` 属于高级配置，**绝不**被「恢复当前面板默认值」覆盖，
 *    只能在这里手工编辑或走源码模式；
 * 2. 「恢复默认」是分区块的，且**永远不碰** SQLite（用户、会话、分享都保留）；
 * 3. 界面文本一律走 `$t()`（设计文档 1.4 / 3.8）。
 */
import { computed, defineAsyncComponent, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { onBeforeRouteLeave } from 'vue-router'
import { useI18n } from 'vue-i18n'
import AppIcon from '../components/AppIcon.vue'
import EditorMenu from '../components/EditorMenu.vue'
import IconPicker from '../components/IconPicker.vue'
import PasswordInput from '../components/PasswordInput.vue'
import ServiceTargetInput from '../components/ServiceTargetInput.vue'
import type { IconName } from '../components/icons'
import { authApi } from '../api/auth'

import { cacheApi, type CacheStats } from '../api/media'
import {
  systemApi,
  type FfmpegSource,
  type MediaToolInfo,
  type MediaToolsInfo,
  type PreheatStatus,
} from '../api/system'
import { ApiError, readApiError } from '../lib/errors'
import { filesApi, type MountPoint } from '../api/files'
import { settingsApi, type UploadSettings } from '../api/settings'
import { APP_BASE } from '../lib/base'
import { formatSize } from '../lib/format'
import { useTheme, type ThemeMode } from '../composables/useTheme'
import { useToast } from '../composables/useToast'
import { applyLocale, detectLocale, SUPPORTED_LOCALES, type Locale } from '../lib/i18n'

const CodeEditor = defineAsyncComponent(() => import('../components/CodeEditor.vue'))

const { t, locale } = useI18n()
const { mode: themeMode, setTheme, isDark } = useTheme()

interface Mount {
  /** 留空时由后端按路径末段派生，不再强制必填 */
  name?: string
  path: string
  /** 只读挂载点：后端拒绝一切写入（设计文档 3.2.6） */
  readonly?: boolean
}

interface Service {
  id: string
  name: string
  icon?: string
  type: string
  target_url: string
  strip_prefix: boolean
  rewrite_html: boolean
  insecure_skip_verify: boolean
  inject_headers: Record<string, string>
}

interface HeaderRow {
  uid: number
  name: string
  value: string
}

/**
 * 服务行的**前端态**：稳定 key、注入头编辑行、落盘时的 id 基线。
 *
 * 刻意不塞进 `draft.services` —— `unsavedConfig` 是拿整份 draft 与服务端快照做
 * `JSON.stringify` 比较的，多一个前端字段就会永久显示「未保存」；而且 POST 回写时
 * 后端 `#[serde(deny_unknown_fields)]` 会直接拒收。这里按数组下标与 services 严格对齐，
 * add/remove 同步维护，保存时才把 headers 折叠回 `inject_headers`。
 */
interface ServiceRowState {
  uid: number
  /** 空串 = 本次新建、还没有落过盘的 id（不显示断链警告） */
  savedId: string
  headers: HeaderRow[]
}

const serviceRows = ref<ServiceRowState[]>([])
let nextRowUid = 1

function rowsFromHeaders(headers: Record<string, string> | undefined): HeaderRow[] {
  return Object.entries(headers ?? {}).map(([name, value]) => ({
    uid: nextRowUid++,
    name,
    value,
  }))
}

/** 折叠回后端的 BTreeMap：空头名丢弃，重名后写的覆盖先写的 */
function foldHeaders(rows: HeaderRow[]): Record<string, string> {
  const out: Record<string, string> = {}
  for (const row of rows) {
    const name = row.name.trim()
    if (name) out[name] = row.value
  }
  return out
}

interface MediaSettings {
  thumb_cache_max_size_mb: number
  thumb_cache_max_age_days: number
  ffmpeg_path: string
  /** 历史种子字段：权威值在数据库上传设置里，保留以便保存表单时原样回传 */
  upload_chunk_size_mb?: number
  upload_retry_count?: number
}

interface AppConfig {
  server: {
    port: number
    ssl: { enabled: boolean; cert_path: string; key_path: string }
    proxy: { trust_proxy_headers: boolean; trusted_ips: string[]; base_url: string }
  }
  auth: {
    local_enabled: boolean
    proxy_trust: { enabled: boolean; user_header: string }
  }
  system: { mounts: Mount[]; follow_symlinks: boolean }
  services: Service[]
  media: MediaSettings
}

/** 媒体面板默认值，与后端 `MediaConfig::default()` 保持一致 */
const MEDIA_DEFAULTS: MediaSettings = {
  thumb_cache_max_size_mb: 1024,
  thumb_cache_max_age_days: 90,
  ffmpeg_path: '',
}

type Tab = 'general' | 'media' | 'security' | 'advanced'
// 单用户模型（v4.9.28）：能进设置页就是设备主人，tab 不再按角色过滤。
// 路由守卫保证 /settings 只在已登录时可达，旧的多用户 adminOnly 过滤已删。
const tabs: { key: Tab; label: string; icon: IconName }[] = [
  { key: 'general', label: 'settings.tabs.general', icon: 'chip' },
  { key: 'media', label: 'settings.tabs.media', icon: 'image' },
  { key: 'security', label: 'settings.tabs.security', icon: 'lock' },
  { key: 'advanced', label: 'settings.tabs.advanced', icon: 'terminal' },
]
const tab = ref<Tab>('general')

// ---------------- 通用：主题 / 语言 ----------------
const themes: { key: ThemeMode; label: string }[] = [
  { key: 'dark', label: 'settings.general.themeDark' },
  { key: 'light', label: 'settings.general.themeLight' },
  { key: 'system', label: 'settings.general.themeSystem' },
]

function pickLocale(next: Locale) {
  applyLocale(next)
}

/** 通用面板复位：主题回「跟随系统」（8.2 默认值）、语言回到浏览器识别结果 */
function resetGeneral() {
  setTheme('system')
  applyLocale(detectLocale())
  showToast(t('settings.general.resetDone'))
}

// ---------------- 配置（表单 + 源码双模） ----------------
const config = ref<AppConfig | null>(null)
const draft = ref<AppConfig | null>(null)
const loading = ref(true)
const error = ref('')
const { toast, showToast } = useToast(2400)

const saving = ref(false)
const configMode = ref<'form' | 'source'>('form')
const rawText = ref('')
const rawLoading = ref(false)
const rawDirty = ref(false)

// ---------------- 上传设置（数据库权威，独立于 config.toml） ----------------
const uploadSettings = ref<UploadSettings | null>(null)
const uploadDraft = ref<UploadSettings>({ chunk_size_mb: 10, retry_count: 5 })
const uploadSaving = ref(false)

const uploadDirty = computed(() => {
  const saved = uploadSettings.value
  if (!saved) return false
  return (
    Number(uploadDraft.value.chunk_size_mb) !== saved.chunk_size_mb ||
    Number(uploadDraft.value.retry_count) !== saved.retry_count
  )
})

async function loadUploadSettings() {
  try {
    const data = await settingsApi.upload()
    uploadSettings.value = data
    uploadDraft.value = { ...data }
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.media.uploadLoadFailed')
  }
}

async function saveUploadSettings() {
  if (!uploadSettings.value || uploadSaving.value) return
  const payload: UploadSettings = {
    chunk_size_mb: Math.max(0, Math.floor(Number(uploadDraft.value.chunk_size_mb) || 0)),
    retry_count: Math.max(0, Math.min(20, Math.floor(Number(uploadDraft.value.retry_count) || 0))),
  }
  uploadSaving.value = true
  error.value = ''
  try {
    const saved = await settingsApi.saveUpload(payload)
    uploadSettings.value = saved
    uploadDraft.value = { ...saved }
    showToast(t('settings.media.uploadSaved'))
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.media.uploadSaveFailed')
  } finally {
    uploadSaving.value = false
  }
}

// ---------------- 媒体：缓存 + FFmpeg ----------------
// 预生成缩略图（v4.9.11）：把最近 N 天的图片提前渲好，图片库就不再每张都等网盘
const preheat = ref<PreheatStatus | null>(null)
const preheatBusy = ref(false)
let preheatTimer: number | null = null
// 卸载标志：`clearTimeout` 只能拦住「还没发」的那一轮，拦不住「已经发出、
// 响应还在路上」的那一轮 —— 它回来后会再排一个 timer，于是页面走了轮询还在跑。
let preheatAlive = false

const preheatRunning = computed(() => preheat.value?.is_running === true)
const preheatPercent = computed(() => {
  const status = preheat.value
  if (!status || status.total === 0) return 0
  return Math.min(100, Math.round((status.completed / status.total) * 100))
})

async function refreshPreheat() {
  if (!preheatAlive) return
  try {
    preheat.value = await systemApi.preheatStatus()
  } catch {
    // 网络抖动不打扰用户，下一轮再试
  }
  if (!preheatAlive) return
  if (preheat.value?.is_running) {
    preheatTimer ??= window.setTimeout(() => {
      preheatTimer = null
      void refreshPreheat()
    }, 1500)
  }
}

async function startPreheat() {
  if (preheatBusy.value) return
  preheatBusy.value = true
  try {
    await systemApi.preheatStart()
    await refreshPreheat()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('settings.media.preheatFailed'))
  } finally {
    preheatBusy.value = false
  }
}

async function stopPreheat() {
  try {
    await systemApi.preheatStop()
    await refreshPreheat()
  } catch {
    // 停止失败无所谓：worker 下一张之前还会再查一次标志
  }
}

const cache = ref<CacheStats | null>(null)
const cacheBusy = ref(false)
const mediaTools = ref<MediaToolsInfo | null>(null)
const toolTesting = ref(false)

/** 工具显示名：后端只回 kind，名字由前端拼，避免两处各写一份 */
function toolLabel(info: MediaToolInfo | null): string {
  if (!info || info.status !== 'ok') return ''
  return info.version ? `FFmpeg v${info.version}` : 'FFmpeg'
}

/** 封面的实际执行者：FFmpeg */
const coverBadge = computed(() => {
  const cover = mediaTools.value?.cover
  if (!cover || cover.status !== 'ok') {
    return { text: t('settings.media.toolMissing'), ok: false }
  }
  return { text: t('settings.media.toolCover', { tool: toolLabel(cover) }), ok: true }
})

/** WebP 只跟 FFmpeg 有关；没有 FFmpeg 时不显示这个徽章，免得误导 */
const webpAvailable = computed(() => {
  const info = mediaTools.value?.ffmpeg
  return info?.status === 'ok' ? info.webp_support : null
})

/** 一行来源说明：填了路径就报它，没填就报自动探测到谁 */
const toolSourceLine = computed(() => {
  const info = mediaTools.value
  if (!info) return '…'
  if (info.explicit) {
    return info.explicit.status === 'ok'
      ? t('settings.media.toolExplicit', {
          tool: toolLabel(info.explicit),
          source: sourceLabel(info.explicit),
        })
      : t('settings.media.toolInvalid', { path: info.explicit.path ?? '' })
  }
  return info.cover && info.cover.status === 'ok'
    ? t('settings.media.toolAuto', {
        tool: toolLabel(info.cover),
        source: sourceLabel(info.cover),
      })
    : t('settings.media.toolMissing')
})

function sourceLabel(info: MediaToolInfo | null): string {
  const source = (info?.source ?? 'none') as FfmpegSource
  const map: Record<FfmpegSource, string> = {
    config: t('settings.media.sourceConfig'),
    env: t('settings.media.sourceEnv'),
    path: t('settings.media.sourcePath'),
    none: t('settings.media.sourceNone'),
  }
  return map[source]
}

async function loadCache() {
  try {
    cache.value = await cacheApi.stats()
  } catch {
    cache.value = null
  }
}

async function loadTools() {
  try {
    mediaTools.value = await systemApi.mediaTools()
  } catch {
    mediaTools.value = null
  }
}

async function clearCache() {
  if (cacheBusy.value) return
  cacheBusy.value = true
  try {
    const result = await cacheApi.clear()
    showToast(
      t('settings.media.cleared', { files: result.files, size: formatSize(result.bytes) }),
    )
    await loadCache()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('settings.media.clearFailed'))
  } finally {
    cacheBusy.value = false
  }
}

/** 测试连通性：只测输入框里这一条，不回落（否则「该路径不可用」就不准了） */
async function testTool() {
  const path = draft.value?.media.ffmpeg_path.trim() ?? ''
  if (!path) {
    showToast(t('settings.media.testEmpty'))
    return
  }
  toolTesting.value = true
  try {
    const info = await systemApi.testMediaTool(path)
    showToast(
      info.status === 'ok'
        ? t('settings.media.testOk', { tool: toolLabel(info) })
        : t('settings.media.testFailed'),
    )
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('settings.media.testFailed'))
  } finally {
    toolTesting.value = false
  }
}

/** 媒体面板复位：只动 `[media]`，挂载点、服务与上传设置原样保留 */
async function resetMedia() {
  if (!draft.value) return
  draft.value.media = { ...draft.value.media, ...MEDIA_DEFAULTS }
  await saveForm(t('settings.media.resetDone'))
  await loadTools()
}

// ---------------- 安全 ----------------
const currentPassword = ref('')
const nextPassword = ref('')
const confirmPassword = ref('')
const securityError = ref('')
const securityBusy = ref(false)
const totpSecret = ref('')
const totpUri = ref('')
/** 服务端渲染好的二维码 SVG（otpauth 链接）；生成失败时为空，退回只显示密钥 */
const totpQr = ref('')
const totpCode = ref('')
const totpEnabled = computed(() => authApi.status.value.totp_enabled)
const disablePassword = ref('')
/** 关闭 2FA 时的「TOTP 或恢复码」（设计文档 3.1.4：只给密码不允许关） */
const disableCode = ref('')
/** 刚开启时下发的一次性恢复码，只在本地展示一次，绝不再次从后端取回 */
const recoveryCodes = ref<string[]>([])

// ---------------- WebDAV 令牌 ----------------
interface AccessToken {
  id: number
  name: string
  readonly: boolean
  expires_at: number | null
  /** 限定挂载点（null = 全部挂载点） */
  mount_id?: string | null
}

const tokens = ref<AccessToken[]>([])
const tokenName = ref('')
const tokenReadonly = ref(false)
const tokenDays = ref(0)
/// 可选：把令牌限制在某个挂载点（WebDAV 挂载通常只需要一个目录）
const tokenMountId = ref('')
const newToken = ref('')
const tokenError = ref('')

// ---------------- WebDAV 地址（动态拼接：origin + base_url + /dav/<挂载点>/） ----------------
const davMounts = ref<MountPoint[]>([])
const davMountsLoaded = ref(false)
const selectedMountId = ref('')

async function loadDavMounts() {
  try {
    const res = await filesApi.mounts()
    davMounts.value = res.mounts
    // 唯一挂载点自动选中（下拉菜单隐藏）；多选时默认第一个在线的
    const first = res.mounts.find((m) => m.online) ?? res.mounts[0]
    if (first && !res.mounts.some((m) => m.id === selectedMountId.value)) {
      selectedMountId.value = first.id
    }
  } catch {
    // 拉取失败保持空态提示，不阻塞设置页其它区块
  } finally {
    davMountsLoaded.value = true
  }
}

/** 完整 WebDAV 地址。尾斜杠强制：WebDAV 的目录 URL 规范形式，
 * 少了它部分客户端（RaiDrive 等）会把它当文件挂载报错 */
const davUrl = computed(() => {
  if (!selectedMountId.value) return ''
  const base = APP_BASE ? `${window.location.origin}${APP_BASE}` : window.location.origin
  return `${base}/dav/${selectedMountId.value}/`
})

async function loadTokens() {
  try {
    const res = await fetch('/api/tokens')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    tokens.value = ((await res.json()) as { items: AccessToken[] }).items
  } catch (err) {
    tokenError.value = err instanceof Error ? err.message : t('settings.security.tokenLoadFailed')
  }
}

async function createToken() {
  tokenError.value = ''
  if (!tokenName.value.trim()) {
    tokenError.value = t('settings.security.tokenNameRequired')
    return
  }
  // 建令牌 = 造一把能进全库的钥匙
  try {
    const res = await fetch('/api/tokens', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        name: tokenName.value.trim(),
        readonly: tokenReadonly.value,
        days: tokenDays.value,
        mount_id: tokenMountId.value || undefined,
      }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    const data = (await res.json()) as { token: string }
    newToken.value = data.token
    tokenName.value = ''
    await loadTokens()
  } catch (err) {
    tokenError.value = err instanceof Error ? err.message : t('settings.security.tokenCreateFailed')
  }
}

async function deleteToken(id: number) {
  try {
    const res = await fetch(`/api/tokens/${id}`, { method: 'DELETE' })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    await loadTokens()
  } catch (err) {
    tokenError.value = err instanceof Error ? err.message : t('settings.security.tokenDeleteFailed')
  }
}

function formatExpiry(value: number | null) {
  if (!value) return t('common.time.permanent')
  return new Date(value * 1000).toLocaleDateString()
}

// ---------------- 安全：数据库热备份 ----------------
const backupBusy = ref(false)
// 高敏确认（仅备份）：后端要求 15 分钟内验证过密码，403 时展开密码行。
// 不是全局闸门——只在下载备份这一次操作上要求。
const backupVerifyVisible = ref(false)
const backupVerifyBusy = ref(false)
const backupPassword = ref('')

/** 把备份响应体落成下载文件；文件名优先用后端 Content-Disposition。 */
async function saveBackupBlob(res: Response) {
  const blob = await res.blob()
  const disposition = res.headers.get('content-disposition') ?? ''
  const matched = /filename="([^"]+)"/.exec(disposition)
  const name = matched?.[1] || `asmoday-backup-${Date.now()}.db`
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = name
  document.body.append(link)
  link.click()
  link.remove()
  // 立刻回收：blob URL 不释放会一直占着这份内存
  window.setTimeout(() => URL.revokeObjectURL(url), 0)
  showToast(t('settings.security.backupDone'))
}

/** 下载一份 SQLite 热备份（后端 `VACUUM INTO`，服务运行中也能备）。 */
async function downloadBackup() {
  if (backupBusy.value) return
  backupBusy.value = true
  try {
    const res = await fetch('/api/system/backup', { method: 'POST' })
    if (res.status === 403) {
      // REVERIFY_REQUIRED：展开密码确认行，验证通过后 15 分钟内免重复输入
      backupVerifyVisible.value = true
      return
    }
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    await saveBackupBlob(res)
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('settings.security.backupFailed'))
  } finally {
    backupBusy.value = false
  }
}

/** 确认密码并继续下载备份 */
async function confirmBackupVerify() {
  if (backupVerifyBusy.value || !backupPassword.value) return
  backupVerifyBusy.value = true
  try {
    const res = await fetch('/api/auth/verify-password', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password: backupPassword.value }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    backupPassword.value = ''
    backupVerifyVisible.value = false
    await downloadBackup()
  } catch (err) {
    showToast(err instanceof Error ? err.message : t('settings.security.verifyFailed'))
  } finally {
    backupVerifyBusy.value = false
  }
}

async function loadConfig() {
  loading.value = true
  error.value = ''
  try {
    const res = await fetch('/api/config')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    const data = (await res.json()) as AppConfig
    // 老后端 / 手写配置可能没这个键：缺省与后端一致（true），
    // 否则表单保存会把用户显式写的 false 悄悄改回默认值。
    if (data.system && typeof data.system.follow_symlinks !== 'boolean') {
      data.system.follow_symlinks = true
    }
    config.value = data
    draft.value = structuredClone(data)
    // 每次重新拉取都要重建行状态：保存成功后 baseline（savedId）才跟着前移
    serviceRows.value = (draft.value?.services ?? []).map((service) => ({
      uid: nextRowUid++,
      savedId: service.id,
      headers: rowsFromHeaders(service.inject_headers),
    }))
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.advanced.loadFailed')
  } finally {
    loading.value = false
  }
}

async function loadRaw() {
  rawLoading.value = true
  try {
    const res = await fetch('/api/config/raw')
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    rawText.value = await res.text()
    rawDirty.value = false
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.advanced.rawLoadFailed')
  } finally {
    rawLoading.value = false
  }
}

async function switchMode(mode: 'form' | 'source') {
  if (mode === configMode.value) return
  if (mode === 'source' && !rawText.value) await loadRaw()
  configMode.value = mode
}

function onRawChange(value: string) {
  rawText.value = value
  rawDirty.value = true
}

/** 与后端一致只接受 http/https；这里再校验一次 host，避免保存 `http://` 这种空壳地址 */
function isHttpTarget(value: string): boolean {
  if (!/^https?:\/\//.test(value)) return false
  try {
    const url = new URL(value)
    return url.hostname.length > 0
  } catch {
    return false
  }
}

/** 与后端 `config.rs::validate()` 同口径：ASCII 字母数字、`-`、`_`，大小写敏感去重 */
const SERVICE_ID_PATTERN = /^[A-Za-z0-9_-]+$/
const serviceIssues = computed(() => {
  const services = draft.value?.services ?? []
  const seen = new Map<string, number>()
  return services.map((service, index) => {
    const id = service.id.trim()
    if (!id) return t('settings.advanced.emptyId', { index: index + 1 })
    if (!SERVICE_ID_PATTERN.test(id)) return t('settings.advanced.invalidId', { id })
    const first = seen.get(id)
    if (first !== undefined) return t('settings.advanced.duplicateId', { id, first: first + 1 })
    seen.set(id, index)
    const target = service.target_url.trim()
    if (target === 'http://' || target === 'https://') {
      return t('settings.advanced.emptyTarget', { id })
    }
    if (!isHttpTarget(target)) {
      return t('settings.advanced.invalidTarget', { id })
    }
    return ''
  })
})

/** 保存整份配置（表单模式）。媒体面板的复位也走这里，保证只改 `[media]`。 */
async function saveForm(successMessage?: string) {
  if (!draft.value) return
  // 后端也会拒，但等一次往返再报错太晚，用户根本不知道是哪一行写错了
  const issue = serviceIssues.value.find(Boolean)
  if (issue) {
    error.value = issue
    return
  }
  saving.value = true
  error.value = ''
  try {
    const res = await fetch('/api/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        ...draft.value,
        // 注入头按行折叠回 BTreeMap；`icon` 空串省略，别写出 `icon = ""`
        services: (draft.value.services ?? []).map((service, index) => {
          const { icon, ...rest } = service
          return {
            ...rest,
            id: service.id.trim(),
            target_url: service.target_url.trim(),
            ...(icon?.trim() ? { icon: icon.trim() } : {}),
            inject_headers: foldHeaders(serviceRows.value[index]?.headers ?? []),
          }
        }),
        system: {
          ...draft.value.system,
          // 空 name 不落盘：后端 Option<String> 收到 "" 会写出 `name = ""`
          mounts: draft.value.system.mounts.map((mount) => ({
            path: mount.path,
            readonly: !!mount.readonly,
            ...(mount.name?.trim() ? { name: mount.name.trim() } : {}),
          })),
        },
      }),
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    showToast(successMessage ?? t('settings.advanced.saved'))
    await loadConfig()
    rawText.value = ''
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.advanced.saveFailed')
  } finally {
    saving.value = false
  }
}

async function saveRaw() {
  saving.value = true
  error.value = ''
  try {
    const res = await fetch('/api/config/raw', {
      method: 'POST',
      headers: { 'Content-Type': 'text/plain; charset=utf-8' },
      body: rawText.value,
    })
    if (!res.ok) throw new ApiError(res.status, await readApiError(res))
    rawDirty.value = false
    showToast(t('settings.advanced.rawSaved'))
    await loadConfig()
    await loadTools()
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('settings.advanced.saveFailed')
  } finally {
    saving.value = false
  }
}

function addMount() {
  // 不预填文案：默认值来自 UI 语言，会被原样写进 config.toml（且加第二个必然重名）
  draft.value?.system.mounts.push({ name: '', path: '', readonly: false })
}

/** 名字留空时预览后端将派生的名字（与 path_guard::mount_name 同一规则） */
function mountNameHint(path: string): string {
  const trimmed = path.trim().replace(/\\/g, '/').replace(/\/+$/, '')
  const tail = trimmed.split('/').filter(Boolean).pop() ?? ''
  return tail
    ? t('settings.advanced.mountNameAutoPrefix', { name: tail })
    : t('settings.advanced.mountNameAuto')
}

function removeMount(index: number) {
  draft.value?.system.mounts.splice(index, 1)
}

/** 新建用可读且可预测的 id：service-1 / service-2 …，跳过已占用的序号 */
function nextServiceId(): string {
  const used = new Set((draft.value?.services ?? []).map((service) => service.id.trim()))
  let n = 1
  while (used.has(`service-${n}`)) n++
  return `service-${n}`
}

function addService() {
  draft.value?.services.push({
    id: nextServiceId(),
    name: t('settings.advanced.newService'),
    icon: 'grid',
    type: 'external',
    target_url: '',
    // 历史字段：路由天然剥离前缀，后端运行时并不读取；但 deny_unknown_fields
    // 不允许删，存量 config.toml 里的值必须原样回传，否则旧配置会拒绝启动
    strip_prefix: true,
    rewrite_html: false,
    insecure_skip_verify: false,
    inject_headers: {},
  })
  serviceRows.value.push({ uid: nextRowUid++, savedId: '', headers: [] })
}

function removeService(index: number) {
  draft.value?.services.splice(index, 1)
  serviceRows.value.splice(index, 1)
}

function addHeaderRow(serviceIndex: number) {
  const row = serviceRows.value[serviceIndex]
  if (!row) return
  row.headers.push({ uid: nextRowUid++, name: '', value: '' })
}

function removeHeaderRow(serviceIndex: number, uid: number) {
  const row = serviceRows.value[serviceIndex]
  if (!row) return
  row.headers = row.headers.filter((item) => item.uid !== uid)
}

/** 反代地址常驻可见：id 是 URL 的一段，不该藏在输入框里只露半截 */
function proxyPath(service: Service): string {
  return `${APP_BASE}/proxy/${service.id.trim() || '<id>'}/`
}

async function copyProxyUrl(service: Service) {
  const url = `${window.location.origin}${proxyPath(service)}`
  try {
    await navigator.clipboard.writeText(url)
    showToast(t('settings.advanced.urlCopied'))
  } catch {
    // 非安全上下文里 clipboard 不可用：至少把地址显示出来给用户自行复制
    showToast(url)
  }
}

/** 与落盘基线不同 → 旧地址会失效，保存前就在行内讲清楚 */
function idChanged(index: number): boolean {
  const row = serviceRows.value[index]
  const service = draft.value?.services[index]
  return Boolean(row?.savedId && service && row.savedId !== service.id.trim())
}

async function changePassword() {
  securityError.value = ''
  if (nextPassword.value !== confirmPassword.value) {
    securityError.value = t('settings.security.mismatch')
    return
  }
  securityBusy.value = true
  try {
    await authApi.changePassword(currentPassword.value, nextPassword.value)
    currentPassword.value = ''
    nextPassword.value = ''
    confirmPassword.value = ''
    showToast(t('settings.security.changed'))
  } catch (err) {
    securityError.value = err instanceof Error ? err.message : t('settings.security.failed')
  } finally {
    securityBusy.value = false
  }
}

async function startTotp() {
  securityError.value = ''
  try {
    const data = await authApi.totpSetup()
    totpSecret.value = data.secret
    totpUri.value = data.uri
    totpQr.value = data.qr_svg ?? ''
  } catch (err) {
    securityError.value = err instanceof Error ? err.message : t('settings.security.totpGenerateFailed')
  }
}

async function enableTotp() {
  securityError.value = ''
  try {
    const codes = await authApi.totpEnable(totpCode.value.trim())
    recoveryCodes.value = codes
    totpCode.value = ''
    totpSecret.value = ''
    totpUri.value = ''
    totpQr.value = ''
    showToast(t('settings.security.totpEnabled'))
  } catch (err) {
    securityError.value = err instanceof Error ? err.message : t('settings.security.totpVerifyFailed')
  }
}

async function copyRecoveryCodes() {
  try {
    await navigator.clipboard.writeText(recoveryCodes.value.join('\n'))
    showToast(t('settings.security.recoveryCopied'))
  } catch {
    showToast(t('common.clipboard.denied'))
  }
}

async function disableTotp() {
  securityError.value = ''
  try {
    await authApi.totpDisable(disablePassword.value, disableCode.value.trim())
    disablePassword.value = ''
    disableCode.value = ''
    recoveryCodes.value = []
    showToast(t('settings.security.totpDisabled'))
  } catch (err) {
    securityError.value = err instanceof Error ? err.message : t('settings.security.totpDisableFailed')
  }
}

/** 运行概览：只读快照，不承载任何编辑入口（编辑在「高级」） */
const summary = computed(() => {
  const cfg = config.value
  if (!cfg) return []
  return [
    { label: t('settings.general.port'), value: String(cfg.server.port) },
    {
      label: t('settings.general.baseUrl'),
      value: cfg.server.proxy.base_url || t('settings.general.rootPath'),
    },
    {
      label: t('settings.general.trustProxy'),
      value: cfg.server.proxy.trust_proxy_headers ? t('common.state.yes') : t('common.state.no'),
    },
    {
      label: t('settings.general.localAuth'),
      value: cfg.auth.local_enabled ? t('common.state.enabled') : t('common.state.disabled'),
    },
    {
      label: t('settings.general.proxyAuth'),
      value: cfg.auth.proxy_trust.enabled ? t('common.state.enabled') : t('common.state.disabled'),
    },
    { label: t('settings.general.mounts'), value: t('settings.general.count', { count: cfg.system.mounts.length }) },
    {
      label: t('settings.general.services'),
      value: t('settings.general.count', { count: cfg.services.length }),
    },
  ]
})

watch(tab, (value) => {
  if (value === 'security' && tokens.value.length === 0) void loadTokens()
  if (value === 'media') {
    void loadTools()
    if (!uploadSettings.value) void loadUploadSettings()
  }
})

// ---------------- 危险配置自检警告条（设计文档 3.5 / 9.3） ----------------
interface SafetyIssue {
  level: string
  code: string
}
const safetyIssues = ref<SafetyIssue[]>([])

async function loadSafety() {
  try {
    const res = await fetch('/api/config/safety')
    if (!res.ok) return
    const data = (await res.json()) as { issues: SafetyIssue[] }
    safetyIssues.value = data.issues
  } catch {
    // 警告条拉取失败不打扰用户
  }
}

// ---------------- WebDAV 地址复制（8.1.2：只读框 + 复制按钮） ----------------
const davCopied = ref(false)
let davCopyTimer: number | null = null

async function copyDavUrl() {
  if (!davUrl.value) return
  try {
    await navigator.clipboard.writeText(davUrl.value)
    davCopied.value = true
    if (davCopyTimer !== null) window.clearTimeout(davCopyTimer)
    davCopyTimer = window.setTimeout(() => {
      davCopied.value = false
    }, 2000)
  } catch {
    // 剪贴板不可用（非安全上下文）
  }
}

/**
 * 未保存的配置改动（表单或源码任一模式）。
 *
 * 判据是「草稿与服务端快照的序列化结果不同」：`draft` 只在加载时与 `config` 同源，
 * 之后只有用户改动会写它，所以能准确反映「有没有真的改过」，不会因为默认值填充而误报。
 */
const unsavedConfig = computed(() => {
  if (configMode.value === 'source') return rawDirty.value
  if (!draft.value || !config.value) return false
  return JSON.stringify(draft.value) !== JSON.stringify(config.value)
})

/** 配置与上传设置任一未保存都要拦离开（上传设置存在数据库，不走 saveForm） */
const hasUnsavedChanges = computed(() => unsavedConfig.value || uploadDirty.value)

/** 配置页同样不能一走了之：切页面 / 刷新 / 关标签页都要先把未保存的改动问清楚 */
function onBeforeUnload(event: BeforeUnloadEvent) {
  if (!hasUnsavedChanges.value) return
  event.preventDefault()
  event.returnValue = ''
}

onBeforeRouteLeave(
  () => !hasUnsavedChanges.value || window.confirm(t('settings.advanced.unsavedLeave')),
)

onMounted(() => {
  preheatAlive = true
  void refreshPreheat()
  window.addEventListener('beforeunload', onBeforeUnload)
  void loadConfig()
  void loadCache()
  void loadTools()
  void loadSafety()
  void loadDavMounts()
})

onBeforeUnmount(() => {
  preheatAlive = false
  if (preheatTimer !== null) window.clearTimeout(preheatTimer)
  preheatTimer = null
  window.removeEventListener('beforeunload', onBeforeUnload)
  if (davCopyTimer !== null) window.clearTimeout(davCopyTimer)
})
</script>

<template>
  <section class="mobile-tappable mx-auto w-full max-w-6xl px-4 py-5 md:px-8 md:py-10">
    <div class="md:flex md:items-start md:gap-8">
      <!-- 分区导航（v4.4.11 重排）：桌面左侧竖排常驻，移动端横向滑动 -->
      <nav class="mb-5 md:sticky md:top-8 md:mb-0 md:w-44 md:shrink-0">
        <div
          class="scrollbar-none flex gap-1.5 overflow-x-auto pb-1 md:flex-col md:gap-1 md:overflow-visible md:pb-0"
        >
          <button
            v-for="item in tabs"
            :key="item.key"
            :data-testid="`settings-tab-${item.key}`"
            class="flex min-h-11 shrink-0 items-center gap-2 rounded-lg px-4 py-2 text-sm transition-colors md:min-h-0 md:w-full md:px-3"
            :class="
              tab === item.key
                ? 'bg-accent-soft font-medium text-accent'
                : 'text-muted hover:bg-elevated hover:text-ink'
            "
            @click="tab = item.key"
          >
            <AppIcon :name="item.icon" :size="15" />
            {{ t(item.label) }}
          </button>
        </div>
        <p class="mt-3 hidden truncate px-3 text-[12px] text-muted md:block">
          Asmoday
        </p>
      </nav>

      <div class="min-w-0 flex-1">
    <p
      v-if="error"
      class="mb-4 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-xs fg-danger"
    >
      {{ error }}
    </p>

    <!-- 危险配置自检警告条（设计文档 3.5 / 9.3） -->
    <p
      v-for="issue in safetyIssues"
      :key="issue.code"
      class="mb-4 rounded-lg px-3 py-2 text-xs"
      :class="
        issue.level === 'error'
          ? 'border border-red-500/30 bg-red-500/10 fg-danger'
          : 'border border-amber-500/30 bg-amber-500/10 fg-warn'
      "
      :data-safety="issue.code"
    >
      {{ t(`settings.safety.${issue.code}`) }}
    </p>

    <!-- ================= 通用 ================= -->
    <div v-if="tab === 'general'" class="space-y-6">
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4">
          <p class="text-sm font-semibold text-ink">{{ t('settings.general.appearance') }}</p>
          <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.general.languageHint') }}</p>
        </div>
        <div class="grid gap-3 sm:grid-cols-2">
          <div>
            <span class="mb-1 block text-[12px] text-muted">{{ t('settings.general.theme') }}</span>
            <select
              :value="themeMode"
              class="h-10 w-full rounded-lg border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
              data-testid="theme-select"
              @change="setTheme(($event.target as HTMLSelectElement).value as ThemeMode)"
            >
              <option v-for="item in themes" :key="item.key" :value="item.key">
                {{ t(item.label) }}
              </option>
            </select>
          </div>
          <div>
            <span class="mb-1 block text-[12px] text-muted">{{
              t('settings.general.language')
            }}</span>
            <select
              :value="locale"
              class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
              @change="pickLocale(($event.target as HTMLSelectElement).value as Locale)"
            >
              <option v-for="item in SUPPORTED_LOCALES" :key="item" :value="item">
                {{ t(`common.language.${item}`) }}
              </option>
            </select>
          </div>
        </div>
      </div>

      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4 flex items-center justify-between gap-3">
          <p class="text-sm font-semibold text-ink">{{ t('settings.general.overview') }}</p>
          <button class="shrink-0 text-[12px] text-accent hover:underline" @click="tab = 'advanced'">
            {{ t('settings.advanced.form') }} →
          </button>
        </div>
        <div v-if="loading" class="space-y-2">
          <div v-for="i in 5" :key="i" class="skeleton h-8 rounded-lg" />
        </div>
        <div v-else class="overflow-hidden rounded-lg border border-line/60">
          <div
            v-for="(row, index) in summary"
            :key="row.label"
            class="flex items-center justify-between gap-4 px-3 py-2 text-sm"
            :class="index % 2 === 1 ? 'bg-elevated/40' : ''"
          >
            <span class="text-muted">{{ row.label }}</span>
            <span class="truncate font-mono text-[14px] text-ink">{{ row.value }}</span>
          </div>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-end gap-3">
        <p class="mr-auto text-[12px] text-muted">{{ t('settings.general.resetHint') }}</p>
        <button
          class="rounded-lg border border-line px-3 py-1.5 text-xs text-muted transition-colors hover:border-accent/50 hover:text-ink"
          @click="resetGeneral"
        >
          {{ t('settings.general.reset') }}
        </button>
      </div>
    </div>

    <!-- ================= 媒体 ================= -->
    <div v-else-if="tab === 'media'" class="space-y-6">
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4 flex items-center justify-between gap-3">
          <div>
            <p class="text-sm font-semibold text-ink">{{ t('settings.media.cache') }}</p>
            <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.media.cacheHint') }}</p>
          </div>
          <button
            class="shrink-0 rounded-lg border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50 disabled:opacity-50"
            :disabled="cacheBusy"
            @click="clearCache"
          >
            {{ cacheBusy ? t('settings.media.clearing') : t('settings.media.clear') }}
          </button>
        </div>
        <p class="text-xs text-muted">
          {{
            cache
              ? t('settings.media.cacheUsage', { size: formatSize(cache.bytes), files: cache.files })
              : '…'
          }}
          <span v-if="cache">
            · {{ t('settings.media.cacheLimit', { mb: cache.limit_mb, days: cache.max_age_days }) }}
          </span>
        </p>

        <div v-if="draft" class="mt-3 grid gap-3 sm:grid-cols-2">
          <label class="block">
            <span class="mb-1 block text-[12px] text-muted">{{ t('settings.media.thumbSize') }}</span>
            <input
              v-model.number="draft.media.thumb_cache_max_size_mb"
              type="number"
              min="16"
              class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
            />
          </label>
          <label class="block">
            <span class="mb-1 block text-[12px] text-muted">{{ t('settings.media.thumbAge') }}</span>
            <input
              v-model.number="draft.media.thumb_cache_max_age_days"
              type="number"
              min="1"
              class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
            />
          </label>
        </div>
      </div>

      <!-- 预生成缩略图（v4.9.11）：一次性把常用区渲好，之后浏览直接命中本地缓存 -->
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4 flex items-center justify-between gap-3">
          <div>
            <p class="text-sm font-semibold text-ink">{{ t('settings.media.preheat') }}</p>
            <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.media.preheatHint') }}</p>
          </div>
          <button
            class="shrink-0 rounded-lg border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50 disabled:opacity-50"
            :disabled="preheatBusy"
            data-testid="preheat-toggle"
            @click="preheatRunning ? stopPreheat() : startPreheat()"
          >
            {{
              preheatRunning
                ? t('settings.media.preheatStop')
                : t('settings.media.preheatStart')
            }}
          </button>
        </div>

        <div v-if="preheat && (preheat.is_running || preheat.total > 0)" class="space-y-2">
          <div class="h-1.5 overflow-hidden rounded-full bg-elevated">
            <div
              class="h-full rounded-full bg-accent transition-[width] duration-300"
              :style="{ width: `${preheatPercent}%` }"
            />
          </div>
          <p class="text-xs text-muted" data-testid="preheat-progress">
            {{
              t('settings.media.preheatProgress', {
                done: preheat.completed,
                total: preheat.total,
                failed: preheat.failed,
              })
            }}
          </p>
        </div>
        <p v-else class="text-xs text-muted">{{ t('settings.media.preheatIdle') }}</p>
      </div>

      <!-- 外部媒体工具：FFmpeg 路径，填了就用填的 -->
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4">
          <div class="flex flex-wrap items-center gap-2">
            <p class="text-sm font-semibold text-ink">{{ t('settings.media.tool') }}</p>
            <span
              class="rounded-full px-2 py-0.5 text-[11px]"
              :class="coverBadge.ok ? 'bg-emerald-500/15 fg-ok' : 'bg-elevated text-muted'"
              data-testid="cover-badge"
            >
              {{ coverBadge.text }}
            </span>
            <span
              v-if="webpAvailable !== null"
              class="rounded-full px-2 py-0.5 text-[11px]"
              :class="webpAvailable ? 'bg-sky-500/15 fg-info' : 'bg-elevated text-muted'"
              data-testid="webp-badge"
            >
              {{ webpAvailable ? t('settings.media.webpOn') : t('settings.media.webpOff') }}
            </span>
          </div>
          <p class="mt-1 truncate text-[11px] text-muted">{{ toolSourceLine }}</p>
        </div>

        <label class="block">
          <span class="mb-1 block text-[12px] text-muted">{{ t('settings.media.toolPath') }}</span>
          <div class="flex gap-2">
            <input
              v-if="draft"
              v-model="draft.media.ffmpeg_path"
              placeholder="/usr/bin/ffmpeg"
              class="min-w-0 flex-1 rounded-lg h-10 border border-line bg-elevated px-3 font-mono text-xs text-ink outline-none focus:border-accent"
            />
            <button
              class="shrink-0 rounded-lg border border-line px-3 py-1.5 text-xs text-ink transition-colors hover:border-accent/50 disabled:opacity-50"
              :disabled="toolTesting"
              @click="testTool"
            >
              {{ toolTesting ? t('settings.media.testing') : t('settings.media.test') }}
            </button>
          </div>
        </label>
        <p class="mt-2 text-[12px] text-muted">{{ t('settings.media.toolPathHint') }}</p>
      </div>

      <!-- 上传设置（数据库权威）：分块大小与失败重试次数，保存后热生效 -->
      <div class="rounded-xl border border-line p-4 sm:p-6" data-testid="upload-settings">
        <div class="mb-4">
          <p class="text-sm font-semibold text-ink">{{ t('settings.media.upload') }}</p>
          <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.media.uploadHint') }}</p>
        </div>
        <div v-if="uploadSettings" class="grid gap-3 sm:grid-cols-2">
          <label class="block">
            <span class="mb-1 block text-[12px] text-muted">
              {{ t('settings.media.uploadChunk') }}
            </span>
            <input
              v-model.number="uploadDraft.chunk_size_mb"
              type="number"
              min="0"
              step="1"
              class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
              data-testid="upload-chunk"
            />
            <span class="mt-1 block text-[11px] text-muted">
              {{ t('settings.media.uploadChunkHint') }}
            </span>
          </label>
          <label class="block">
            <span class="mb-1 block text-[12px] text-muted">
              {{ t('settings.media.uploadRetry') }}
            </span>
            <input
              v-model.number="uploadDraft.retry_count"
              type="number"
              min="0"
              max="20"
              step="1"
              class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
              data-testid="upload-retry"
            />
            <span class="mt-1 block text-[11px] text-muted">
              {{ t('settings.media.uploadRetryHint') }}
            </span>
          </label>
        </div>
        <p v-else class="text-xs text-muted">…</p>
        <div class="mt-4 flex items-center justify-end gap-2">
          <p class="mr-auto text-[12px] text-muted">{{ t('settings.media.uploadStored') }}</p>
          <button
            class="h-9 rounded-lg bg-accent px-4 text-xs text-white disabled:opacity-50"
            :disabled="uploadSaving || !uploadSettings || !uploadDirty"
            data-testid="upload-save"
            @click="saveUploadSettings"
          >
            {{ uploadSaving ? t('settings.media.uploadSaving') : t('settings.media.uploadSave') }}
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-end gap-2">
        <p class="mr-auto text-[12px] text-muted">{{ t('settings.media.resetHint') }}</p>
        <button
          class="rounded-lg border border-line px-3 py-2 text-xs text-muted transition-colors hover:border-accent/50 hover:text-ink"
          @click="resetMedia"
        >
          {{ t('settings.media.reset') }}
        </button>
        <button
          class="h-9 rounded-lg bg-accent px-4 text-xs text-white disabled:opacity-50"
          :disabled="saving"
          @click="saveForm()"
        >
          {{ t('common.action.save') }}
        </button>
      </div>
    </div>

    <!-- ================= 安全 ================= -->
    <div v-else-if="tab === 'security'" class="space-y-6">
      <p
        v-if="securityError"
        class="rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-xs fg-danger"
      >
        {{ securityError }}
      </p>

      <!-- 两栏：左「账号与数据」，右「客户端凭据」。
           xl 以下回落单列——密码三连框在 2×400px 里会被挤扁。 -->
      <div class="grid gap-6 xl:grid-cols-2 xl:items-start">
      <div class="space-y-6">
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4">
          <p class="text-sm font-semibold text-ink">{{ t('settings.security.password') }}</p>
          <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.security.hint') }}</p>
        </div>
        <div class="grid gap-3">
          <PasswordInput
            v-model="currentPassword"
            :placeholder="t('settings.security.current')"
            class="h-10 rounded-lg border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
          />
          <PasswordInput
            v-model="nextPassword"
            :placeholder="t('settings.security.next')"
            class="h-10 rounded-lg border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
          />
          <PasswordInput
            v-model="confirmPassword"
            :placeholder="t('settings.security.confirm')"
            class="h-10 rounded-lg border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
          />
        </div>
        <div class="mt-3 flex justify-end">
          <button
            class="h-9 rounded-lg bg-accent px-4 text-xs text-white disabled:opacity-50"
            :disabled="securityBusy"
            @click="changePassword"
          >
            {{ t('settings.security.submit') }}
          </button>
        </div>
      </div>

      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="mb-4 flex items-center gap-2">
          <p class="text-sm font-semibold text-ink">{{ t('settings.security.totp') }}</p>
          <span
            class="rounded-full px-2 py-0.5 text-[11px]"
            :class="totpEnabled ? 'bg-emerald-500/15 fg-ok' : 'bg-elevated text-muted'"
          >
            {{ totpEnabled ? t('settings.security.totpOn') : t('settings.security.totpOff') }}
          </span>
        </div>

        <template v-if="!totpEnabled">
          <p class="mb-2 text-[12px] text-muted">{{ t('settings.security.totpHint') }}</p>
          <button class="rounded-md border border-line px-3 py-1.5 text-xs text-ink" @click="startTotp">
            {{ t('settings.security.totpGenerate') }}
          </button>
          <div v-if="totpSecret" class="mt-3 space-y-3">
            <!-- 二维码恒为白底：深色主题下也能扫，别跟着主题反色 -->
            <div
              v-if="totpQr"
              data-testid="totp-qr"
              class="w-fit rounded-lg bg-white p-3 shadow-sm [&>svg]:block [&>svg]:h-[200px] [&>svg]:w-[200px]"
              v-html="totpQr"
            ></div>
            <p v-if="totpQr" class="text-[12px] text-muted">{{ t('settings.security.totpScanHint') }}</p>
            <p class="font-mono text-xs break-all text-ink">{{ totpSecret }}</p>
            <p class="font-mono text-[11px] break-all text-muted">{{ totpUri }}</p>
            <div class="flex gap-2">
              <input
                v-model="totpCode"
                maxlength="6"
                :placeholder="t('settings.security.totpCode')"
                class="w-32 rounded-lg border border-line bg-elevated px-2 py-1.5 text-center text-sm tracking-[0.25em] text-ink outline-none focus:border-accent"
              />
              <button class="h-10 rounded-md bg-accent px-4 text-xs text-white" @click="enableTotp">
                {{ t('settings.security.totpEnable') }}
              </button>
            </div>
          </div>
        </template>

        <template v-else>
          <p class="mb-2 text-[12px] text-muted">{{ t('settings.security.recoveryHint') }}</p>
          <div class="flex flex-wrap items-center gap-2">
            <PasswordInput
              v-model="disablePassword"
              :placeholder="t('settings.security.totpDisablePlaceholder')"
              class="w-48 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs text-ink outline-none focus:border-accent"
            />
            <input
              v-model="disableCode"
              :placeholder="t('settings.security.totpDisableCodePlaceholder')"
              class="w-48 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs text-ink outline-none focus:border-accent"
              data-testid="totp-disable-code"
            />
            <button
              class="rounded-md border border-red-500/40 px-3 py-1.5 text-xs fg-danger"
              @click="disableTotp"
            >
              {{ t('settings.security.totpDisable') }}
            </button>
          </div>
        </template>

        <!-- 一次性恢复码：开启成功当帧展示，关掉就再也拿不回来 -->
        <div
          v-if="recoveryCodes.length"
          class="mt-3 rounded-lg border border-amber-500/40 bg-amber-500/10 p-3"
          data-testid="recovery-codes"
        >
          <p class="text-xs font-medium fg-warn">{{ t('settings.security.recoveryTitle') }}</p>
          <p class="mt-1 text-[12px] leading-relaxed text-muted">
            {{ t('settings.security.recoveryHint') }}
          </p>
          <div class="mt-2 grid grid-cols-2 gap-x-4 gap-y-1 font-mono text-[12px] text-ink sm:grid-cols-3">
            <span v-for="code in recoveryCodes" :key="code">{{ code }}</span>
          </div>
          <div class="mt-2 flex items-center gap-2">
            <button
              class="rounded-md border border-line px-2.5 py-1 text-[12px] text-ink"
              @click="copyRecoveryCodes"
            >
              {{ t('settings.security.recoveryCopy') }}
            </button>
            <button
              class="rounded-md px-2.5 py-1 text-[12px] text-muted hover:text-ink"
              @click="recoveryCodes = []"
            >
              {{ t('settings.security.recoveryDone') }}
            </button>
          </div>
        </div>
      </div>

      <div class="rounded-xl border border-line p-4 sm:p-6">
        <div class="flex flex-wrap items-center justify-between gap-3">
          <div class="min-w-0">
            <p class="text-sm font-semibold text-ink">
              {{ t('settings.security.backupTitle') }}
            </p>
            <p class="mt-1 text-[12px] leading-relaxed text-muted">
              {{ t('settings.security.backupHint') }}
            </p>
          </div>
          <button
            class="flex h-10 shrink-0 items-center gap-1.5 rounded-md border border-line px-4 text-xs text-ink transition-colors hover:border-accent/60 disabled:opacity-50"
            :disabled="backupBusy"
            data-testid="download-backup"
            @click="downloadBackup"
          >
            <AppIcon name="download" :size="13" />
            {{ backupBusy ? t('settings.security.backupBusy') : t('settings.security.backupNow') }}
          </button>
        </div>

        <!-- 高敏确认（仅备份）：需要时展开，15 分钟内免重复输入 -->
        <div v-if="backupVerifyVisible" class="mt-3 flex flex-wrap items-center gap-2">
          <PasswordInput
            v-model="backupPassword"
            :placeholder="t('settings.security.verifyPlaceholder')"
            class="w-48 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs text-ink outline-none focus:border-accent"
            data-testid="backup-verify-password"
            @keyup.enter="confirmBackupVerify"
          />
          <button
            class="rounded-md bg-accent px-3 py-1.5 text-xs text-white disabled:opacity-50"
            :disabled="backupVerifyBusy || !backupPassword"
            data-testid="backup-verify-confirm"
            @click="confirmBackupVerify"
          >
            {{ backupVerifyBusy ? t('settings.security.verifyBusy') : t('settings.security.verifyConfirm') }}
          </button>
          <span class="text-[12px] text-muted">{{ t('settings.security.verifyHint') }}</span>
        </div>
      </div>
      </div>

      <div class="space-y-6">
      <!-- WebDAV 令牌 -->
      <div class="rounded-xl border border-line p-4 sm:p-6">
        <p class="mb-3 text-sm font-semibold text-ink">
          {{ t('settings.security.davUrl') }}
        </p>
        <!-- 挂载点选择：仅一个时自动选中并隐藏下拉（设计文档 6.6 设置页联动） -->
        <select
          v-if="davMounts.length > 1"
          v-model="selectedMountId"
          data-testid="dav-mount-select"
          class="mb-2 w-full rounded-md border border-line bg-elevated px-3 py-2 text-xs text-ink"
        >
          <option v-for="m in davMounts" :key="m.id" :value="m.id">
            {{ m.name }}{{ m.readonly ? `（${t('settings.security.davReadonly')}）` : '' }}
          </option>
        </select>
        <div class="mb-2 flex items-center gap-2">
          <input
            type="text"
            readonly
            :value="davUrl"
            :disabled="!davUrl"
            :placeholder="
              davMountsLoaded && !davMounts.length ? t('settings.security.davNoMounts') : ''
            "
            :title="davUrl"
            data-testid="dav-url-input"
            class="min-w-0 flex-1 cursor-text truncate rounded-md bg-elevated px-3 py-2 font-mono text-xs text-ink disabled:cursor-not-allowed disabled:text-muted"
          />
          <button
            class="grid h-10 w-10 shrink-0 place-items-center rounded-md border transition-colors disabled:cursor-not-allowed disabled:opacity-50"
            :class="
              davCopied
                ? 'border-emerald-500/40 fg-ok'
                : 'border-line text-muted hover:text-ink'
            "
            :disabled="!davUrl"
            :title="davCopied ? t('settings.security.davCopied') : t('settings.security.copyDav')"
            data-testid="copy-dav-url"
            @click="copyDavUrl"
          >
            <AppIcon :name="davCopied ? 'check' : 'copy'" :size="14" />
          </button>
        </div>
        <p class="text-[12px] leading-relaxed text-muted">{{ t('settings.security.davHint') }}</p>
      </div>

      <div class="rounded-xl border border-line p-4 sm:p-6">
        <p class="mb-4 text-sm font-semibold text-ink">
          {{ t('settings.security.createToken') }}
        </p>
        <div class="flex flex-wrap items-center gap-4">
          <input
            v-model="tokenName"
            :placeholder="t('settings.security.tokenName')"
            class="h-10 w-40 rounded-lg border border-line bg-elevated px-3 text-xs text-ink outline-none focus:border-accent"
          />
          <label class="flex items-center gap-1 text-[12px] text-muted">
            <input v-model="tokenReadonly" type="checkbox" /> {{ t('settings.security.readonly') }}
          </label>
          <label class="flex items-center gap-1 text-[12px] text-muted">
            {{ t('settings.security.tokenScope') }}
            <select
              v-model="tokenMountId"
              class="h-10 max-w-40 rounded border border-line bg-elevated px-2 text-xs text-ink outline-none focus:border-accent"
              data-testid="token-scope"
            >
              <option value="">{{ t('settings.security.tokenScopeAll') }}</option>
              <option v-for="mount in davMounts" :key="mount.id" :value="mount.id">
                {{ mount.name }}
              </option>
            </select>
          </label>
          <label class="flex items-center gap-1 text-[12px] text-muted">
            {{ t('settings.security.tokenDays') }}
            <input
              v-model.number="tokenDays"
              type="number"
              min="0"
              class="h-10 w-16 rounded border border-line bg-elevated px-2 text-xs text-ink outline-none focus:border-accent"
            />
            {{ t('settings.security.tokenDaysUnit') }}
          </label>
          <button class="h-10 rounded-md bg-accent px-4 text-xs text-white" @click="createToken">
            {{ t('settings.security.generate') }}
          </button>
        </div>

        <div v-if="newToken" class="mt-3 rounded-lg border border-amber-500/40 bg-amber-500/10 p-3">
          <p class="mb-1 text-[12px] font-medium fg-warn">
            {{ t('settings.security.tokenOnce') }}
          </p>
          <p class="font-mono text-xs break-all text-ink select-all">{{ newToken }}</p>
        </div>
      </div>

      <div class="overflow-hidden rounded-xl border border-line">
        <!-- 表头与数据列严格对齐，行高统一 h-12（8.4.2） -->
        <div
          class="flex h-10 items-center gap-4 border-b border-line bg-elevated/60 px-4 text-[12px] font-medium text-muted"
        >
          <span class="min-w-0 flex-1">{{ t('settings.security.colName') }}</span>
          <span class="w-14 shrink-0 text-center">{{ t('settings.security.colPerm') }}</span>
          <span class="w-24 shrink-0 text-right">{{ t('settings.security.colExpiry') }}</span>
          <span class="w-6 shrink-0"></span>
        </div>
        <div
          v-for="(token, index) in tokens"
          :key="token.id"
          class="flex h-12 items-center gap-4 px-4 text-xs"
          :class="index % 2 === 1 ? 'bg-elevated/40' : ''"
        >
          <span class="min-w-0 flex-1 truncate text-ink">
            {{ token.name }}
            <span
              v-if="token.mount_id"
              class="ml-1 rounded bg-elevated px-1.5 py-0.5 text-[11px] text-muted"
              >{{ token.mount_id }}</span
            >
          </span>
          <span class="w-14 shrink-0 rounded bg-elevated px-1.5 py-0.5 text-center text-[11px] text-muted">
            {{ token.readonly ? t('settings.security.readonly') : t('settings.security.readwrite') }}
          </span>
          <span class="w-24 shrink-0 text-right text-[12px] text-muted">{{
            formatExpiry(token.expires_at)
          }}</span>
          <!-- 危险操作固定在行末，hover 变红（8.4.2） -->
          <button
            class="flex w-6 shrink-0 justify-end text-muted transition-colors hover:text-red-500"
            :title="t('settings.security.deleteToken')"
            @click="deleteToken(token.id)"
          >
            <AppIcon name="close" :size="14" />
          </button>
        </div>
        <p v-if="!tokens.length" class="px-4 py-3 text-[12px] text-muted">
          {{ t('settings.security.tokenEmpty') }}
        </p>
      </div>

      <p
        v-if="tokenError"
        class="rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-xs fg-danger"
      >
        {{ tokenError }}
      </p>

      <div class="rounded-xl border border-line p-6 text-[12px] leading-relaxed text-muted">
        <p class="mb-1 font-medium text-ink">{{ t('settings.security.forgotTitle') }}</p>
        {{ t('settings.security.forgotBody') }}
        <code class="rounded bg-elevated px-1 py-0.5">asmoday --reset-password</code>
        {{ t('settings.security.forgotBody2') }}
      </div>
      </div>
      </div>
    </div>

    <!-- ================= 高级 ================= -->
    <!-- ================= 用户管理（仅管理员，v4.9.24） ================= -->
    <div v-else-if="tab === 'advanced'" class="space-y-6">
      <div class="flex flex-wrap items-center gap-2">
        <div class="flex items-center rounded-lg border border-line p-0.5 text-xs">
          <button
            class="rounded px-2.5 py-1 transition-colors"
            :class="configMode === 'form' ? 'bg-accent-soft text-accent' : 'text-muted hover:text-ink'"
            @click="switchMode('form')"
          >
            {{ t('settings.advanced.form') }}
          </button>
          <button
            class="rounded px-2.5 py-1 transition-colors"
            :class="configMode === 'source' ? 'bg-accent-soft text-accent' : 'text-muted hover:text-ink'"
            @click="switchMode('source')"
          >
            {{ t('settings.advanced.source') }}
          </button>
        </div>
        <span class="text-[12px] text-muted">
          {{
            configMode === 'form'
              ? t('settings.advanced.formHint')
              : t('settings.advanced.sourceHint')
          }}
        </span>

        <button
          v-if="configMode === 'form'"
          class="ml-auto flex items-center gap-1.5 h-10 rounded-md bg-accent px-4 text-xs text-white disabled:opacity-50"
          :disabled="saving"
          data-testid="settings-save"
          @click="saveForm()"
        >
          <AppIcon name="save" :size="13" />
          {{ t('settings.advanced.save') }}
        </button>
        <button
          v-else
          class="ml-auto flex items-center gap-1.5 h-10 rounded-md bg-accent px-4 text-xs text-white disabled:opacity-50"
          :disabled="saving || !rawDirty"
          @click="saveRaw"
        >
          <AppIcon name="save" :size="13" />
          {{ t('settings.advanced.write') }}
        </button>
      </div>

      <!-- 表单模式 -->
      <div v-if="configMode === 'form' && draft" class="space-y-6">
        <div class="rounded-xl border border-line p-4 sm:p-6">
          <div class="mb-4">
            <p class="text-sm font-semibold text-ink">{{ t('settings.advanced.server') }}</p>
            <p class="mt-0.5 text-[12px] text-muted">{{ t('settings.advanced.portHint') }}</p>
          </div>
          <div class="grid gap-3 sm:grid-cols-2">
            <label class="block">
              <span class="mb-1 block text-[12px] text-muted">{{ t('settings.advanced.port') }}</span>
              <input
                v-model.number="draft.server.port"
                type="number"
                min="1"
                max="65535"
                class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
              />
            </label>
            <label class="block">
              <span class="mb-1 block text-[12px] text-muted">{{ t('settings.advanced.baseUrl') }}</span>
              <input
                v-model="draft.server.proxy.base_url"
                class="w-full rounded-lg h-10 border border-line bg-elevated px-3 text-sm text-ink outline-none focus:border-accent"
                :placeholder="t('settings.advanced.baseUrlPlaceholder')"
              />
            </label>
          </div>
          <label class="mt-3 flex items-center gap-2 text-xs text-muted">
            <input v-model="draft.server.proxy.trust_proxy_headers" type="checkbox" />
            {{ t('settings.advanced.trustProxy') }}
          </label>
        </div>

        <p class="rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[12px] fg-warn">
          {{ t('settings.advanced.protected') }}
        </p>

        <div class="rounded-xl border border-line p-4 sm:p-6">
          <div class="mb-4 flex items-center justify-between">
            <p class="text-sm font-semibold text-ink">
              {{ t('settings.advanced.mounts') }}
            </p>
            <button class="text-[12px] text-accent hover:underline" @click="addMount">
              + {{ t('settings.advanced.add') }}
            </button>
          </div>
          <p class="mb-2 text-[12px] text-muted">
            {{ t('settings.advanced.mountsHint') }}
          </p>
          <label class="mt-3 flex items-start gap-2 text-xs text-ink">
            <input v-model="draft.system.follow_symlinks" type="checkbox" class="mt-0.5" />
            <span>
              {{ t('settings.advanced.followSymlinks') }}
              <span class="mt-1 block text-[12px] text-muted">
                {{ t('settings.advanced.followSymlinksHint') }}
              </span>
            </span>
          </label>
          <div
            v-for="(mount, index) in draft.system.mounts"
            :key="index"
            class="mb-2 flex items-center gap-2"
          >
            <input
              v-model="mount.name"
              :placeholder="mountNameHint(mount.path)"
              data-testid="mount-name"
              class="w-36 shrink-0 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs text-ink outline-none focus:border-accent"
            />
            <input
              v-model="mount.path"
              :placeholder="t('settings.advanced.mountPath')"
              data-testid="mount-path"
              class="min-w-0 flex-1 rounded-lg border border-line bg-elevated px-2 py-1.5 font-mono text-xs text-ink outline-none focus:border-accent"
            />
            <label
              class="flex shrink-0 cursor-pointer items-center gap-1 text-[12px] text-muted"
              :title="t('settings.advanced.mountReadonlyHint')"
            >
              <input v-model="mount.readonly" type="checkbox" data-testid="mount-readonly" />
              {{ t('settings.advanced.mountReadonly') }}
            </label>
            <button
              class="shrink-0 text-muted hover-danger"
              :title="t('settings.advanced.remove')"
              @click="removeMount(index)"
            >
              <AppIcon name="close" :size="14" />
            </button>
          </div>
        </div>

        <div class="rounded-xl border border-line p-4 sm:p-6">
          <div class="mb-4 flex items-center justify-between">
            <p class="text-sm font-semibold text-ink">
              {{ t('settings.advanced.services') }}
            </p>
            <button
              class="text-[12px] text-accent hover:underline"
              data-testid="service-add"
              @click="addService"
            >
              + {{ t('settings.advanced.add') }}
            </button>
          </div>
          <p v-if="!draft.services.length" class="text-[12px] text-muted">
            {{ t('settings.advanced.servicesHint') }}
          </p>
          <div
            v-for="(service, index) in draft.services"
            :key="serviceRows[index]?.uid ?? index"
            class="mb-3 space-y-2 rounded-lg border border-line/60 p-3"
            data-testid="service-row"
          >
            <div class="flex gap-2">
              <input
                v-model="service.id"
                :placeholder="t('settings.advanced.serviceId')"
                :aria-label="t('settings.advanced.serviceId')"
                :class="serviceIssues[index] ? 'border-red-500/70' : 'border-line'"
                class="w-32 rounded-lg border bg-elevated px-2 py-1.5 font-mono text-xs text-ink outline-none focus:border-accent"
                data-testid="service-id"
              />
              <input
                v-model="service.name"
                :placeholder="t('settings.advanced.serviceName')"
                class="w-32 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs text-ink outline-none focus:border-accent"
                data-testid="service-name"
              />
              <ServiceTargetInput v-model="service.target_url" />
              <button
                type="button"
                class="text-muted hover-danger"
                :title="t('settings.advanced.remove')"
                data-testid="service-remove"
                @click="removeService(index)"
              >
                <AppIcon name="close" :size="14" />
              </button>
            </div>

            <!-- id 是永久 URL：常驻预览 + 复制，改动时行内讲清断链后果 -->
            <div class="flex flex-wrap items-center gap-2 text-[11px]">
              <span class="text-muted">{{ t('settings.advanced.proxyUrl') }}</span>
              <code
                class="rounded bg-elevated px-1.5 py-0.5 font-mono text-ink"
                data-testid="service-proxy-path"
              >{{ proxyPath(service) }}</code>
              <button
                type="button"
                class="text-accent hover:underline"
                data-testid="service-copy-url"
                @click="copyProxyUrl(service)"
              >
                {{ t('settings.advanced.copyUrl') }}
              </button>
              <span v-if="idChanged(index)" class="fg-warn" data-testid="service-id-changed">
                {{ t('settings.advanced.idChanged', { old: serviceRows[index]?.savedId, id: service.id.trim() }) }}
              </span>
              <span v-if="serviceIssues[index]" class="fg-danger" data-testid="service-issue">
                {{ serviceIssues[index] }}
              </span>
            </div>

            <div class="flex flex-wrap items-center gap-3 text-[12px] text-muted">
              <!-- 图标：可视化宫格选择（v4.9.70），不再是英文标识符下拉 -->
              <div class="flex items-center gap-1">
                <span>{{ t('settings.advanced.serviceIcon') }}</span>
                <IconPicker
                  :model-value="service.icon ?? ''"
                  :default-label="t('settings.advanced.iconDefault')"
                  :aria-label="t('settings.advanced.serviceIcon')"
                  @update:model-value="service.icon = $event"
                />
              </div>
              <label class="flex items-center gap-1">
                <input v-model="service.rewrite_html" type="checkbox" />
                {{ t('settings.advanced.rewriteHtml') }}
              </label>
              <label class="flex items-center gap-1">
                <input v-model="service.insecure_skip_verify" type="checkbox" />
                {{ t('settings.advanced.insecure') }}
              </label>
              <!-- strip_prefix 是死开关：后端路由天然剥离，运行时从不读取；
                   字段保留在 draft 里仅为兼容存量 config.toml，不再给 UI -->
            </div>

            <!-- 注入头：可增删的键值行（原来只露出第一对，改一次就静默丢掉其余的） -->
            <div class="space-y-1.5 border-t border-line/50 pt-2" data-testid="service-headers">
              <div class="flex items-center gap-2 text-[11px] text-muted">
                <span>{{ t('settings.advanced.headers') }}</span>
                <button
                  type="button"
                  class="text-accent hover:underline"
                  data-testid="service-add-header"
                  @click="addHeaderRow(index)"
                >
                  + {{ t('settings.advanced.addHeader') }}
                </button>
              </div>
              <p v-if="!serviceRows[index]?.headers.length" class="text-[11px] text-muted">
                {{ t('settings.advanced.noHeaders') }}
              </p>
              <div
                v-for="row in serviceRows[index]?.headers ?? []"
                :key="row.uid"
                class="flex gap-2"
                data-testid="service-header-row"
              >
                <input
                  v-model="row.name"
                  :placeholder="t('settings.advanced.headerName')"
                  class="w-48 rounded border border-line bg-elevated px-2 py-1 font-mono text-[12px] text-ink outline-none focus:border-accent"
                  data-testid="service-header-name"
                />
                <input
                  v-model="row.value"
                  :placeholder="t('settings.advanced.headerValue')"
                  class="min-w-0 flex-1 rounded border border-line bg-elevated px-2 py-1 font-mono text-[12px] text-ink outline-none focus:border-accent"
                  data-testid="service-header-value"
                />
                <button
                  type="button"
                  class="text-muted hover-danger"
                  :title="t('settings.advanced.removeHeader')"
                  data-testid="service-remove-header"
                  @click="removeHeaderRow(index, row.uid)"
                >
                  <AppIcon name="close" :size="12" />
                </button>
              </div>
            </div>
          </div>
        </div>

        <p class="text-[12px] text-muted">{{ t('settings.advanced.resetHint') }}</p>
      </div>

      <!-- 源码模式：按视口高度自适应，避免 420px 固定高在桌面端只剩一条缝（8.4.1） -->
      <div v-else class="overflow-hidden rounded-xl border border-line">
        <div
          v-if="rawLoading"
          class="grid h-[min(72vh,760px)] place-items-center text-sm text-muted"
        >
          {{ t('settings.advanced.loadingRaw') }}
        </div>
        <div v-else class="flex h-[min(72vh,760px)] min-h-[420px] flex-col">
          <div class="flex h-9 shrink-0 items-center justify-end border-b border-line bg-panel px-2">
            <EditorMenu />
          </div>
          <CodeEditor
            :content="rawText"
            language="toml"
            :dark="isDark"
            class="min-h-0 flex-1"
            @change="onRawChange"
          />
        </div>
      </div>
    </div>
      </div>
    </div>

    <Transition name="fade">
      <div
        v-if="toast"
        class="pointer-events-none fixed bottom-6 left-1/2 z-50 -translate-x-1/2 rounded-full border border-line bg-panel px-4 py-2 text-xs text-ink shadow-lg"
      >
        {{ toast }}
      </div>
    </Transition>
  </section>
</template>
