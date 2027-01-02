<script setup lang="ts">
/**
 * 底部全局悬浮音乐播放条（设计文档 3.4）：
 * 列表循环 / 单曲 / 随机、进度拖拽、可展开的 .lrc 歌词面板、
 * PC 端音量滑块 + 静音（移动端交给物理键）、播放列表抽屉（8.4.7）。
 * 挂在 App.vue 认证布局下，跨页面不中断播放。
 *
 * v4.5.0 视觉重做（参考用户给的「沉浸与常驻」稿，只取样式、交互按我们的来）：
 * - 进度条独占顶行、贯穿整条（4px 细轨 + accent 填充，拇指 hover 才浮出）；
 * - 播放键 44px、accent 底 + 柔和外发光，前后切歌 36px；
 * - 模式键改成描边胶囊，非列表循环时高亮；
 * - 极简形态改为右下角黑胶唱片：播放时旋转，hover 展开成胶囊面板。
 *
 * 播放条是**浮层**：它不参与布局（`#app-scroll` 的让位只在窄屏经典条下生效，见 App.vue
 * 的 playerSpace），所以这里所有形态都用 fixed 定位，关掉就彻底从视觉上消失。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AppIcon from '../common/AppIcon.vue'
import type { IconName } from '../common/icons'
import { player, currentTrack, type BarStyle, type PlayMode } from '../../stores/player'
import { rawUrl, coverUrl } from '../../api/media'
import { volume, bindVolume, applyVolume } from '../../lib/volume'

const { t } = useI18n()
const audio = ref<HTMLAudioElement | null>(null)
/** 歌词面板 */
const expanded = ref(false)
/** 播放列表抽屉 */
const listOpen = ref(false)
/** 极简唱片在触屏上点开后保持展开（桌面靠 hover） */
const miniOpen = ref(false)
/** 音量竖排滑条弹层（参考稿 .vol-popup，窄屏与触屏都靠它调音量） */
const volOpen = ref(false)
/** 极简面板的竖排音量弹层（参考稿 .m-vol-popup） */
const miniVolOpen = ref(false)
/** 极简胶囊与音量键的 DOM 引用：弹层要贴着音量键向上弹，得量它的位置 */
const miniCapsule = ref<HTMLElement | null>(null)
const miniVolBtn = ref<HTMLElement | null>(null)
/** 弹层锚点：相对胶囊左边缘的 px（胶囊展开动画期间逐帧更新） */
const miniVolLeft = ref(0)
let miniVolRaf: number | null = null
let miniVolLeaveTimer: number | null = null
/** 触屏不派 mouseenter 语义，悬停展开只在真指针设备上生效 */
const canHover = typeof window !== 'undefined' && window.matchMedia('(hover: hover)').matches
/** 桌面悬停展开（不用 group-hover：宽度规则会被同优先级的 w-16 盖掉） */
const miniHover = ref(false)
const miniExpanded = computed(() => miniOpen.value || miniHover.value)

function onMiniPointerOver(event: MouseEvent) {
  if (!canHover) return
  const from = event.relatedTarget as Node | null
  if (from && (event.currentTarget as HTMLElement).contains(from)) return
  miniHover.value = true
}

function onMiniPointerOut(event: MouseEvent) {
  if (!canHover) return
  const to = event.relatedTarget as Node | null
  if (to && (event.currentTarget as HTMLElement).contains(to)) return
  miniHover.value = false
  scheduleMiniVolClose()
}
const lyricBox = ref<HTMLElement | null>(null)
const seeking = ref(false)
/** 内嵌封面加载失败时退回图标占位（老文件常常标注了 APIC 但数据是坏的） */
const coverFailed = ref(false)

const modes: { key: PlayMode; icon: IconName; label: string }[] = [
  { key: 'loop', icon: 'repeat', label: 'gallery.player.modeLoop' },
  { key: 'one', icon: 'repeatOne', label: 'gallery.player.modeOne' },
  { key: 'shuffle', icon: 'shuffle', label: 'gallery.player.modeShuffle' },
]

const modeLabel = computed(() =>
  t(modes.find((mode) => mode.key === player.state.mode)?.label ?? 'gallery.player.modeLoop'),
)

const modeIcon = computed<IconName>(
  () => modes.find((mode) => mode.key === player.state.mode)?.icon ?? 'refresh',
)

const playIcon = computed<IconName>(() => (player.state.playing ? 'pauseSolid' : 'playSolid'))

/** 进度比例（0~100 的数值，用来画滑条填充） */
const progressRatio = computed(() => {
  const total = player.state.duration
  if (!Number.isFinite(total) || total <= 0) return 0
  return Math.min(100, Math.max(0, (player.state.currentTime / total) * 100))
})

/** 滑条填充：accent 走到当前比例，其余是轨道色 */
const rangeBackground = computed(() => {
  const p = `${progressRatio.value.toFixed(2)}%`
  return `linear-gradient(to right, var(--accent) 0 ${p}, var(--range-track) ${p} 100%)`
})

/** 音量条填充：与进度条同一套细轨样式 */
const volumeBackground = computed(() => {
  const v = `${(volume.sliderValue * 100).toFixed(1)}%`
  return `linear-gradient(to right, var(--accent) 0 ${v}, var(--range-track) ${v} 100%)`
})

const volumeTitle = computed(() =>
  volume.muted ? t('gallery.player.unmute') : t('gallery.player.mute'),
)

const volumeIcon = computed<IconName>(() => {
  // 三档与参考稿 volIcon 一致：静音 / 单弧（<55%）/ 双弧
  if (volume.muted || volume.sliderValue <= 0) return 'volumeMute'
  return volume.sliderValue < 0.55 ? 'volumeLow' : 'volume'
})

