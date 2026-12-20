/**
 * 工具栏轻量锚定浮层（SortMenu / IconPicker 共用）。
 *
 * 浮层 `fixed` + 运行时算位置再 Teleport 到 body：触发按钮可能在窄屏贴边，
 * `absolute right-0` 会把菜单推出视口，留在父容器里又会被 overflow 裁掉。
 * 定位规则：优先右对齐触发按钮，贴边夹回视口内；下方放不下就翻到按钮上方。
 *
 * 关闭时机：点击外部、Esc（并阻止继续冒泡）、滚动 / 缩放（fixed 会和按钮错位）。
 * 不压 useBackClose 哨兵：属于「一闪即收」的轻量菜单，物理返回键离开页面是预期行为。
 */
import { nextTick, onBeforeUnmount, onMounted, ref, type Ref } from 'vue'

export interface AnchorPopoverOptions {
  /** 外层包裹元素（点击判定「菜单内」用） */
  wrapEl: Ref<HTMLElement | null>
  /** 触发按钮 */
  triggerEl: Ref<HTMLElement | null>
  /** 浮层面板 */
  panelEl: Ref<HTMLElement | null>
  /** 浮层宽度（px） */
  width: number
  /** 估算高度（px），用于判定下方是否放得下；可传函数以跟随 props */
  estimatedHeight: number | (() => number)
  /** 与触发按钮的间距（px），默认 4 */
  gap?: number
}

export function useAnchorPopover(options: AnchorPopoverOptions) {
  const { wrapEl, triggerEl, panelEl } = options
  const gap = options.gap ?? 4
  const open = ref(false)
  const panelStyle = ref<Record<string, string>>({})

  function place() {
    const trigger = triggerEl.value?.getBoundingClientRect()
    if (!trigger) return
    const maxLeft = window.innerWidth - options.width - 8
    const left = Math.min(Math.max(8, trigger.right - options.width), Math.max(8, maxLeft))
    const below = trigger.bottom + gap
    const estimated =
      typeof options.estimatedHeight === 'function'
        ? options.estimatedHeight()
        : options.estimatedHeight
    const top =
      below + estimated > window.innerHeight
        ? Math.max(8, trigger.top - gap - estimated)
        : below
    panelStyle.value = {
      left: `${Math.round(left)}px`,
      top: `${Math.round(top)}px`,
      width: `${options.width}px`,
    }
  }

  async function toggle() {
    if (open.value) {
      open.value = false
      return
    }
    open.value = true
    await nextTick()
    place()
  }

  function close() {
    open.value = false
  }

  function onPointerDown(event: PointerEvent) {
    if (!open.value) return
    const target = event.target
    if (!(target instanceof Node)) return
    if (wrapEl.value?.contains(target) || panelEl.value?.contains(target)) return
    open.value = false
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key === 'Escape' && open.value) {
      open.value = false
      event.stopPropagation()
    }
  }

  function onViewportChange() {
    if (open.value) open.value = false
  }

  onMounted(() => {
    document.addEventListener('pointerdown', onPointerDown, true)
    document.addEventListener('keydown', onKeydown)
    window.addEventListener('scroll', onViewportChange, true)
    window.addEventListener('resize', onViewportChange)
  })

  onBeforeUnmount(() => {
    document.removeEventListener('pointerdown', onPointerDown, true)
    document.removeEventListener('keydown', onKeydown)
    window.removeEventListener('scroll', onViewportChange, true)
    window.removeEventListener('resize', onViewportChange)
  })

  return { open, panelStyle, toggle, close }
}
