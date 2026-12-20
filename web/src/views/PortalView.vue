<script setup lang="ts">
/**
 * 聚合主页：核心入口 + 由 config.toml 的 [[services]] 驱动的外部服务卡片。
 * 服务卡片直接在新标签打开反代地址 /proxy/{id}/（后端已剥离 X-Frame-Options
 * 并可注入 Header），不在本站内嵌 iframe（设计文档 3.6 v3.5.2 纠偏）。
 */
import { onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { RouterLink } from 'vue-router'
import AppIcon from '../components/AppIcon.vue'
import type { IconName } from '../components/icons'
import { isIconName } from '../components/icons'
import { withBase } from '../lib/base'

interface Entry {
  to: string
  /** i18n key 前缀（如 portal.entries.files） */
  key: string
  icon: IconName
  tone: string
  /** 标题与箭头 hover 时的颜色（完整类名，Tailwind 需静态可扫描） */
  hoverTone: string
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
  <section class="relative mx-auto w-full max-w-5xl px-5 py-12 md:px-10 md:py-20">
    <!-- 顶部柔光：压到 10% 且缩小，避免浅色主题下大面积泛紫刺眼 -->
    <div
      class="pointer-events-none absolute top-0 left-1/4 size-64 rounded-full bg-accent/10 blur-[100px]"
    />

    <div class="relative">
      <p class="mb-3 text-xs font-semibold tracking-[0.24em] text-accent uppercase">Asmoday</p>
      <h1 class="text-3xl font-semibold tracking-tight text-ink md:text-5xl">
        {{ t('portal.greeting') }}
      </h1>
      <p class="mt-3 text-sm text-muted md:text-base">
        {{ t('portal.status') }}
      </p>

      <!-- 核心入口：三张大卡片横排（PC），垂直布局 + 大图标，作为页面主视觉 -->
      <div class="mt-10 grid gap-4 sm:grid-cols-3">
        <RouterLink
          v-for="entry in entries"
          :key="entry.to"
          :to="entry.to"
          class="glass-card group flex flex-col items-start gap-4 rounded-2xl p-5 md:p-6"
        >
          <span
            class="grid size-14 shrink-0 place-items-center rounded-2xl md:size-16"
            :class="entry.tone"
          >
            <AppIcon :name="entry.icon" :size="28" />
          </span>
          <span class="min-w-0 w-full">
            <span
              class="flex items-center justify-between text-base font-semibold text-ink transition-colors md:text-lg"
              :class="entry.hoverTone"
            >
              {{ t(`${entry.key}.title`) }}
              <span class="text-muted transition-colors" :class="entry.hoverTone">
                <AppIcon name="arrowRight" :size="18" />
              </span>
            </span>
            <span class="mt-1 block text-xs text-muted md:text-sm">{{ t(`${entry.key}.desc`) }}</span>
          </span>
        </RouterLink>
      </div>

      <!-- 外部服务：从属的紧凑卡片，两列（PC）/ 一列（窄屏） -->
      <div class="mt-12">
        <div class="mb-4 flex items-center justify-between border-t border-line pt-6">
          <h2 class="text-xs font-semibold tracking-[0.16em] text-muted uppercase">
            {{ t('portal.services.title') }}
          </h2>
          <span class="text-[12px] text-muted">
            {{ t('portal.services.count', { count: services.length }) }}
          </span>
        </div>

        <div v-if="services.length === 0" class="glass-card rounded-2xl px-4 py-5 text-xs text-muted">
          {{ t('portal.services.empty') }}
        </div>

        <div v-else class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          <a
            v-for="service in services"
            :key="service.id"
            :href="serviceHref(service)"
            target="_blank"
            rel="noopener noreferrer"
            class="glass-card group flex items-center gap-3 rounded-xl px-4 py-3.5 text-left"
            :data-service="service.id"
          >
            <span
              class="grid size-10 shrink-0 place-items-center rounded-xl bg-elevated text-muted group-hover:text-accent"
            >
              <!-- v4.9.70 前这里写死 grid，设置页配的图标从不生效（半死功能） -->
              <AppIcon :name="serviceIcon(service)" :size="18" />
            </span>
            <span class="min-w-0 flex-1">
              <span class="block truncate text-sm font-medium text-ink">{{ service.name }}</span>
              <span class="block truncate text-[12px] text-muted">{{ service.target_url }}</span>
            </span>
            <span class="text-muted opacity-0 transition-opacity group-hover:opacity-100">
              <AppIcon name="arrowUpRight" :size="15" />
            </span>
          </a>
        </div>
      </div>

      <p class="mt-10 flex items-center gap-2 text-xs text-muted">
        <AppIcon name="sparkle" :size="14" />
        {{ t('portal.services.note') }}
      </p>
    </div>
  </section>
</template>