/** 播放列表抽屉的贴底距离：极简形态下要落在胶囊上方，别压住唱片 */
const drawerOffset = computed(() =>
  player.state.barStyle === 'minimal'
    ? 'bottom-[calc(96px+env(safe-area-inset-bottom,0px))]'
    : 'bottom-[calc(84px+env(safe-area-inset-bottom,0px))] lg:bottom-[calc(130px+env(safe-area-inset-bottom,0px))]',
)

function cycleMode() {
  const index = modes.findIndex((mode) => mode.key === player.state.mode)
  player.setMode(modes[(index + 1) % modes.length].key)
}

function closePlayer() {
  listOpen.value = false
  expanded.value = false
  miniOpen.value = false
  volOpen.value = false
  closeMiniVol()
  player.clearQueue()
}

/** 切换形态：顺手收起浮层面板与极简展开态，避免悬在旧位置 */
function switchStyle(style: BarStyle) {
  miniOpen.value = false
  closeMiniVol()
  player.setBarStyle(style)
}

/** 唱片单击/双击的合流计时器（参考稿 240ms 判定，触屏同样有效） */
let discTapTimer: number | null = null

/**
 * 唱片点击（v4.5.2）：参考稿里唱片是**唯一**的还原入口，极简面板内不再放还原键 ——
 * 单击 = 播放/暂停（触屏 = 展开/收起面板），双击 = 还原标准条。
 * 浏览器先派 click 再派 dblclick，所以这里自己计时合并：
 * 否则双击会先切换一次播放状态，手感很脏；触屏也压根不派 dblclick。
 */
function onDiscClick() {
  if (discTapTimer !== null) {
    window.clearTimeout(discTapTimer)
    discTapTimer = null
    switchStyle('classic')
    return
  }
  discTapTimer = window.setTimeout(() => {
    discTapTimer = null
    if (window.matchMedia('(hover: none)').matches) {
      miniOpen.value = !miniOpen.value
      if (!miniOpen.value) closeMiniVol()
    } else player.toggle()
  }, 240)
}

/** 歌词面板与播放列表互斥：两个都从底部弹，叠在一起会互相遮挡 */
function toggleLyrics() {
  expanded.value = !expanded.value
  if (expanded.value) listOpen.value = false
}

function toggleList() {
  listOpen.value = !listOpen.value
  if (listOpen.value) expanded.value = false
}

function onVolumeInput(event: Event) {
  volume.set(Number((event.target as HTMLInputElement).value))
}

/**
 * 滚轮调音量：鼠标停在声音键或音量条上时上下滚，每格步进 5%。
 * 不同浏览器/设备的 deltaY 单位不同（像素 / 行 / 页），触控板还会连发很小的 delta，
 * 所以先统一换算成像素再累计，满 100px 才走一格，避免触控板轻轻一划音量就跳到底。
 */
const WHEEL_STEP = 0.05
const WHEEL_UNIT_PX = 100
const wheelAccum = new WeakMap<EventTarget, number>()

function onVolumeWheel(event: WheelEvent) {
  if (!event.deltaY) return
  const unit =
    event.deltaMode === 1 ? WHEEL_UNIT_PX / 3 : event.deltaMode === 2 ? WHEEL_UNIT_PX : 1
  const target = event.currentTarget as EventTarget
  const total = (wheelAccum.get(target) ?? 0) + event.deltaY * unit
  const steps = Math.trunc(total / WHEEL_UNIT_PX)
  if (steps === 0) {
    wheelAccum.set(target, total)
    return
  }
  wheelAccum.set(target, total - steps * WHEEL_UNIT_PX)
  // 滚轮向上（deltaY < 0）为调大；按 1% 取整，避免浮点误差写进 localStorage
  const next = Math.round((volume.sliderValue - steps * WHEEL_STEP) * 100) / 100
  volume.set(next)
}

/** 声音键：静音/取消静音 + 开合竖排滑条（参考稿 volBtn 同款双动作） */
function toggleVolume() {
  volume.toggle()
  // lg 起条内就有横向滑轨，不再叠一个竖排弹层；窄屏/触屏只能靠弹层调音量
  volOpen.value = window.matchMedia('(min-width: 1024px)').matches ? false : !volOpen.value
}

/** 点到弹层外面就收起（与参考稿的 document click 一致） */
function onDocumentClick(event: MouseEvent) {
  const target = event.target as HTMLElement | null
  if (volOpen.value && !target?.closest('[data-testid="music-volume-wrap"]')) volOpen.value = false
  if (
    miniVolOpen.value &&
    !target?.closest('[data-testid="music-bar-mini-volume"]') &&
    !target?.closest('[data-testid="music-mini-volume-popup"]')
  ) {
    closeMiniVol()
  }
}

/**
 * 极简面板的竖排音量（参考稿 `.m-vol-popup` + `#vol3`）：
 * 胶囊宽度是 400ms 动画，弹层横向锚点必须逐帧跟着音量键走，
 * 否则展开过程中会停在上一帧的位置上。
 */
function measureMiniVol() {
  const capsule = miniCapsule.value
  const button = miniVolBtn.value
  if (!capsule || !button) return
  const box = capsule.getBoundingClientRect()
  const rect = button.getBoundingClientRect()
  if (!rect.width) return
  miniVolLeft.value = rect.left - box.left + rect.width / 2
}

function trackMiniVol() {
  measureMiniVol()
  miniVolRaf = miniVolOpen.value ? window.requestAnimationFrame(trackMiniVol) : null
}

function openMiniVol() {
  cancelMiniVolClose()
  miniVolOpen.value = true
  measureMiniVol()
  if (miniVolRaf === null) miniVolRaf = window.requestAnimationFrame(trackMiniVol)
}

function closeMiniVol() {
  miniVolOpen.value = false
  if (miniVolRaf !== null) {
    window.cancelAnimationFrame(miniVolRaf)
    miniVolRaf = null
  }
}

