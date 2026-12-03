/**
 * 主题切换（设计文档 8.2）。
 *
 * 三态：`light` / `dark` / `system`（默认 `system`）。直接操作原生
 * `<html data-theme>` + `color-scheme`，绕开框架渲染延迟；状态在模块级共享，
 * 任意组件调用 useTheme() 都拿到同一份。
 *
 * - 偏好存 localStorage 的 `asmoday.theme`（存三态原值，不存解析后的色）
 *   —— 用 `useStorage` 双向绑定，写入自动落盘；
 * - `system` 时用 `useMediaQuery` 跟随系统深浅色变化，无需刷新（8.2）；
 * - 首屏防白屏由 index.html 里的内联脚本负责，这里只处理运行期。
 */

import { useMediaQuery, useStorage } from '@vueuse/core'
import { computed, watch } from 'vue'

export type ThemeMode = 'light' | 'dark' | 'system'
/** 实际生效的两态 */
export type ResolvedTheme = 'light' | 'dark'

const STORAGE_KEY = 'asmoday.theme'

/**
 * 存储里还没有偏好时的初值：永远是 `system`（跟随系统，见设计文档 8.2）。
 *
 * 不能读首屏内联脚本写下的 `<html data-theme>` —— 那是 **resolved 后的两态**
 * （system + 系统浅色 → light），把它当偏好存回去会把「跟随系统」永久锁成
 * 「浅色」，设置页也就再也不显示 system 了。首屏脚本负责无闪屏地画一遍，
 * 这里只负责恢复用户真正存过的三态偏好；没有就是 system。
 */
function initialMode(): ThemeMode {
  if (typeof localStorage !== 'undefined') {
    try {
      const stored = localStorage.getItem(STORAGE_KEY)
      if (stored === 'light' || stored === 'dark' || stored === 'system') return stored
    } catch {
      /* localStorage 不可用（隐私模式等）：退回 system */
    }
  }
  return 'system'
}

const mode = useStorage<ThemeMode>(STORAGE_KEY, initialMode())
const systemDark = useMediaQuery('(prefers-color-scheme: dark)')

const resolved = computed<ResolvedTheme>(() =>
  mode.value === 'system' ? (systemDark.value ? 'dark' : 'light') : mode.value,
)

function paint(next: ResolvedTheme) {
  const root = document.documentElement
  if (next === 'light') root.setAttribute('data-theme', 'light')
  else root.removeAttribute('data-theme')
  root.style.colorScheme = next
}

// 任何来源的变化（用户点击 / 系统切换）都只走这一处副作用
watch(resolved, paint, { immediate: true })

/** 循环顺序：light → dark → system → light（8.2 侧边栏按钮） */
const CYCLE: ThemeMode[] = ['light', 'dark', 'system']

export function useTheme() {
  const toggle = () => {
    mode.value = resolved.value === 'dark' ? 'light' : 'dark'
  }

  const cycle = () => {
    const index = CYCLE.indexOf(mode.value)
    mode.value = CYCLE[(index + 1) % CYCLE.length]
  }

  const setTheme = (next: ThemeMode) => {
    mode.value = next
  }

  return {
    mode,
    resolved,
    isDark: computed(() => resolved.value === 'dark'),
    toggle,
    cycle,
    setTheme,
  }
}
