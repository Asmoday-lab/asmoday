/**
 * 时间线右侧虚拟滚动条（v4.9.71）。
 *
 * Immich 那条竖尺不是「年份按钮列表」，而是可拖拽的连续时间轴：拖动时直接跳到
 * 任意时间点，刻度细到月份，滚动时滑块实时跟随。照片时间线与影视「全部影片」
 * 各有一条流，逻辑相同，所以抽成这个组合式函数。
 *
 * 时间轴按**真实时间**等距映射（不是按照片数量），因此稀疏年份不会把刻度挤走；
 * 点击/拖拽/键盘定位时再按时间找到最近的一组，借用已缓存的 DOM 位置滚过去。
 */
import { computed, onBeforeUnmount, ref, type ComputedRef, type Ref } from 'vue'

export interface RailGroup {
  key: string
  /** 按天分组的 key：`YYYY-M-D`；无日期的分组没有年份，不进尺 */
  year: number | null
  /** 本地化的天标题，拖拽时作为浮层提示 */
  label?: string
}

export interface RailTick {
  year: number
  month: number
  /** 0–100，相对轨道顶部的百分比 */
  top: number
  label: string
  /** 年份太密时只每隔几年写一次数字 */
  showLabel: boolean
}

const DAY = 86_400_000
/** 吸顶日期标题的大致高度：跳过去时把标题留在顶部而不是压在下面 */
const GROUP_OFFSET = 44
/** 判定「当前组」时，标题滚进吸顶带的容差 */
const RAIL_THRESHOLD = 56

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value))
}

/** 从 `YYYY-M-D` 取 UTC 时间戳；未知分组返回 null */
function timeOf(group: RailGroup): number | null {
  const matched = /^(\d{4})-(\d{1,2})-(\d{1,2})$/.exec(group.key)
  if (!matched) return null
  const year = Number(matched[1])
  const month = Number(matched[2])
  const day = Number(matched[3])
  if (!year || month < 1 || month > 12 || day < 1 || day > 31) return null
  return Date.UTC(year, month - 1, day)
}

