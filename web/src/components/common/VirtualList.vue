<script setup lang="ts" generic="T">
/**
 * 定高虚拟列表：文件管理「列表视图」用（设计文档 3.2 大目录防卡死）。
 * 只渲染视口内的行，上万条目也不撑爆 DOM。
 */
import { computed, ref } from 'vue'
import { useVirtualScroll } from '../../composables/useVirtualScroll'

const props = withDefaults(
  defineProps<{
    items: readonly T[]
    /** 行高（px），行内容必须等高 */
    rowHeight: number
    overscan?: number
  }>(),
  { overscan: 6 },
)

const emit = defineEmits<{ bottom: [] }>()

const viewport = ref<HTMLElement | null>(null)
const { height, scrollTop, onScroll } = useVirtualScroll(
  viewport,
  () => props.items,
  () => emit('bottom'),
)

const totalHeight = computed(() => Math.max(0, props.items.length * props.rowHeight))
const startIndex = computed(() =>
  Math.max(0, Math.floor(scrollTop.value / props.rowHeight) - props.overscan),
)
const endIndex = computed(() =>
  Math.min(
    props.items.length,
    Math.ceil((scrollTop.value + height.value) / props.rowHeight) + props.overscan,
  ),
)

const visible = computed(() => {
  const out: { index: number; item: T; offset: number }[] = []
  for (let index = startIndex.value; index < endIndex.value; index += 1) {
    out.push({ index, item: props.items[index], offset: index * props.rowHeight })
  }
  return out
})
</script>

<template>
  <div ref="viewport" class="h-full overflow-y-auto overscroll-contain" @scroll.passive="onScroll">
    <div class="relative w-full" :style="{ height: `${totalHeight}px` }">
      <div
        v-for="entry in visible"
        :key="entry.index"
        class="absolute inset-x-0"
        :style="{ top: `${entry.offset}px`, height: `${rowHeight}px`, contain: 'layout paint' }"
      >
        <slot :item="entry.item" :index="entry.index" />
      </div>
    </div>
  </div>
</template>