/** 键与弹层之间只有 4px，留一点宽限时间，鼠标滑过去不会闪断 */
function scheduleMiniVolClose() {
  if (!canHover) return
  cancelMiniVolClose()
  miniVolLeaveTimer = window.setTimeout(() => {
    miniVolLeaveTimer = null
    closeMiniVol()
  }, 140)
}

function cancelMiniVolClose() {
  if (miniVolLeaveTimer === null) return
  window.clearTimeout(miniVolLeaveTimer)
  miniVolLeaveTimer = null
}

/** 极简音量键：静音/取消静音 + 展开竖排滑条（参考稿 volBtn2 同款双动作） */
function onMiniVolumeClick() {
  volume.toggle()
  openMiniVol()
}

const displayTitle = computed(() => {
  const track = currentTrack.value
  if (!track) return ''
  return track.title ?? track.name
})

/**
 * 桌面副行（v4.5.1 对齐参考稿）：只放 ID3 歌手 / 专辑，不再回退目录名
 * （用户反馈「文件夹这个不需要」）。歌词改由右侧的内联歌词区承担。
 */
const displayArtist = computed(() => {
  const track = currentTrack.value
  if (!track) return ''
  return track.artist?.trim() || track.album?.trim() || t('gallery.player.unknownArtist')
})

/**
 * 移动端与极简面板的副行（v4.4.12）：优先当前歌词行 —— 这两种形态没有
 * 内联歌词区，副行是唯一能看到歌词滚动的地方；没有歌词退回歌手。
 */
const currentLyric = computed(() => {
  const lines = player.state.lyrics
  if (!lines || activeLyric.value < 0) return ''
  return lines[activeLyric.value]?.text?.trim() ?? ''
})

const displaySubtitle = computed(() => currentLyric.value || displayArtist.value)

/** 内联歌词区的文案：没有 LRC 时给出「无歌词」占位，不让那块空白着 */
const inlineLyric = computed(() => {
  const lines = player.state.lyrics
  if (!lines || lines.length === 0) return t('gallery.player.noLyricText')
  return currentLyric.value || lines[0]?.text?.trim() || t('gallery.player.noLyricText')
})

/** 占位文案（无歌词 / 还没开始唱）用 muted 色，真歌词才用 accent */
const inlineLyricIsPlaceholder = computed(() => {
  const lines = player.state.lyrics
  return !lines || lines.length === 0 || !currentLyric.value
})

/** 副行是不是歌词（决定着色：歌词行用 accent 弱化色，歌手用 muted） */
const subtitleIsLyric = computed(() => currentLyric.value.length > 0)

/** 当前曲目是否有可展示的内嵌封面 */
const showCover = computed(() => Boolean(currentTrack.value?.cover) && !coverFailed.value)

function trackTitle(path: string, title?: string | null, name = '') {
  return title ?? (name || path.split('/').pop() || path)
}

function fmt(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '0:00'
  const total = Math.floor(seconds)
  const minutes = Math.floor(total / 60)
  return `${minutes}:${String(total % 60).padStart(2, '0')}`
}

function onTimeUpdate() {
  if (!seeking.value && audio.value) player.state.currentTime = audio.value.currentTime
}

function onLoaded() {
  if (audio.value) player.state.duration = audio.value.duration || 0
}

function onEnded() {
  if (player.state.mode === 'one') return // loop 属性会自动重放
  const before = player.state.index
  player.next(false)
  // 队列里只有这一首：next() 的目标还是自己，path 没变 → 换曲 watcher 不会触发，
  // 音频停在 ended 状态，界面却还是「播放中」。这里必须自己从头再来一遍。
  if (player.state.index === before) restartTrack()
}

/** 原地重播当前曲（队列只剩一首时，列表循环 / 随机都该继续放下去） */
function restartTrack() {
  const element = audio.value
  player.state.currentTime = 0
  if (element) element.currentTime = 0
  void syncPlayback()
}

function onSeekInput(event: Event) {
  const target = event.target as HTMLInputElement
  seeking.value = true
  player.state.currentTime = Number(target.value)
}

function onSeekCommit() {
  if (audio.value) audio.value.currentTime = player.state.currentTime
  seeking.value = false
}

/** 当前应高亮的歌词行 */
const activeLyric = computed(() => {
  const lines = player.state.lyrics
  if (!lines || lines.length === 0) return -1
  const time = player.state.currentTime + 0.2
  let index = -1
  for (let i = 0; i < lines.length; i += 1) {
    if (lines[i].time <= time) index = i
    else break
  }
  return index
})

watch(activeLyric, () => {
  const box = lyricBox.value
  if (!box || activeLyric.value < 0) return
  const line = box.querySelector<HTMLElement>(`[data-line="${activeLyric.value}"]`)
  if (line) {
    box.scrollTo({ top: line.offsetTop - box.clientHeight / 2 + line.clientHeight / 2, behavior: 'smooth' })
  }
})

/**
 * 播放驱动的**唯一**入口（v4.6.8）。
 *
 * 以前是「watch(playing) → play()」加「watch(path) → play()」两处各写一遍，且把
 * play() 的失败一律当成「放不了」写回 `playing = false`。换曲时 `<audio :src>` 的
 * 更新发生在渲染阶段，而 pre 阶段调用的 play() 打在**旧源**上，紧接着被新源的
 * load 打断并抛 AbortError —— 于是新歌刚换上来就被记成「播放失败」：
 * 界面停在暂停键、声音没了，看起来就是「列表循环 / 随机 / 单曲循环都不生效」，
 * 必须手动点一次悬浮控件的播放键才继续。现在只把 AbortError（换源打断）当成
 * 「不是失败」：新的源会自己再走一遍 syncPlayback。编码不支持 / 自动播放被拦
 * 这类真失败照旧把状态改回暂停 —— 让界面和「没有声音」保持一致。
 */
let playSeq = 0

