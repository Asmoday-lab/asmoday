import { useStorage } from '@vueuse/core'
import { defineStore } from 'pinia'
import { computed, ref, watch } from 'vue'

export type TerminalStatus = 'connecting' | 'ready' | 'closed' | 'error'

export interface TerminalTab {
  id: string
  title: string
  cwd: string
  /** 后端会话 id，重连时带上即可原地恢复 */
  sessionId: string | null
  status: TerminalStatus
  /** 纯净模式：跳过 profile/rc（设计文档 3.3.7，救急用） */
  noProfile: boolean
  /** 服务端平台（windows/unix），决定是否显示「修复乱码」入口 */
  platform: string
}

/** 纯净模式的默认值跨会话记住：用户一旦为了救急打开，下次还按这个来 */
const SAFE_MODE_KEY = 'asmoday.terminal.noProfile'

/**
 * 纯净模式默认值。
 *
 * 历史值是字符串 `'1'` / `'0'`（早期直接读写 localStorage），
 * 这里用自定义 serializer 保持兼容——改成布尔序列化会把老用户的设置读丢。
 */
const safeModeDefault = useStorage(SAFE_MODE_KEY, false, undefined, {
  serializer: {
    read: (raw: string) => raw === '1',
    write: (value: boolean) => (value ? '1' : '0'),
  },
})

export function saveSafeModeDefault(value: boolean) {
  safeModeDefault.value = value
}

/**
 * 标签页持久化到 sessionStorage（2026-12-03 会话累积反馈）。
 *
 * 以前标签（含 session_id）只活在模块级 store 里：刷新页面 / 手机切后台被
 * 系统回收后标签全丢，再进终端就是全新会话——旧会话没人认领，只能等
 * idle_kill_seconds 兜底，「活动会话」面板里一排 0 连接的僵尸。
 * sessionStorage 按浏览器标签页隔离（新开标签不会有串味问题），刷新后原地
 * 重连；会话真被后端回收了也只是 attach 失败按新会话走，行为不变。
 */
const PERSIST_KEY = 'asmoday.terminal.tabs.v1'

interface PersistedState {
  seq: number
  activeId: string
  tabs: TerminalTab[]
}

function loadPersisted(): PersistedState | null {
  try {
    const raw = sessionStorage.getItem(PERSIST_KEY)
    if (!raw) return null
    const parsed = JSON.parse(raw) as PersistedState
    if (!Array.isArray(parsed.tabs) || typeof parsed.activeId !== 'string') return null
    // 只认合法字段形状；status 一律回到 connecting（由 Pane 的连接流程驱动）
    const tabs = parsed.tabs
      .filter(
        (tab) =>
          typeof tab?.id === 'string' &&
          typeof tab?.cwd === 'string' &&
          typeof tab?.noProfile === 'boolean',
      )
      .map((tab) => ({
        ...tab,
        status: 'connecting' as TerminalStatus,
        platform: '',
      }))
    return { seq: Number(parsed.seq) || tabs.length, activeId: parsed.activeId, tabs }
  } catch {
    return null
  }
}

function basename(path: string): string {
  if (!path) return '~'
  const parts = path.split('/').filter(Boolean)
  return parts[parts.length - 1] ?? path
}

export const useTerminalStore = defineStore('terminal', () => {
  const restored = loadPersisted()
  const tabs = ref<TerminalTab[]>(restored?.tabs ?? [])
  const activeId = ref(restored?.activeId ?? '')
  let seq = restored?.seq ?? 0

  const active = computed(() => tabs.value.find((tab) => tab.id === activeId.value) ?? null)

  watch(
    [tabs, activeId],
    () => {
      try {
        sessionStorage.setItem(
          PERSIST_KEY,
          JSON.stringify({ seq, activeId: activeId.value, tabs: tabs.value }),
        )
      } catch {
        /* 隐私模式 / 配额满：持久化失败不影响使用 */
      }
    },
    { deep: true },
  )

  function openTab(cwd: string, title?: string) {
    const id = `tab-${++seq}`
    tabs.value.push({
      id,
      title: title ?? basename(cwd),
      cwd,
      sessionId: null,
      status: 'connecting',
      noProfile: safeModeDefault.value,
      platform: '',
    })
    activeId.value = id
    return id
  }

  function closeTab(id: string) {
    const index = tabs.value.findIndex((tab) => tab.id === id)
    if (index === -1) return
    tabs.value.splice(index, 1)
    if (activeId.value === id) {
      const next = tabs.value[index] ?? tabs.value[index - 1] ?? tabs.value[0]
      activeId.value = next?.id ?? ''
    }
  }

  function setActive(id: string) {
    activeId.value = id
  }

  function updateTab(id: string, patch: Partial<TerminalTab>) {
    const tab = tabs.value.find((item) => item.id === id)
    if (tab) Object.assign(tab, patch)
  }

  return { tabs, activeId, active, openTab, closeTab, setActive, updateTab }
})
