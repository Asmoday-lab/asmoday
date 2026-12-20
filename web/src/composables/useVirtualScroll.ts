/**
 * 定高虚拟滚动容器共用引擎（VirtualList / VirtualGrid）。
 *
 * 两个组件自己就是滚动容器（`h-full overflow-y-auto`），所以「触底续页」的判断
 * 必须落在真正的滚动源上：外面的哨兵永远可见，只会触发一次，第一页之后就再也不续。
 * 同一个「底部窗口」只触发一次，滚离后重置；条目追加后再检查一遍，
 * 保证一页填不满视口时能自动补到填满。
 */
import { nextTick, onBeforeUnmount, onMounted, ref, watch, type Ref } from 'vue'

/** 距离底部预算（px）内视为接近底部 */
const BOTTOM_THRESHOLD = 240

export function useVirtualScroll<T>(
  viewport: Ref<HTMLElement | null>,
  items: () => readonly T[],
  onBottom: () => void,
) {
  const width = ref(0)
  /** 视口高未测量前的兜底值，用来先算一屏可见条目 */
  const height = ref(600)
  const scrollTop = ref(0)

  let bottomFired = false
  let observer: ResizeObserver | null = null

  function measure() {
    const element = viewport.value
    if (!element) return
    width.value = element.clientWidth
    height.value = element.clientHeight
    scrollTop.value = element.scrollTop
  }

  /** 距离底部不足阈值就通知一次（去重，直到滚离底部窗口再重置） */
  function maybeEmitBottom() {
    const element = viewport.value
    if (!element) return
    const nearBottom =
      element.scrollTop + element.clientHeight >= element.scrollHeight - BOTTOM_THRESHOLD
    if (nearBottom) {
      if (!bottomFired) {
        bottomFired = true
        onBottom()
      }
    } else {
      bottomFired = false
    }
  }

  function onScroll() {
    if (viewport.value) scrollTop.value = viewport.value.scrollTop
    maybeEmitBottom()
  }

  // 仅当首项变化（换目录/换搜索词）才回到顶部；loadMore 追加不重置滚动
  watch(
    () => items()[0],
    () => {
      if (viewport.value) viewport.value.scrollTop = 0
      scrollTop.value = 0
      bottomFired = false
    },
  )

  // 追加（或换一批）之后重新测量：一页填不满视口时继续补下一页
  watch(
    () => items().length,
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

  return { width, height, scrollTop, onScroll }
}