async function syncPlayback() {
  const element = audio.value
  if (!element) return
  if (!player.state.playing) {
    element.pause()
    return
  }
  const seq = ++playSeq
  try {
    await element.play()
  } catch (err) {
    // 这次尝试已经被更晚的一次操作取代（换曲 / 暂停 / 再次播放）：结果没有意义
    if (seq !== playSeq) return
    const name = err instanceof DOMException ? err.name : ''
    // 换源打断：新音源会自己再走一遍 syncPlayback，这次结果不算失败
    if (name === 'AbortError') return
    player.state.playing = false
  }
}

watch(
  () => player.state.playing,
  () => {
    void syncPlayback()
  },
)

// 换曲：先复位进度与歌词，等 `<audio>` 的 src 真正写进 DOM 之后再播。
// 不等这一帧，play() 就会打在上一首的音源上（见 syncPlayback 注释）。
watch(
  () => currentTrack.value?.path,
  () => {
    player.state.currentTime = 0
    player.state.duration = 0
    coverFailed.value = false
    void nextTick().then(syncPlayback)
  },
)

// 音量绑定：换元素（首次渲染/切歌重建）时重新挂，卸载时解绑
let detachVolume: (() => void) | null = null
watch(audio, (element) => {
  detachVolume?.()
  detachVolume = element ? bindVolume(element) : null
  // 播放条刚挂上音频元素（首次出条 / 换形态重建）时，把「该播还是该停」补齐：
  // 这一帧之前 play() 都没有落脚点，watcher 那两次调用会被空元素直接返回
  if (element) void syncPlayback()
})

// 在别处（视频播放器、设置）调过音量时，音乐条这边也要跟上
watch(
  () => [volume.state.volume, volume.state.muted],
  () => applyVolume(audio.value),
)

onMounted(() => {
  document.addEventListener('click', onDocumentClick)
})

onBeforeUnmount(() => {
  detachVolume?.()
  document.removeEventListener('click', onDocumentClick)
  if (discTapTimer !== null) window.clearTimeout(discTapTimer)
  if (miniVolRaf !== null) window.cancelAnimationFrame(miniVolRaf)
  if (miniVolLeaveTimer !== null) window.clearTimeout(miniVolLeaveTimer)
})
</script>

