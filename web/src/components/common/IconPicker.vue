<script setup lang="ts">
/**
 * 图标选择器（v4.9.70）：按钮 + 浮层图标宫格。
 *
 * 原来是原生 `<select>` 列 icon 名字 —— 用户面对 `folderOpen`、`chevronLeft` 这类
 * 英文标识符根本不知道选的是什么。这里按 SortMenu 的同一套轻量浮层范式
 * （Teleport + fixed 定位 + 点外/Esc/滚动收起）自绘宫格，每个格子就是图标本身。
 *
 * 值域是任意字符串：配置源码模式可能写入图标集之外的值（或空），组件不丢值 ——
 * 触发按钮照常回显（未知值显示原文），宫格里只是没有高亮格子，选了才覆盖。
 *
 * 不压 useBackClose 哨兵：和 SortMenu 一样属于「一闪即收」的轻量菜单，
 * 物理返回键离开页面是预期行为，压哨兵反而多一步。
 */
import { computed, ref } from 'vue'
import AppIcon from './AppIcon.vue'
import { useAnchorPopover } from '../../composables/useAnchorPopover'
import { ICONS, isIconName, type IconName } from './icons'

const props = withDefaults(
  defineProps<{
    modelValue: string
    /** 空值（= 默认图标）在触发按钮上显示的文字，由调用方传入 i18n 文案 */
    defaultLabel: string
    /** 触发按钮的可访问名 */
    ariaLabel?: string
  }>(),
  { ariaLabel: '' },
)
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>()

/**
 * 宫格只放「当一张服务卡片的图标说得通」的图标（v4.9.70 从全集里筛过）：
 * 纯界面控件（箭头、对勾、汉堡、音量三档、实心播放族…）出现在卡片上没有语义，
 * 全集 70+ 枚摊开反而难找。图标集之外的存量值不受影响（见文件头注释）。
 */
const PICKABLE: IconName[] = [
  'home',
  'folder',
  'folderOpen',
  'gallery',
  'grid',
  'rows',
  'terminal',
  'gear',
  'users',
  'chip',
  'file',
  'fileText',
  'archive',
  'image',
  'video',
  'film',
  'audio',
  'disc',
  'play',
  'list',
  'search',
  'globe',
  'link',
  'share',
  'download',
  'upload',
  'shield',
  'lock',
  'eye',
  'info',
  'sparkle',
  'heart',
  'edit',
  'save',
  'refresh',
  'trash',
  'sun',
  'moon',
].filter((name): name is IconName => name in ICONS)

/** 触发按钮上的图标：合法名字直接渲染，未知值退回 grid（值本身不动） */
const triggerIcon = computed<IconName>(() =>
  isIconName(props.modelValue) ? props.modelValue : 'grid',
)
/** 空值显示「默认」；合法名字直接显示（帮助区分形近图标）；未知值显示原文，让用户知道现在是什么 */
const triggerLabel = computed(() =>
  props.modelValue ? props.modelValue : props.defaultLabel,
)

/** 浮层宽 300px、估算高 292px（8 列宫格 + 内边距），定位与关闭交给共享 composable */
const wrapEl = ref<HTMLElement | null>(null)
const triggerEl = ref<HTMLElement | null>(null)
const panelEl = ref<HTMLElement | null>(null)
const { open, panelStyle, toggle } = useAnchorPopover({
  wrapEl,
  triggerEl,
  panelEl,
  width: 300,
  estimatedHeight: 292,
})

function pick(value: string) {
  emit('update:modelValue', value)
  open.value = false
}
</script>

<template>
  <div ref="wrapEl" class="relative inline-block">
    <button
      ref="triggerEl"
      type="button"
      class="flex items-center gap-1.5 rounded-lg border border-line bg-elevated px-2 py-1.5 text-xs transition-colors hover:border-accent/40 hover:text-ink"
      :class="open ? 'border-accent/40 text-ink' : 'text-muted'"
      :aria-expanded="open"
      :aria-label="props.ariaLabel || undefined"
      :data-value="props.modelValue"
      data-testid="service-icon"
      @click="toggle"
    >
      <AppIcon :name="triggerIcon" :size="14" />
      <span class="max-w-24 truncate font-mono text-[11px]">{{ triggerLabel }}</span>
      <svg
        class="size-2.5 text-muted transition-transform duration-200"
        :class="open ? 'rotate-180' : ''"
        viewBox="0 0 8 8"
        aria-hidden="true"
      >
        <path d="M4 7 1 3h6z" fill="currentColor" />
      </svg>
    </button>

    <Teleport to="body">
      <Transition name="anchor-pop">
        <div
          v-if="open"
          ref="panelEl"
          class="fixed z-50 rounded-lg border border-line bg-panel p-2 shadow-lg"
          :style="panelStyle"
          data-testid="service-icon-pop"
        >
          <div class="grid grid-cols-8 gap-1">
            <!-- 默认（清空自定义图标） -->
            <button
              type="button"
              class="grid h-8 place-items-center rounded text-muted transition-colors hover:bg-elevated hover:text-ink"
              :class="!props.modelValue ? 'bg-elevated text-ink ring-1 ring-accent/50' : ''"
              :title="props.defaultLabel"
              data-testid="service-icon-default"
              @click="pick('')"
            >
              <span class="font-mono text-[10px] leading-none">--</span>
            </button>
            <button
              v-for="name in PICKABLE"
              :key="name"
              type="button"
              class="grid h-8 place-items-center rounded text-muted transition-colors hover:bg-elevated hover:text-ink"
              :class="props.modelValue === name ? 'bg-elevated text-ink ring-1 ring-accent/50' : ''"
              :title="name"
              :data-icon="name"
              :data-testid="`service-icon-tile-${name}`"
              @click="pick(name)"
            >
              <AppIcon :name="name" :size="16" />
            </button>
          </div>
        </div>
      </Transition>
    </Teleport>
  </div>
</template>
