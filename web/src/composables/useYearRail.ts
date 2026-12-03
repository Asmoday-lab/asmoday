/**
 * 时间线右侧虚拟尺标（对齐 Immich 的 Scrubber 口径）。
 *
 * 关键口径：尺子**按内容高度等比映射**，不按真实时间等距——照片多的月份占的
 * 尺面长，没有内容的月份不出现，拖到尺子中段就落在内容中段。分段以「月」为
 * 单位，由各分组元素实测高度聚合而来。年份标签只画在年份交界（自下而上、相
 * 邻标签不足 16px 自动让位），月与月之间是 4px 圆点（尺面矮于 5px 或间距不足
 * 8px 省略）——两套防挤压规则与 Immich 相同。
 *
 * 交互：拖拽把尺面位置等比反解成滚动偏移直接跳转（不找「最近的分组」）；
 * 悬停/拖拽时浮层跟手显示所在月份；纯滚动时指示线旁挂出当前月份气泡，停止
 * 约 0.9s 隐去；触屏设备（pointer: coarse）空闲时整条尺淡出，滚动/拖拽浮现。
 */
import { computed, onBeforeUnmount, ref, type ComputedRef, type Ref } from 'vue'

export interface RailGroup {
  key: string
  /** 按天分组的 key：`YYYY-M-D`；无日期的分组没有年份，不进尺 */
  year: number | null
}

/** 尺上的一段 = 一个有内容的月份；railTop/railHeight 是尺内绝对像素（含顶部留白） */
export interface RailSegment {
  key: string
  year: number
  month: number
  /** 本地化月份名（`2025年3月` / `March 2025`），跟手浮层与滚动气泡用 */
  title: string
  showYearLabel: boolean
  showDot: boolean
  railTop: number
  railHeight: number
  /** 该月在滚动内容里的纵向区间（已扣吸顶标题让位） */
  contentTop: number
  contentHeight: number
}

const MONTH_KEY = /^(\d{4})-(\d{1,2})-\d{1,2}$/
/** 吸顶日期标题的大致高度：测量时把每组顶端上移，滚动跟随才能对齐 */
const GROUP_OFFSET = 44
/** 判定「当前组」时，标题滚进吸顶带的容差 */
const RAIL_THRESHOLD = 56
/** 尺顶/尺底留白：顶部保证第一个月够得着，底部收尾（Immich 同款 padding 口径） */
const PAD_TOP = 30
const PAD_BOTTOM = 10
/** 年份标签 / 月点的最小间距（px）：不够就省略，防止互相叠字 */
const MIN_YEAR_LABEL = 16
const MIN_DOT = 8
/** 月段矮于这个高度不画圆点 */
const MIN_DOT_HEIGHT = 5
/** 滚动停止后跟随气泡的驻留时长 */
const SCROLL_IDLE = 900

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value))
}

export interface YearRailOptions {
  /** 月份的本地化名称；缺省退回 `YYYY-M` */
  monthTitle?: (year: number, month: number) => string
}