<template>
  <!--
    歌词面板与播放列表：fixed 兄弟节点，各自淡入淡出。
    注意 v-if 必须带上 currentTrack —— 过渡只能感知「自己子节点」的 v-if，
    若改用外层 <template v-if> 包住整棵树，收歌时整棵子树会被瞬间卸载，动画全程不触发。
  -->
  <Transition name="fade">
    <div
      v-if="currentTrack && expanded"
      data-testid="music-lyrics-panel"
      class="music-floating-panel fixed inset-x-0 bottom-[calc(84px+env(safe-area-inset-bottom,0px))] z-40 mx-auto flex h-64 w-full max-w-md flex-col overflow-hidden rounded-2xl border border-line bg-panel/95 shadow-2xl backdrop-blur-xl lg:bottom-[calc(130px+env(safe-area-inset-bottom,0px))] lg:max-w-lg"
    >
      <div class="border-b border-line/60 px-4 py-2 text-center">
        <p class="truncate text-sm font-medium text-ink">{{ displayTitle }}</p>
        <p class="truncate text-[12px] text-muted">{{ displayArtist }}</p>
      </div>
      <div v-if="player.state.lyrics" ref="lyricBox" class="min-h-0 flex-1 overflow-y-auto px-4 py-3">
        <p
          v-for="(line, index) in player.state.lyrics"
          :key="index"
          :data-line="index"
          class="py-1.5 text-center text-[14px] transition-colors"
          :class="index === activeLyric ? 'font-medium text-accent' : 'text-muted'"
        >
          {{ line.text || '···' }}
        </p>
      </div>
      <p class="grid flex-1 place-items-center px-6 text-center text-xs text-muted" v-else>
        {{ player.state.lyricError || t('gallery.player.noLyricText') }}
      </p>
    </div>
  </Transition>

  <!--
    播放列表抽屉（8.4.7）：PC 贴底栏右上方，移动端占下半屏。
    z-30 低于控制条的 z-40，且不加遮罩 —— 展开时控制条仍可点。
  -->
  <Transition name="fade">
    <div
      v-if="currentTrack && listOpen"
      data-testid="music-playlist"
      :class="drawerOffset"
      class="music-playlist-panel fixed inset-x-0 z-30 flex h-[50vh] flex-col overflow-hidden rounded-t-2xl border border-line bg-panel/95 shadow-2xl backdrop-blur lg:inset-x-auto lg:right-4 lg:h-auto lg:max-h-[60vh] lg:w-80 lg:rounded-2xl"
    >
      <div class="flex shrink-0 items-center gap-2 border-b border-line/60 px-4 py-2.5">
        <p class="min-w-0 flex-1 truncate text-sm font-medium text-ink">
          {{ t('gallery.player.playlist') }}
        </p>
        <span class="shrink-0 text-[12px] text-muted">
          {{ t('gallery.player.playlistCount', { count: player.state.queue.length }) }}
        </span>
        <button
          v-if="player.state.queue.length > 0"
          class="-mr-1 grid min-h-11 shrink-0 place-items-center rounded px-2 text-xs text-muted transition-colors active:bg-elevated md:min-h-0 md:py-1 md:text-[12px] md:hover:text-ink"
          @click="player.clearQueue(); listOpen = false"
        >
          {{ t('gallery.player.playlistClear') }}
        </button>
      </div>

      <div class="min-h-0 flex-1 overflow-y-auto py-1">
        <p v-if="player.state.queue.length === 0" class="px-4 py-8 text-center text-xs text-muted">
          {{ t('gallery.player.playlistEmpty') }}
        </p>
        <button
          v-for="(track, index) in player.state.queue"
          :key="`${track.path}-${index}`"
          class="flex min-h-14 w-full items-center gap-2.5 px-3 py-2.5 text-left transition-colors active:bg-elevated/60 md:min-h-0 md:py-2 md:hover:bg-elevated/60"
          :class="index === player.state.index ? 'bg-elevated/40' : ''"
          @click="player.jump(index)"
        >
          <span
            class="w-5 shrink-0 text-center text-[12px] tabular-nums"
            :class="index === player.state.index ? 'text-accent' : 'text-muted'"
          >
            <AppIcon v-if="index === player.state.index && player.state.playing" name="volume" :size="12" />
            <template v-else>{{ index + 1 }}</template>
          </span>
          <span class="min-w-0 flex-1">
            <span
              class="block truncate text-[14px]"
              :class="index === player.state.index ? 'font-medium text-accent' : 'text-ink'"
            >
              {{ trackTitle(track.path, track.title, track.name) }}
            </span>
            <span class="block truncate text-[12px] text-muted">
              {{ track.artist ?? track.folder }}
            </span>
          </span>
        </button>
      </div>
    </div>
  </Transition>

  <!--
    播放条（v4.5.4）：整体结构对齐参考稿 —— 进度独占顶行，下面**一行连排**：
    曲目（封面 + 歌名 + 歌手）｜ 内联歌词（sm 起有竖线分隔）｜ 控件。
    断点也跟参考稿一致：<lg 铺满底部（单行 + 浮在条外右上角的窗口键），
    lg+ 才浮起来占 60% 宽。参考稿在 <900 时也是这套「一行 + 窗口键」结构。
  -->
  <Transition name="slide-up">
    <div
      v-if="currentTrack && player.state.barStyle === 'classic'"
      class="music-bar-root music-classic-root pointer-events-none fixed inset-x-0 z-40 flex justify-center"
    >
      <div
        class="group/bar pointer-events-auto relative w-full border-t border-line bg-panel/95 backdrop-blur-2xl backdrop-saturate-150 lg:mb-6 lg:w-[60%] lg:min-w-[820px] lg:rounded-[20px] lg:border lg:shadow-[0_10px_30px_-8px_rgba(0,0,0,0.45)]"
        data-testid="music-bar"
      >
        <!--
          右上角外侧窗口键（参考稿 .window-ctrl，只留关闭）：浮在条外 -14px，
          hover 整条、键盘聚焦或触屏（无 hover）时常显。
          锁常驻是无效功能（条本来就是常驻浮层，锁上只是让关闭键失灵），已删除。
        -->
        <div
          class="absolute -top-4 right-3 z-20 flex gap-1.5 opacity-0 transition-opacity duration-200 group-hover/bar:opacity-100 focus-within:opacity-100 md:-top-3.5 lg:right-5 [@media(hover:none)]:opacity-100"
        >
          <button
            class="hit-slop relative grid size-8 place-items-center rounded-full border border-line bg-panel text-muted shadow-sm transition-all hover:scale-110 hover:border-transparent hover:bg-red-500/85 hover:text-white md:size-6"
            :title="t('gallery.player.close')"
            data-testid="music-bar-close"
            @click="closePlayer"
          >
            <AppIcon name="close" :size="12" />
          </button>
        </div>

        <div class="px-3 pb-2 pt-2 lg:px-6 lg:py-3.5">
          <!-- ① 全宽进度行：时间 – 细滑条 – 时长 -->
          <div class="flex items-center gap-2.5 lg:gap-3">
            <span class="w-[34px] shrink-0 text-center text-[11px] tabular-nums text-muted">
              {{ fmt(player.state.currentTime) }}
            </span>
            <input
              type="range"
              min="0"
              :max="Math.max(player.state.duration, 0.1)"
              step="0.1"
              :value="player.state.currentTime"
              class="music-range min-w-0 flex-1"
              :style="{ backgroundImage: rangeBackground }"
              :title="t('gallery.player.progress')"
              @input="onSeekInput"
              @change="onSeekCommit"
              @pointerdown="seeking = true"
            />
            <span class="w-[34px] shrink-0 text-center text-[11px] tabular-nums text-muted">
              {{ fmt(player.state.duration) }}
            </span>
          </div>

          <!-- ② 单行：曲目 ｜ 内联歌词 ｜ 控件 -->
          <div class="mt-1.5 flex items-center gap-2 lg:mt-2.5 lg:gap-3">
            <div class="flex min-w-0 flex-1 items-center gap-2 sm:flex-none lg:gap-2.5">
              <span
                class="relative hidden size-8 shrink-0 place-items-center overflow-hidden rounded-lg bg-accent sm:grid lg:size-10 lg:rounded-xl lg:shadow-[0_4px_12px_rgba(0,0,0,0.15)]"
              >
                <span v-if="!showCover" class="size-1.5 rounded-full bg-white/90 lg:size-2" />
                <img
                  v-else
                  :src="coverUrl(currentTrack.path)"
                  alt=""
                  class="size-full object-cover"
                  @error="coverFailed = true"
                />
              </span>
              <div class="min-w-0 flex-1 sm:max-w-[190px] sm:flex-none lg:max-w-[180px]">
                <button
                  class="block w-full truncate text-left text-[12px] font-semibold leading-[1.25] text-ink transition-colors hover:text-accent lg:text-[13px]"
                  :title="displayTitle"
                  @click="toggleLyrics"
                >
                  {{ displayTitle }}
                </button>
                <!-- 歌手：永远占一行，没有 ID3 就写「未知歌手」，不让这块空掉 -->
                <p
                  class="truncate text-[10px] leading-[1.25] text-muted sm:mt-0.5 sm:text-[11px]"
                  :title="displayArtist"
                >
                  {{ displayArtist }}
                </p>
                <!-- 窄屏没有内联歌词区，第三行补上歌词 / 「无歌词」占位 -->
                <p
                  class="truncate text-[10px] leading-[1.25] sm:hidden"
                  :class="inlineLyricIsPlaceholder ? 'text-muted' : 'text-accent/80'"
                  :title="inlineLyric"
                >
                  {{ inlineLyric }}
                </p>
              </div>
            </div>

            <!-- 内联歌词（参考稿 .lyrics-inline）：sm 起有竖线分隔，剩下的宽度全给它 -->
            <div
              class="hidden h-6 min-w-0 flex-1 items-center overflow-hidden border-l border-line pl-3 sm:flex"
              data-testid="music-bar-lyric"
            >
              <p
                class="w-full truncate text-[12px] font-medium leading-none lg:text-[13px]"
                :class="inlineLyricIsPlaceholder ? 'text-muted' : 'text-accent'"
                :title="inlineLyric"
              >
                {{ inlineLyric }}
              </p>
            </div>

            <div class="flex shrink-0 items-center gap-0 sm:gap-1 lg:gap-2">
              <!--
                音量（参考稿 .vol-popup）：声音键 + 上方竖排滑条。
                桌面上同时保留参考稿那根横向细轨（lg 起），窄屏只有这颗键。
              -->
              <div class="vol-wrap relative hidden sm:block" data-testid="music-volume-wrap" @click.stop>
                <button
                  class="grid size-[26px] shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated lg:size-6"
                  :class="volume.muted ? 'text-accent' : 'text-muted hover:text-ink'"
                  :title="volumeTitle"
                  data-testid="music-bar-volume"
                  @click="toggleVolume"
                  @wheel.prevent="onVolumeWheel"
                >
                  <AppIcon :name="volumeIcon" :size="15" />
                </button>
                <!--
                  弹层常驻 DOM（参考稿 .vol-popup-slider 也是靠 opacity 切换）：
                  点击锁定用 `.is-open`，<lg 且真指针设备上悬停即展开，隐藏时下沉 4px。
                -->
                <div
                  class="vol-popup absolute bottom-full left-1/2 mb-1 h-24 w-9 rounded-[18px] border border-line bg-panel shadow-2xl"
                  :class="{ 'is-open': volOpen }"
                  data-testid="music-volume-popup"
                >
                  <div class="relative h-full w-full">
                    <input
                      type="range"
                      min="0"
                      max="1"
                      step="0.01"
                      :value="volume.sliderValue"
                      :title="t('gallery.player.volume')"
                      class="music-range is-volume vol-vertical w-[72px]"
                      :style="{ backgroundImage: volumeBackground }"
                      data-testid="music-volume-slider"
                      @input="onVolumeInput"
                      @wheel.prevent="onVolumeWheel"
                    />
                  </div>
                </div>
              </div>

              <!-- 桌面横向音量细轨（参考稿 .vol-horizontal，lg 起才有位置放） -->
              <input
                type="range"
                min="0"
                max="1"
                step="0.01"
                :value="volume.sliderValue"
                :title="volumeTitle"
                class="music-range is-volume hidden w-16 min-w-0 shrink-0 cursor-pointer lg:block"
                :style="{ backgroundImage: volumeBackground }"
                @input="onVolumeInput"
                @wheel.prevent="onVolumeWheel"
              />

              <!-- 模式键：桌面 32px 方角描边（参考稿 .mode-btn），非列表循环时 accent 高亮 -->
              <button
                class="grid size-10 shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated active:bg-elevated md:size-[26px] lg:size-8 lg:rounded-lg lg:border lg:active:scale-90"
                :class="
                  player.state.mode === 'loop'
                    ? 'text-muted hover:text-ink lg:border-line lg:hover:border-muted/40'
                    : 'text-accent lg:border-accent lg:bg-accent/10'
                "
                :title="modeLabel"
                data-testid="music-bar-mode"
                @click="cycleMode"
              >
                <AppIcon :name="modeIcon" :size="15" />
              </button>

              <button
                class="grid size-10 shrink-0 place-items-center rounded-full text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated active:scale-90 md:size-[26px] lg:size-9"
                :title="t('gallery.player.prev')"
                @click="player.prev()"
              >
                <AppIcon name="prevSolid" :size="16" filled />
              </button>
              <button
                class="grid size-11 shrink-0 place-items-center rounded-full bg-accent text-white play-glow transition-all hover:scale-105 hover:brightness-110 active:scale-95 md:size-8 lg:size-11"
                :title="player.state.playing ? t('gallery.player.pause') : t('gallery.player.play')"
                data-testid="music-bar-play"
                @click="player.toggle()"
              >
                <AppIcon :name="playIcon" :size="15" filled />
              </button>
              <button
                class="grid size-10 shrink-0 place-items-center rounded-full text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated active:scale-90 md:size-[26px] lg:size-9"
                :title="t('gallery.player.next')"
                @click="player.next()"
              >
                <AppIcon name="nextSolid" :size="16" filled />
              </button>

              <!-- 歌单：参考稿没有这个入口，本项目保留（否则桌面端打不开播放列表） -->
              <button
                class="grid size-10 shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated active:bg-elevated md:size-[26px] lg:size-8 lg:rounded-lg lg:border lg:active:scale-90"
                :class="
                  listOpen
                    ? 'text-accent lg:border-accent lg:bg-accent/10'
                    : 'text-muted hover:text-ink lg:border-line lg:hover:border-muted/40'
                "
                :title="t('gallery.player.playlist')"
                data-testid="music-bar-playlist"
                @click="toggleList"
              >
                <AppIcon name="list" :size="15" />
              </button>
              <button
                class="hidden size-7 shrink-0 place-items-center rounded-full text-muted transition-colors hover:bg-elevated hover:text-ink sm:grid lg:size-8 lg:rounded-lg lg:border lg:border-line lg:hover:border-muted/40"
                :title="t('gallery.player.styleMinimal')"
                data-testid="music-bar-minimize"
                @click="switchStyle('minimal')"
              >
                <AppIcon name="disc" :size="16" />
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  </Transition>

  <!--
    极简形态（v4.5.1 对齐参考稿）：右下角 64px 黑胶胶囊。
    唱片 48px 停在右侧（right/top 各 8px），桌面 hover 向左展开成 300px 面板；
    触屏点唱片展开/收起，双击还原标准条。关闭键浮在胶囊右上方外侧、hover 才出现。
  -->
  <Transition name="slide-up">
    <div
      v-if="currentTrack && player.state.barStyle === 'minimal'"
      class="music-bar-root music-minimal-root pointer-events-none fixed right-5 z-40"
      data-testid="music-bar-minimal"
      @mouseover="onMiniPointerOver"
      @mouseout="onMiniPointerOut"
    >
      <button
        class="hit-slop pointer-events-auto absolute -top-4 right-2 z-20 grid size-8 place-items-center rounded-full border border-line bg-panel text-muted shadow-sm transition-all hover:scale-110 hover:border-transparent hover:bg-red-500/85 hover:text-white focus-visible:opacity-100 md:-top-3.5 md:size-6 [@media(hover:none)]:opacity-100"
        :class="miniExpanded ? 'opacity-100' : 'opacity-0 [@media(hover:none)]:opacity-100'"
        :title="t('gallery.player.close')"
        data-testid="music-bar-close"
        @click="closePlayer"
      >
        <AppIcon name="close" :size="12" />
      </button>

      <div
        ref="miniCapsule"
        class="pointer-events-auto relative flex h-16 items-center rounded-full border border-line bg-panel/95 shadow-[0_10px_30px_-10px_rgba(0,0,0,0.55)] backdrop-blur-2xl backdrop-saturate-150 transition-[width] duration-[400ms] ease-[cubic-bezier(0.22,1,0.36,1)]"
        :class="miniExpanded ? 'w-[min(340px,calc(100vw-1.5rem))]' : 'w-16'"
      >
        <!--
          展开面板：右侧留 64px 给唱片；按钮顺序对齐参考稿 ——
          音量 / 模式 / 上一首 / 播放 / 下一首，末尾只多留一个本项目的歌单入口。
          面板内容交给这层 overflow-hidden 裁剪（胶囊本身要 overflow 可见，
          否则音量竖排弹层会被切掉 —— 参考稿 .mini-body 也是 overflow:visible）。
        -->
        <div class="pointer-events-none absolute inset-0 overflow-hidden rounded-full">
        <div
          class="absolute inset-y-0 left-0 right-16 flex items-center pl-4 opacity-0 transition-opacity duration-200"
          :class="miniExpanded ? 'pointer-events-auto opacity-100' : 'opacity-0'"
        >
          <div class="mr-1.5 min-w-0 flex-1">
            <p class="truncate text-[13px] font-semibold leading-tight text-ink">
              {{ displayTitle }}
            </p>
            <p
              class="truncate text-[11px] leading-tight"
              :class="subtitleIsLyric ? 'text-accent/80' : 'text-muted'"
            >
              {{ displaySubtitle }}
            </p>
          </div>
          <div class="flex shrink-0 items-center">
            <!-- 音量：静音/取消静音 + 向上的竖排滑条（参考稿 .m-vol-popup + #vol3） -->
            <button
              ref="miniVolBtn"
              class="hidden size-6 shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated hover:text-ink sm:grid"
              :class="volume.muted ? 'text-accent' : 'text-muted'"
              :title="volumeTitle"
              data-testid="music-bar-mini-volume"
              @click="onMiniVolumeClick"
              @wheel.prevent="onVolumeWheel"
              @mouseenter="canHover && openMiniVol()"
              @mouseleave="scheduleMiniVolClose"
            >
              <AppIcon :name="volumeIcon" :size="14" />
            </button>
            <!-- 模式：列表 / 单曲 / 随机，非列表循环时高亮 -->
            <button
              class="hidden size-6 shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated sm:grid"
              :class="player.state.mode === 'loop' ? 'text-muted hover:text-ink' : 'text-accent'"
              :title="modeLabel"
              data-testid="music-bar-mini-mode"
              @click="cycleMode"
            >
              <AppIcon :name="modeIcon" :size="14" />
            </button>
            <button
              class="grid size-10 shrink-0 place-items-center rounded-full text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated sm:size-6"
              :title="t('gallery.player.prev')"
              data-testid="music-bar-mini-prev"
              @click="player.prev()"
            >
              <AppIcon name="prevSolid" :size="15" filled />
            </button>
            <button
              class="grid size-11 shrink-0 place-items-center rounded-full bg-accent text-white play-glow transition-transform active:scale-95 sm:mx-0.5 sm:size-7"
              :title="player.state.playing ? t('gallery.player.pause') : t('gallery.player.play')"
              data-testid="music-bar-mini-play"
              @click="player.toggle()"
            >
              <AppIcon :name="playIcon" :size="14" filled />
            </button>
            <button
              class="grid size-10 shrink-0 place-items-center rounded-full text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated sm:size-6"
              :title="t('gallery.player.next')"
              data-testid="music-bar-mini-next"
              @click="player.next()"
            >
              <AppIcon name="nextSolid" :size="15" filled />
            </button>
            <!-- 歌单：参考稿没有这个入口，本项目保留（否则极简形态下打不开列表） -->
            <button
              class="grid size-10 shrink-0 place-items-center rounded-full transition-colors hover:bg-elevated active:bg-elevated sm:size-6"
              :class="listOpen ? 'text-accent' : 'text-muted hover:text-ink'"
              :title="t('gallery.player.playlist')"
              data-testid="music-bar-mini-playlist"
              @click="toggleList"
            >
              <AppIcon name="list" :size="14" />
            </button>
          </div>
        </div>
        </div>

        <!--
          极简面板的竖排音量弹层（参考稿 .m-vol-popup）：贴在音量键正上方 4px，
          胶囊 overflow 可见所以不会被裁；`.vol-popup` 自带 4px 下沉动画与桥接块。
        -->
        <div
          class="vol-popup absolute bottom-12 z-30 h-24 w-9 rounded-[18px] border border-line bg-panel shadow-2xl"
          :class="{ 'is-open': miniVolOpen }"
          :style="{ left: `${miniVolLeft}px` }"
          data-testid="music-mini-volume-popup"
          @mouseenter="cancelMiniVolClose"
          @mouseleave="scheduleMiniVolClose"
        >
          <input
            type="range"
            min="0"
            max="1"
            step="0.01"
            :value="volume.sliderValue"
            :title="t('gallery.player.volume')"
            class="music-range is-volume vol-vertical w-[72px]"
            :style="{ backgroundImage: volumeBackground }"
            data-testid="music-mini-volume-slider"
            @input="onVolumeInput"
            @wheel.prevent="onVolumeWheel"
          />
        </div>

        <!--
          唱片本体（参考稿 .record）：64px 胶囊里嵌 48px 黑胶 —— 深色同心纹路 + 一圈柔光，
          中心标贴换成封面（保留信息量），正中一枚小轴孔；播放时纹路随盘点转动。
          三条硬约束（v4.6.10，为了「看起来是正圆」）：
          1. **圆形轮廓由不旋转的外层决定**：外层给底色 + `ring-inset` 1px 描边，只有里层
             纹路在转，且四周内缩 1px。以前整块连描边一起转，圆边每秒被重采样一次，
             再叠上被 inline `box-shadow` 顶掉的 `ring-1`，轮廓就只剩渐变条纹的锯齿。
          2. **描边必须走 Tailwind 的 `ring-inset`**：内联 `style="box-shadow: …"` 会把
             Tailwind 拼在同一属性里的 ring 整条覆盖掉，等于没有描边。
          3. **纹路用 SVG 正圆**，不用 `repeating-radial-gradient`：后者在 48px 上按像素格
             量化，靠边的条带相位随角度变化，圆边被啃出缺口，看着右侧比左侧宽一圈。
          4. **水平定位用右侧固定偏移，不能 left-1/2**：胶囊收起是 64px、展开是 340px，
             left-1/2 是相对整个胶囊居中，展开后唱片会跑到面板中间压住按钮。
             右偏移 7px + 1px 边框 = 外缘 8px，收起时左右正好各 8px（v4.6.11）。
        -->
        <button
          type="button"
          class="absolute right-[7px] top-1/2 grid size-12 -translate-y-1/2 place-items-center rounded-full transition-transform duration-200 hover:scale-105 active:scale-95"
          :title="t('gallery.player.discHint')"
          @click="onDiscClick"
        >
          <span
            class="relative block size-12 overflow-hidden rounded-full bg-[#0d0d13] shadow-[0_4px_12px_rgba(0,0,0,0.42)] ring-1 ring-inset ring-white/15"
          >
            <!-- 盘面柔光：不随盘转，像固定的顶光 -->
            <span
              class="absolute inset-0 rounded-full"
              style="background: radial-gradient(circle at 32% 24%, rgba(255, 255, 255, 0.12), rgba(255, 255, 255, 0) 52%)"
            />
            <!-- 纹路层：唯一参与旋转的一层，四周内缩 1px 让外缘永远由外层描边兜底 -->
            <span
              class="music-grooves absolute inset-px block rounded-full"
              :class="{ 'is-playing': player.state.playing }"
            >
              <svg viewBox="0 0 46 46" class="absolute inset-0 size-full" aria-hidden="true">
                <g fill="none" stroke="#ffffff" stroke-opacity="0.13" stroke-width="0.7">
                  <circle cx="23" cy="23" r="21.4" />
                  <circle cx="23" cy="23" r="20.2" />
                  <circle cx="23" cy="23" r="19" />
                  <circle cx="23" cy="23" r="17.8" />
                  <circle cx="23" cy="23" r="16.6" />
                  <circle cx="23" cy="23" r="15.4" />
                  <circle cx="23" cy="23" r="14.2" />
                  <circle cx="23" cy="23" r="13" />
                  <circle cx="23" cy="23" r="11.9" />
                </g>
              </svg>
              <span
                class="absolute inset-[30%] overflow-hidden rounded-full bg-accent ring-1 ring-black/50"
              >
                <img
                  v-if="showCover"
                  :src="coverUrl(currentTrack.path)"
                  alt=""
                  class="size-full object-cover"
                  @error="coverFailed = true"
                />
              </span>
              <span class="absolute inset-[46%] rounded-full bg-[#0d0d13]" />
            </span>
          </span>
        </button>
      </div>
    </div>
  </Transition>

  <audio
    v-if="currentTrack"
    ref="audio"
    data-testid="music-bar-audio"
    :src="rawUrl(currentTrack.path)"
    :loop="player.state.mode === 'one'"
    preload="metadata"
    @timeupdate="onTimeUpdate"
    @loadedmetadata="onLoaded"
    @ended="onEnded"
  />
</template>


<style scoped>
/* 经典条：手机端坐在底部 Tab 上方；桌面保持原贴底 */
.music-classic-root {
  bottom: 0;
  padding-bottom: env(safe-area-inset-bottom, 0px);
}
.music-minimal-root {
  bottom: calc(20px + env(safe-area-inset-bottom, 0px));
}
.music-floating-panel {
  bottom: calc(84px + env(safe-area-inset-bottom, 0px));
}
@media (max-width: 1023.98px) {
  .music-floating-panel,
  .music-playlist-panel {
    bottom: calc(var(--tabbar-h) + 6.5rem);
  }
}
@media (max-width: 767.98px) {
  .music-classic-root {
    bottom: var(--tabbar-h);
    padding-bottom: 0;
  }
  .music-minimal-root {
    right: 1rem;
    bottom: calc(var(--tabbar-h) + 12px);
  }
}
@media (min-width: 1024px) {
  .music-floating-panel {
    bottom: calc(130px + env(safe-area-inset-bottom, 0px));
  }
}
</style>