<script setup lang="ts">
/**
 * 聚合主页：核心入口 + 由 config.toml 的 [[services]] 驱动的外部服务卡片。
 * 服务卡片直接在新标签打开反代地址 /proxy/{id}/（后端已剥离 X-Frame-Options
 * 并可注入 Header），不在本站内嵌 iframe（设计文档 3.6 v3.5.2 纠偏）。
 */
import { onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { RouterLink } from 'vue-router'
import AppIcon from '../components/common/AppIcon.vue'
import type { IconName } from '../components/common/icons'
import { isIconName } from '../components/common/icons'
import { withBase } from '../lib/base'

interface Entry {
  to: string
  /** i18n key 前缀（如 portal.entries.files） */
  key: string
  icon: IconName
  tone: string
  /** 标题与箭头 hover 时的颜色（完整类名，Tailwind 需静态可扫描） */
  hoverTone: string
  /** 只在手机端显示的快捷磁贴（PC 保持原有三张大卡片） */
  mobileOnly?: boolean
}

/** 二级入口（手机）：原来收在底部「更多」面板里的页面，迁到聚合主页后底部 Tab 只留 4 个 */
interface SecondaryEntry {
  to: string
  /** 直接复用侧边栏导航文案，避免同一入口维护两份翻译 */
  label: string
  icon: IconName
  tone: string
  /** 占满整行：奇数个入口时最后一个铺满，避免右下角落单半格 */
  wide?: boolean
}

interface ServiceCard {
  id: string
  name: string
  icon?: string
  target_url: string
}

const entries: Entry[] = [
  {
    to: '/files',
    key: 'portal.entries.files',
    icon: 'folder',
    tone: 'bg-accent-soft text-accent',
    hoverTone: 'group-hover:text-accent',
  },
  {
    to: '/downloads',
    key: 'portal.entries.downloads',
    icon: 'download',
    tone: 'bg-violet-500/15 text-violet-500',
    hoverTone: 'group-hover:text-violet-500',
    mobileOnly: true,
  },
  {
    to: '/photos',
    key: 'portal.entries.photos',
    icon: 'gallery',
    tone: 'bg-blue-500/15 text-blue-500',
    hoverTone: 'group-hover:text-blue-500',
  },
  {
    to: '/terminal',
    key: 'portal.entries.terminal',
    icon: 'terminal',
    tone: 'bg-emerald-500/15 fg-ok',
    hoverTone: 'group-hover:fg-ok',
  },
]

const secondaryEntries: SecondaryEntry[] = [
  { to: '/cinema', label: 'common.nav.cinema', icon: 'film', tone: 'bg-rose-500/15 text-rose-500' },
  { to: '/music', label: 'common.nav.music', icon: 'audio', tone: 'bg-amber-500/15 text-amber-500' },
  { to: '/shares', label: 'common.nav.shares', icon: 'link', tone: 'bg-cyan-500/15 text-cyan-500' },
  { to: '/settings', label: 'common.nav.settings', icon: 'gear', tone: 'bg-slate-500/15 text-slate-500' },
  {
    to: '/ecosystem',
    label: 'common.nav.ecosystem',
    icon: 'sparkle',
    tone: 'bg-fuchsia-500/15 text-fuchsia-500',
    wide: true,
  },
]

const { t } = useI18n()
const services = ref<ServiceCard[]>([])

/** 卡片打开地址：走内置反代，保留 inject_headers / 混合内容规避能力；子路径部署需带前缀 */
function serviceHref(service: ServiceCard): string {
  return withBase(`/proxy/${service.id}/`)
}

/** 卡片图标：合法名字用配置值，空值/未知值（源码模式手写）退回 grid，不让 AppIcon 拿到非法名 */
function serviceIcon(service: ServiceCard): IconName {
  return service.icon && isIconName(service.icon) ? service.icon : 'grid'
}

onMounted(async () => {
  try {
    const res = await fetch('/api/config')
    if (!res.ok) return
    const config = (await res.json()) as { services?: ServiceCard[] }
    services.value = config.services ?? []
  } catch {
    /* 后端未就绪时静默降级 */
  }
})
</script>

<template>
  <section class="relative mx-auto w-full max-w-5xl px-4 py-5 md:px-10 md:py-20">
    <!-- 顶部柔光：压到 10% 且缩小，避免浅色主题下大面积泛紫刺眼 -->
    <div
      class="pointer-events-none absolute top-0 left-1/4 size-64 rounded-full bg-accent/10 blur-[100px]"
    />

    <div class="relative">
      <!-- 顶部只留品牌与运行状态：欢迎词在大屏/手机上都是占地方的套话，已移除 -->
      <div class="mb-4 flex items-center justify-between gap-3 md:mb-8">
        <p class="hidden text-xs font-semibold tracking-[0.24em] text-accent uppercase md:block">
          Asmoday
        </p>
        <p class="flex items-center gap-2 text-[13px] text-muted md:text-sm">
          <span class="relative flex size-2 shrink-0">
            <span
              class="absolute inline-flex size-full animate-ping rounded-full bg-[var(--tone-ok)] opacity-60 motion-reduce:animate-none"
            />
            <span class="relative inline-flex size-2 rounded-full bg-[var(--tone-ok)]" />
          </span>
          <span class="min-w-0">{{ t('portal.status') }}</span>
        </p>
      </div>

      <!-- 核心入口：手机 2×2 快捷磁贴（含下载），PC 保持三张横排大卡片 -->
      <div class="grid grid-cols-2 gap-3 md:grid-cols-3 md:gap-4">
        <RouterLink
          v-for="entry in entries"
          :key="entry.to"
          :to="entry.to"
          class="glass-card group flex min-h-[108px] flex-col items-start gap-2 rounded-2xl p-3.5 transition-transform active:scale-[0.98] md:min-h-0 md:gap-4 md:p-6"
          :class="entry.mobileOnly ? 'md:hidden' : ''"
        >
          <span
            class="grid size-10 shrink-0 place-items-center rounded-xl md:size-16 md:rounded-2xl"
            :class="entry.tone"
          >
            <AppIcon :name="entry.icon" :size="24" class="size-6 md:size-7" />
          </span>
          <span class="w-full min-w-0">
            <span
              class="flex items-center justify-between gap-1 text-[15px] font-semibold text-ink transition-colors md:text-lg"
              :class="entry.hoverTone"
            >
              <span class="truncate">{{ t(`${entry.key}.title`) }}</span>
              <span class="shrink-0 text-muted transition-colors" :class="entry.hoverTone">
                <AppIcon name="arrowRight" :size="18" class="size-4 md:size-[18px]" />
              </span>
            </span>
            <span class="mt-0.5 block truncate text-[11px] text-muted md:mt-1 md:text-sm">
              {{ t(`${entry.key}.desc`) }}
            </span>
          </span>
        </RouterLink>
      </div>

      <!-- 二级入口（手机）：原「更多」面板里的页面迁到主页，底部 Tab 不再需要第五个按钮；
           PC 侧边栏已有完整导航，不重复展示 -->
      <div class="mt-2.5 grid grid-cols-2 gap-2 md:hidden">
        <RouterLink
          v-for="entry in secondaryEntries"
          :key="entry.to"
          :to="entry.to"
          class="glass-card flex min-h-14 items-center gap-2.5 rounded-xl px-3 py-2 transition-transform active:scale-[0.98]"
          :class="entry.wide ? 'col-span-2' : ''"
          :data-secondary="entry.to"
        >
          <span class="grid size-9 shrink-0 place-items-center rounded-lg" :class="entry.tone">
            <AppIcon :name="entry.icon" :size="18" />
          </span>
          <span class="min-w-0 flex-1 truncate text-sm font-medium text-ink">
            {{ t(entry.label) }}
          </span>
          <AppIcon name="chevronRight" :size="14" class="shrink-0 text-muted opacity-60" />
        </RouterLink>
      </div>

      <!-- 外部服务：手机单列紧凑列表（拇指一次点一行），PC 保持两/三列卡片 -->
      <div class="mt-6 md:mt-12">
        <div
          class="mb-3 flex items-center justify-between border-t border-line pt-4 md:mb-4 md:pt-6"
        >
          <h2 class="text-xs font-semibold tracking-[0.16em] text-muted uppercase">
            {{ t('portal.services.title') }}
          </h2>
          <span class="text-[12px] text-muted">
            {{ t('portal.services.count', { count: services.length }) }}
          </span>
        </div>

        <div
          v-if="services.length === 0"
          class="glass-card rounded-xl px-4 py-4 text-xs text-muted md:rounded-2xl md:py-5"
        >
          {{ t('portal.services.empty') }}
        </div>

        <div v-else class="grid gap-2 md:grid-cols-2 md:gap-3 lg:grid-cols-3">
          <a
            v-for="service in services"
            :key="service.id"
            :href="serviceHref(service)"
            target="_blank"
            rel="noopener noreferrer"
            class="glass-card group flex min-h-14 items-center gap-3 rounded-xl px-3 py-2.5 text-left transition-transform active:scale-[0.98] md:px-4 md:py-3.5"
            :data-service="service.id"
          >
            <span
              class="grid size-9 shrink-0 place-items-center rounded-lg bg-elevated text-muted group-hover:text-accent md:size-10 md:rounded-xl"
            >
              <!-- v4.9.70 前这里写死 grid，设置页配的图标从不生效（半死功能） -->
              <AppIcon :name="serviceIcon(service)" :size="18" />
            </span>
            <span class="min-w-0 flex-1">
              <span class="block truncate text-sm font-medium text-ink">{{ service.name }}</span>
              <span class="block truncate text-[11px] text-muted md:text-[12px]">
                {{ service.target_url }}
              </span>
            </span>
            <span
              class="shrink-0 text-muted opacity-50 transition-opacity md:opacity-0 md:group-hover:opacity-100"
            >
              <AppIcon name="arrowUpRight" :size="15" />
            </span>
          </a>
        </div>
      </div>

      <p
        class="mt-5 flex items-start gap-2 text-[11px] leading-relaxed text-muted md:mt-10 md:items-center md:text-xs"
      >
        <AppIcon name="sparkle" :size="14" class="mt-0.5 shrink-0 md:mt-0" />
        {{ t('portal.services.note') }}
      </p>
    </div>
  </section>
</template>