export function useYearRail<G extends RailGroup>(
  container: Ref<HTMLElement | null>,
  groups: ComputedRef<G[]>,
  options: YearRailOptions = {},
) {
  const track = ref<HTMLElement | null>(null)
  const segments = ref<RailSegment[]>([])
  const active = ref<number | null>(null)
  const activeTitle = ref('')
  const activeIndex = ref(-1)
  const indicatorTop = ref(0)
  const dragging = ref(false)
  const hovering = ref(false)
  const hoverY = ref(0)
  const hoverTitle = ref('')
  const scrolling = ref(false)
  const isCoarse = ref(false)
  const hasRail = computed(() => segments.value.length > 0)

  const elements = new Map<string, HTMLElement>()
  let raf = 0
  let idleTimer: ReturnType<typeof setTimeout> | null = null
  let coarseQuery: MediaQueryList | null = null

  function onCoarseChange(event: MediaQueryListEvent) {
    isCoarse.value = event.matches
  }
  if (typeof window.matchMedia === 'function') {
    coarseQuery = window.matchMedia('(pointer: coarse)')
    isCoarse.value = coarseQuery.matches
    coarseQuery.addEventListener('change', onCoarseChange)
  }

  function setEl(key: string, el: unknown) {
    if (el instanceof HTMLElement) elements.set(key, el)
    else elements.delete(key)
  }

  /** 尺内净高：轨道实高扣掉上下留白；轨道还没挂载时退回滚动容器高度 */
  function railInner(root: HTMLElement | null): number {
    const height = track.value?.getBoundingClientRect().height ?? root?.clientHeight ?? 0
    return Math.max(0, height - PAD_TOP - PAD_BOTTOM)
  }

  /** 实测每个有日期分组的位置，按显示顺序聚合成月份区间 */
  function measureMonths(root: HTMLElement) {
    const rootTop = root.getBoundingClientRect().top
    const months = new Map<string, { year: number; month: number; top: number; bottom: number }>()
    for (const group of groups.value) {
      const match = MONTH_KEY.exec(group.key)
      const el = elements.get(group.key)
      if (!match || !el) continue
      const rect = el.getBoundingClientRect()
      const top = rect.top - rootTop + root.scrollTop - GROUP_OFFSET
      const bottom = top + rect.height
      const key = `${match[1]}-${match[2]}`
      const entry = months.get(key)
      if (entry) {
        entry.top = Math.min(entry.top, top)
        entry.bottom = Math.max(entry.bottom, bottom)
      } else {
        months.set(key, { year: Number(match[1]), month: Number(match[2]), top, bottom })
      }
    }
    const out = [...months.values()]
    out.sort((a, b) => a.top - b.top)
    return out
  }

  /** 月份区间 → 尺面分段：等比缩放 + 标签/圆点防挤压（自下而上让位） */
  function buildSegments(root: HTMLElement): RailSegment[] {
    const months = measureMonths(root)
    if (months.length === 0) return []
    const inner = railInner(root)
    const span = Math.max(1, months[months.length - 1]!.bottom - months[0]!.top)
    const out: RailSegment[] = []
    let acc = 0
    for (const month of months) {
      const height = Math.max(0, ((month.bottom - month.top) / span) * inner)
      out.push({
        key: `${month.year}-${month.month}`,
        year: month.year,
        month: month.month,
        title: options.monthTitle?.(month.year, month.month) ?? `${month.year}-${month.month}`,
        showYearLabel: false,
        showDot: false,
        railTop: PAD_TOP + acc,
        railHeight: height,
        contentTop: month.top,
        contentHeight: Math.max(1, month.bottom - month.top),
      })
      acc += height
    }
    let spanWithoutLabel = 0
    let spanWithoutDot = 0
    let labeled = false
    for (let i = out.length - 1; i >= 0; i -= 1) {
      const seg = out[i]!
      const next = out[i + 1]
      // 年份交界：本段比下一段（更旧）新一个年份，标签画在本段底部
      if ((!next || next.year !== seg.year) && (!labeled || spanWithoutLabel >= MIN_YEAR_LABEL)) {
        seg.showYearLabel = true
        labeled = true
        spanWithoutLabel = 0
      }
      if (seg.railHeight > MIN_DOT_HEIGHT && spanWithoutDot >= MIN_DOT) {
        seg.showDot = true
        spanWithoutDot = 0
      }
      spanWithoutLabel += seg.railHeight
      spanWithoutDot += seg.railHeight
    }
    return out
  }

  /** 滚动跟随：指示线按「光标落在哪个月段的哪个比例」插值，不跳格 */
  function update() {
    const root = container.value
    if (!root) return
    const segs = buildSegments(root)
    segments.value = segs
    if (segs.length === 0) {
      active.value = null
      activeTitle.value = ''
      activeIndex.value = -1
      indicatorTop.value = 0
      return
    }
    const cursor = root.scrollTop + RAIL_THRESHOLD
    let index = 0
    for (let i = 0; i < segs.length; i += 1) {
      if (segs[i]!.contentTop <= cursor) index = i
      else break
    }
    const seg = segs[index]!
    const ratio =
      seg.contentHeight > 0 ? clamp((cursor - seg.contentTop) / seg.contentHeight, 0, 1) : 0
    indicatorTop.value = seg.railTop + ratio * seg.railHeight
    active.value = seg.year
    activeTitle.value = seg.title
    activeIndex.value = index
  }

  function onScroll() {
    scrolling.value = true
    if (idleTimer !== null) clearTimeout(idleTimer)
    idleTimer = setTimeout(() => {
      scrolling.value = false
      idleTimer = null
    }, SCROLL_IDLE)
    if (raf) return
    raf = requestAnimationFrame(() => {
      raf = 0
      update()
    })
  }

  /** 尺面坐标 → 所在月段与段内比例 */
  function resolvePointer(event: PointerEvent) {
    const el = track.value
    const segs = segments.value
    if (!el || segs.length === 0) return null
    const rect = el.getBoundingClientRect()
    const inner = Math.max(1, rect.height - PAD_TOP - PAD_BOTTOM)
    const y = clamp(event.clientY - rect.top - PAD_TOP, 0, inner)
    let target = segs[0]!
    let ratio = 0
    if (y >= inner) {
      target = segs[segs.length - 1]!
      ratio = 1
    } else {
      for (let i = 0; i < segs.length; i += 1) {
        const seg = segs[i]!
        const top = seg.railTop - PAD_TOP
        if (y < top + seg.railHeight || i === segs.length - 1) {
          target = seg
          ratio = seg.railHeight > 0 ? clamp((y - top) / seg.railHeight, 0, 1) : 0
          break
        }
      }
    }
    return { y, target, ratio }
  }

  /** 拖拽：等比反解成滚动偏移直接跳，上下留白分别对应最早/最新一段 */
  function fromPointer(event: PointerEvent) {
    const root = container.value
    const hit = resolvePointer(event)
    if (!root || !hit) return
    hoverY.value = PAD_TOP + hit.y
    hoverTitle.value = hit.target.title
    root.scrollTo({
      top: Math.max(0, hit.target.contentTop + hit.ratio * hit.target.contentHeight),
      behavior: 'auto',
    })
  }

  function onPointerDown(event: PointerEvent) {
    if (event.pointerType === 'mouse' && event.button !== 0) return
    event.preventDefault()
    track.value?.focus()
    track.value?.setPointerCapture(event.pointerId)
    dragging.value = true
    hovering.value = true
    fromPointer(event)
  }

  function onPointerMove(event: PointerEvent) {
    if (dragging.value) {
      fromPointer(event)
      return
    }
    const hit = resolvePointer(event)
    if (!hit) return
    hovering.value = true
    hoverY.value = PAD_TOP + hit.y
    hoverTitle.value = hit.target.title
  }

  function onPointerUp(event: PointerEvent) {
    if (!dragging.value) return
    dragging.value = false
    hovering.value = false
    if (track.value?.hasPointerCapture(event.pointerId)) {
      track.value.releasePointerCapture(event.pointerId)
    }
  }

  function onPointerLeave() {
    if (!dragging.value) hovering.value = false
  }

  /** 键盘按「月段」步进：上/下一月，Home/End 到两端 */
  function onKeydown(event: KeyboardEvent) {
    const segs = segments.value
    const root = container.value
    if (segs.length === 0 || !root) return
    let index = activeIndex.value < 0 ? 0 : activeIndex.value
    if (event.key === 'ArrowUp') index -= 1
    else if (event.key === 'ArrowDown') index += 1
    else if (event.key === 'Home') index = 0
    else if (event.key === 'End') index = segs.length - 1
    else return
    event.preventDefault()
    index = clamp(index, 0, segs.length - 1)
    const seg = segs[index]!
    root.scrollTo({ top: Math.max(0, seg.contentTop), behavior: 'smooth' })
    activeIndex.value = index
    active.value = seg.year
    activeTitle.value = seg.title
  }

  onBeforeUnmount(() => {
    if (raf) cancelAnimationFrame(raf)
    if (idleTimer !== null) clearTimeout(idleTimer)
    coarseQuery?.removeEventListener('change', onCoarseChange)
  })

  return {
    track,
    segments,
    hasRail,
    active,
    activeTitle,
    activeIndex,
    indicatorTop,
    dragging,
    hovering,
    hoverY,
    hoverTitle,
    scrolling,
    isCoarse,
    setEl,
    onScroll,
    update,
    onPointerDown,
    onPointerMove,
    onPointerUp,
    onPointerLeave,
    onKeydown,
  }
}