export function useYearRail<G extends RailGroup>(
  container: Ref<HTMLElement | null>,
  groups: ComputedRef<G[]>,
) {
  const track = ref<HTMLElement | null>(null)
  const dragging = ref(false)
  const dragLabel = ref('')
  const active = ref<number | null>(null)
  const thumbTop = ref(0)
  const elements = new Map<string, HTMLElement>()
  let raf = 0

  const timed = computed(() => {
    const out: Array<{ group: G; time: number }> = []
    for (const group of groups.value) {
      const time = timeOf(group)
      if (time !== null) out.push({ group, time })
    }
    return out
  })

  const range = computed(() => {
    let min = Number.POSITIVE_INFINITY
    let max = Number.NEGATIVE_INFINITY
    for (const { time } of timed.value) {
      if (time < min) min = time
      if (time > max) max = time
    }
    return Number.isFinite(min) && Number.isFinite(max) ? { min, max } : null
  })

  /** 连续年份区间：中间没有照片的年份也占一格，尺子不会忽长忽短 */
  const years = computed(() => {
    const current = range.value
    if (!current) return []
    const minYear = new Date(current.min).getUTCFullYear()
    const maxYear = new Date(current.max).getUTCFullYear()
    const out: number[] = []
    for (let year = maxYear; year >= minYear; year -= 1) out.push(year)
    return out
  })

  /** 月份刻度：时间等距，年份数字按密度抽稀 */
  const ticks = computed<RailTick[]>(() => {
    const current = range.value
    if (!current) return []
    const minDate = new Date(current.min)
    const maxDate = new Date(current.max)
    const minYear = minDate.getUTCFullYear()
    const maxYear = maxDate.getUTCFullYear()
    const minMonth = minDate.getUTCMonth() + 1
    const maxMonth = maxDate.getUTCMonth() + 1
    const span = Math.max(current.max - current.min, DAY)
    const labelEvery = Math.max(1, Math.ceil((maxYear - minYear + 1) / 12))
    const out: RailTick[] = []

    for (let year = maxYear; year >= minYear; year -= 1) {
      const from = year === maxYear ? maxMonth : 12
      const to = year === minYear ? minMonth : 1
      for (let month = from; month >= to; month -= 1) {
        const time = Date.UTC(year, month - 1, 1)
        out.push({
          year,
          month,
          top: clamp(((current.max - time) / span) * 100, 0, 100),
          label: String(year),
          showLabel: month === 1 && (maxYear - year) % labelEvery === 0,
        })
      }
    }
    return out
  })

  function setEl(key: string, el: unknown) {
    if (el instanceof HTMLElement) elements.set(key, el)
    else elements.delete(key)
  }

  /** 每个分组在滚动容器里的实际位置（扣掉吸顶标题高度） */
  function measured(root: HTMLElement) {
    const rootTop = root.getBoundingClientRect().top
    const out: Array<{ group: G; time: number; top: number }> = []
    for (const entry of timed.value) {
      const el = elements.get(entry.group.key)
      if (!el) continue
      out.push({
        group: entry.group,
        time: entry.time,
        top: el.getBoundingClientRect().top - rootTop + root.scrollTop - GROUP_OFFSET,
      })
    }
    return out
  }

  /** 滚动跟随：滑块位置按相邻两组之间的时间插值，不在组与组之间跳格 */
  function update() {
    const root = container.value
    const current = range.value
    if (!root || !current) return
    const list = measured(root)
    if (list.length === 0) return

    const cursor = root.scrollTop + RAIL_THRESHOLD
    let lower = list[0]!
    let upper: (typeof list)[number] | null = null
    for (const item of list) {
      if (item.top <= cursor) lower = item
      else {
        upper = item
        break
      }
    }

    active.value = lower.group.year ?? upper?.group.year ?? years.value[0] ?? null
    let time: number
    if (!upper) {
      time = lower.time
    } else {
      const span = upper.top - lower.top
      const ratio = span > 0 ? clamp((cursor - lower.top) / span, 0, 1) : 0
      time = lower.time + (upper.time - lower.time) * ratio
    }
    thumbTop.value = clamp(
      ((current.max - time) / Math.max(1, current.max - current.min)) * 100,
      0,
      100,
    )
  }

  function onScroll() {
    if (raf) return
    raf = requestAnimationFrame(() => {
      raf = 0
      update()
    })
  }

  /** 按时间找最近的一组滚过去；拖拽用 auto，点击/键盘用 smooth */
  function scrollToTime(time: number, smooth: boolean) {
    const root = container.value
    const current = range.value
    if (!root || !current) return
    let best: G | null = null
    let bestTime = 0
    let bestDistance = Number.POSITIVE_INFINITY
    for (const entry of timed.value) {
      const distance = Math.abs(entry.time - time)
      if (distance < bestDistance) {
        best = entry.group
        bestTime = entry.time
        bestDistance = distance
      }
    }
    if (!best) return
    const el = elements.get(best.key)
    if (!el) return
    const top =
      el.getBoundingClientRect().top -
      root.getBoundingClientRect().top +
      root.scrollTop -
      GROUP_OFFSET
    root.scrollTo({ top: Math.max(0, top), behavior: smooth ? 'smooth' : 'auto' })
    active.value = best.year
    dragLabel.value = best.label ?? String(best.year ?? '')
    thumbTop.value = clamp(
      ((current.max - bestTime) / Math.max(1, current.max - current.min)) * 100,
      0,
      100,
    )
  }

  function fromPointer(event: PointerEvent) {
    const el = track.value
    const current = range.value
    if (!el || !current) return
    const rect = el.getBoundingClientRect()
    const ratio = clamp((event.clientY - rect.top) / Math.max(1, rect.height), 0, 1)
    scrollToTime(current.max - ratio * (current.max - current.min), false)
  }

  function onPointerDown(event: PointerEvent) {
    if (event.pointerType === 'mouse' && event.button !== 0) return
    event.preventDefault()
    track.value?.focus()
    track.value?.setPointerCapture(event.pointerId)
    dragging.value = true
    fromPointer(event)
  }

  function onPointerMove(event: PointerEvent) {
    if (dragging.value) fromPointer(event)
  }

  function onPointerUp(event: PointerEvent) {
    if (!dragging.value) return
    dragging.value = false
    if (track.value?.hasPointerCapture(event.pointerId)) {
      track.value.releasePointerCapture(event.pointerId)
    }
  }

  function onKeydown(event: KeyboardEvent) {
    const list = ticks.value
    if (list.length === 0) return
    let index = list.findIndex((tick) => Math.abs(tick.top - thumbTop.value) < 4)
    if (index < 0) {
      index = list.reduce(
        (best, tick, current) =>
          Math.abs(tick.top - thumbTop.value) < Math.abs(list[best]!.top - thumbTop.value)
            ? current
            : best,
        0,
      )
    }
    if (event.key === 'ArrowUp') index -= 1
    else if (event.key === 'ArrowDown') index += 1
    else if (event.key === 'Home') index = 0
    else if (event.key === 'End') index = list.length - 1
    else return
    event.preventDefault()
    const tick = list[clamp(index, 0, list.length - 1)]!
    scrollToTime(Date.UTC(tick.year, tick.month - 1, 1), true)
  }

  /** 保留旧的按年跳转入口，供测试/外部调用 */
  function jump(year: number) {
    const target = timed.value.find((entry) => entry.group.year === year)
    if (target) scrollToTime(target.time, true)
  }

  onBeforeUnmount(() => {
    if (raf) cancelAnimationFrame(raf)
  })

  return {
    track,
    years,
    ticks,
    active,
    thumbTop,
    dragging,
    dragLabel,
    setEl,
    onScroll,
    update,
    jump,
    onPointerDown,
    onPointerMove,
    onPointerUp,
    onKeydown,
  }
}
