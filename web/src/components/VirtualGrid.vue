<script setup lang="ts" generic="T">
/**
 * 定高虚拟网格：只渲染视口内的单元格。
 * 上万个媒体条目也不会把 DOM 撑爆（设计文档 3.2 / 3.4 的虚拟列表要求）。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'

const props = withDefaults(
  defineProps<{
    items: readonly T[]
    minWidth?: number
    gap?: number
    /** 单元格高宽比：1 = 正方形，0.75 = 4:3，0.5625 = 16:9 */
    ratio?: number
    /** 固定单元格高度（px）：给了它就不按 ratio 随列宽伸缩——
     *  FileBrowser mosaic 那种「左缩略图 + 右名称」横卡需要固定高 */
    cellHeight?: number
    overscan?: number
    /** 可选分组：返回非空标题时，在该组首项前插入通栏标题行 */
    groupFor?: (item: T) => string | null
    /** 分组标题行高度（px） */
    groupHeight?: number
  }>(),
  { minWidth: 160, gap: 8, ratio: 1, overscan: 2, groupHeight: 40 },
)

/**
 * 滚到距底 `THRESHOLD` 以内就通知父组件续页。
 *
 * 组件自己就是滚动容器（`h-full overflow-y-auto`），外面的哨兵永远可见、
 * 只会触发一次；判断必须落在真正的滚动源上。同一个底部窗口只触发一次，
 * 离开后重置，追加内容后重新检查（一页填不满视口时自动补页）。
 */
const emit = defineEmits<{ bottom: [] }>()
const THRESHOLD = 240
let bottomFired = false

const viewport = ref<HTMLElement | null>(null)
const width = ref(0)
const height = ref(600)
const scrollTop = ref(0)

let observer: ResizeObserver | null = null

const columns = computed(() =>
  Math.max(1, Math.floor((width.value + props.gap) / (props.minWidth + props.gap))),
)
const cellWidth = computed(() =>
  Math.max(0, (width.value - props.gap * (columns.value - 1)) / columns.value),
)
const rowHeight = computed(
  () => (props.cellHeight ?? cellWidth.value * props.ratio) + props.gap,
)
type GroupRow =
  | { type: 'group'; key: string; title: string; top: number; height: number }
  | { type: 'items'; start: number; end: number; top: number; height: number }

/** 把连续同组条目拆成行；分组标题也参与虚拟化，避免为标题渲染整个列表 */
const layout = computed(() => {
  const rows: GroupRow[] = []
  const itemHeight = props.cellHeight ?? cellWidth.value * props.ratio
  const rowH = rowHeight.value || 1
  let top = 0

  /** 把一段连续条目按当前列数拆成虚拟行 */
  const pushItems = (start: number, count: number) => {
    for (let row = 0; row < Math.ceil(count / columns.value); row += 1) {
      rows.push({
        type: 'items',
        start: start + row * columns.value,
        end: start + count,
        top,
        height: itemHeight,
      })
      top += rowH
    }
  }

  // 无分组：整份列表是一段，绝不能按条目逐段拆——否则每一项都会从新一行开始，
  // 画廊视图会出现整屏重复的残影。
  if (!props.groupFor) {
    pushItems(0, props.items.length)
    return { rows, totalHeight: Math.max(0, top - props.gap) }
  }

  let index = 0
  let groupIndex = 0
  while (index < props.items.length) {
    const title = props.groupFor(props.items[index])
    const start = index
    index += 1
    while (index < props.items.length && props.groupFor(props.items[index]) === title) index += 1
    if (title) {
      const height = props.groupHeight
      rows.push({ type: 'group', key: `group-${groupIndex++}`, title, top, height })
      top += height + props.gap
    }
    pushItems(start, index - start)
  }
  return { rows, totalHeight: Math.max(0, top - props.gap) }
})

const totalHeight = computed(() => layout.value.totalHeight)

const visible = computed(() => {
  const overscan = props.overscan * (rowHeight.value || 1)
  const from = scrollTop.value - overscan
  const to = scrollTop.value + height.value + overscan
  const out: { key: string; row: GroupRow; cells: { index: number; item: T; style: Record<string, string> }[] }[] = []
  for (const row of layout.value.rows) {
    if (row.top + row.height < from || row.top > to) continue
    const cells: { index: number; item: T; style: Record<string, string> }[] = []
    if (row.type === 'items') {
      for (let col = 0; col < columns.value; col += 1) {
        const index = row.start + col
        // 分组末尾不足一行时必须停在本组边界，不能拿下一组的条目补满：
        // 否则文件夹区块末尾会混进文件，文件区块再重复一次。
        if (index >= row.end || index >= props.items.length) break
        cells.push({
          index,
          item: props.items[index],
          style: {
            position: 'absolute',
            left: `${col * (cellWidth.value + props.gap)}px`,
            top: '0',
            width: `${cellWidth.value}px`,
            height: `${row.height}px`,
            contain: 'layout paint',
          },
        })
      }
    }
    out.push({ key: row.type === 'group' ? row.key : `row-${row.top}`, row, cells })
  }
  return out
})

function measure() {
  const element = viewport.value
  if (!element) return
  width.value = element.clientWidth
  height.value = element.clientHeight
  scrollTop.value = element.scrollTop
}

function onScroll() {
  if (viewport.value) scrollTop.value = viewport.value.scrollTop
  maybeEmitBottom()
}

/** 距离底部不足一屏预算就通知一次（去重，直到滚离底部窗口再重置） */
function maybeEmitBottom() {
  const element = viewport.value
  if (!element) return
  const nearBottom =
    element.scrollTop + element.clientHeight >= element.scrollHeight - THRESHOLD
  if (nearBottom) {
    if (!bottomFired) {
      bottomFired = true
      emit('bottom')
    }
  } else {
    bottomFired = false
  }
}

// 仅当首项变化（换目录/换搜索词）才回到顶部；loadMore 追加不重置滚动
watch(
  () => props.items[0],
  () => {
    if (viewport.value) viewport.value.scrollTop = 0
    scrollTop.value = 0
    bottomFired = false
  },
)

// 追加之后重新打量：一页填不满视口时继续补下一页
watch(
  () => props.items.length,
  async () => {
    await nextTick()
    measure()
    bottomFired = false
    maybeEmitBottom()
  },
)

onMounted(() => {
  measure()
  observer = new ResizeObserver(() => measure())
  if (viewport.value) observer.observe(viewport.value)
  void nextTick().then(maybeEmitBottom)
})

onBeforeUnmount(() => {
  observer?.disconnect()
  observer = null
})
</script>

<template>
  <div ref="viewport" class="h-full overflow-y-auto" @scroll.passive="onScroll">
    <div class="relative w-full" :style="{ height: `${totalHeight}px` }">
      <template v-for="entry in visible" :key="entry.key">
        <div
          v-if="entry.row.type === 'group'"
          class="absolute inset-x-0 flex items-end pb-2 text-[13px] font-semibold text-ink"
          :style="{ top: `${entry.row.top}px`, height: `${entry.row.height}px` }"
          data-entry-group
        >
          {{ entry.row.title }}
        </div>
        <div
          v-for="cell in entry.cells"
          v-else
          :key="cell.index"
          class="absolute overflow-hidden"
          :style="{
            top: `${entry.row.top}px`,
            left: cell.style.left,
            width: cell.style.width,
            height: `${entry.row.height}px`,
          }"
        >
          <slot :item="cell.item" :index="cell.index" />
        </div>
      </template>
    </div>
  </div>
</template>
