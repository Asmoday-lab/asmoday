<script setup lang="ts">
/**
 * 全局上传进度浮层。
 *
 * 挂在 App 层而不是文件页：上传队列是跨路由常驻的（见 useUploadQueue），
 * 切到相册/设置/终端时这里继续显示同一批任务，点取消/重试也作用于全局队列。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import AppIcon from '../common/AppIcon.vue'
import { formatDuration, formatSize } from '../../lib/format'
import { useUploadQueue, type UploadTask } from '../../composables/useUploadQueue'
import { currentTrack } from '../../stores/player'

const { t } = useI18n()
const {
  tasks: uploads,
  stats: uploadStats,
  cancelTask,
  abortAll,
  retryTask,
  clearSettled,
} = useUploadQueue()

const collapsed = ref(false)

// 新一批上传进来时自动展开；用户在上传中主动折叠则保持折叠
watch(
  () => uploadStats.value.pendingCount,
  (count, previous) => {
    if (count > 0 && !previous) collapsed.value = false
  },
)

const heading = computed(() => {
  const stats = uploadStats.value
  if (stats.pendingCount > 0) return t('files.upload.queue', { count: stats.pendingCount })
  if (stats.failedCount > 0) return t('files.upload.finished')
  if (stats.cancelledCount > 0) return t('files.upload.stopped')
  return t('files.upload.completed')
})

/** 播放条出现时整体上移，避免压住正在播放的控制条 */
const bottomClass = computed(() =>
  currentTrack.value
    ? 'bottom-[calc(8.5rem+env(safe-area-inset-bottom,0px))]'
    : 'bottom-[calc(4rem+env(safe-area-inset-bottom,0px))]',
)

function taskPercent(task: UploadTask): number {
  if (task.status === 'done') return 100
  if (task.size <= 0) return 0
  return Math.min(100, Math.round((task.loaded / task.size) * 100))
}
</script>

<template>
  <Teleport to="body">
    <div
      v-if="uploads.length"
      class="upload-panel fixed right-3 z-40 w-80 max-w-[calc(100vw-1.5rem)] overflow-hidden rounded-xl border border-line bg-panel shadow-xl"
      :class="[bottomClass, currentTrack ? 'upload-panel--music' : '']"
      data-testid="upload-panel"
    >
      <div class="flex items-start gap-2 px-3 py-2">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2">
            <p class="min-w-0 truncate text-[12px] font-medium text-ink">
              {{ heading }}
            </p>
            <span class="shrink-0 text-[11px] tabular-nums text-muted">
              {{ uploadStats.percent }}%
            </span>
          </div>
          <p class="mt-0.5 truncate text-[11px] tabular-nums text-muted">
            <template v-if="uploadStats.totalBytes > 0">
              {{ formatSize(uploadStats.loadedBytes) }} / {{ formatSize(uploadStats.totalBytes) }}
            </template>
            <template v-if="uploadStats.totalBytes > 0 && uploadStats.speed > 0"> · </template>
            <template v-if="uploadStats.speed > 0">
              {{ formatSize(uploadStats.speed) }}/s
            </template>
            <template v-if="uploadStats.etaMs !== null">
              · {{ t('files.upload.remaining', { time: formatDuration(uploadStats.etaMs) }) }}
            </template>
          </p>
        </div>
        <button
          v-if="uploadStats.pendingCount > 0"
          type="button"
          class="grid min-h-10 shrink-0 place-items-center rounded-md px-2.5 text-xs text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated md:min-h-0 md:px-1.5 md:py-0.5 md:text-[11px]"
          @click="abortAll"
        >
          {{ t('files.upload.cancelAll') }}
        </button>
        <button
          v-else
          type="button"
          class="hit-slop relative grid size-10 shrink-0 place-items-center rounded-md text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated md:size-6"
          :title="t('common.action.close')"
          :aria-label="t('common.action.close')"
          @click="clearSettled"
        >
          <AppIcon name="close" :size="13" />
        </button>
        <button
          type="button"
          class="hit-slop relative grid size-10 shrink-0 place-items-center rounded-md text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated md:size-6"
          :title="collapsed ? t('files.upload.expand') : t('files.upload.collapse')"
          :aria-label="collapsed ? t('files.upload.expand') : t('files.upload.collapse')"
          :aria-expanded="!collapsed"
          @click="collapsed = !collapsed"
        >
          <AppIcon
            name="chevronRight"
            :size="14"
            class="transition-transform"
            :class="collapsed ? '' : 'rotate-90'"
          />
        </button>
      </div>

      <div v-if="!collapsed">
        <div class="border-t border-line px-3 py-2">
          <div class="h-1.5 overflow-hidden rounded-full bg-elevated">
            <div
              class="h-full rounded-full bg-accent transition-[width] duration-200"
              :style="{ width: `${uploadStats.percent}%` }"
            />
          </div>
        </div>
        <div class="max-h-60 overflow-y-auto border-t border-line">
          <div
            v-for="task in uploads"
            :key="task.id"
            class="border-b border-line px-3 py-2.5 last:border-b-0 md:py-2"
          >
            <div class="flex items-center gap-2 text-[12px]">
              <span class="min-w-0 flex-1 truncate text-ink" :title="task.name">
                {{ task.name }}
              </span>
              <button
                v-if="task.status === 'error' && task.file"
                type="button"
                class="grid min-h-10 shrink-0 place-items-center px-2 text-accent active:bg-elevated md:min-h-0 md:px-0"
                @click="retryTask(task)"
              >
                {{ t('files.upload.retry') }}
              </button>
              <button
                v-if="task.status === 'queued' || task.status === 'uploading'"
                type="button"
                class="hit-slop relative grid size-10 shrink-0 place-items-center rounded text-muted transition-colors hover:bg-elevated hover:text-ink active:bg-elevated md:size-5"
                :title="t('common.action.cancel')"
                :aria-label="t('common.action.cancel')"
                @click="cancelTask(task)"
              >
                <AppIcon name="close" :size="11" />
              </button>
              <span
                class="shrink-0 tabular-nums"
                :class="task.status === 'error' ? 'fg-danger' : 'text-muted'"
              >
                <template v-if="task.status === 'uploading'">{{ taskPercent(task) }}%</template>
                <template v-else-if="task.status === 'queued'">
                  {{ t('files.upload.queued') }}
                </template>
                <template v-else-if="task.status === 'done'">{{ t('files.upload.done') }}</template>
                <template v-else-if="task.status === 'error'">
                  {{ t('files.upload.failed') }}
                </template>
                <template v-else>{{ t('files.upload.cancelled') }}</template>
              </span>
            </div>
            <div class="mt-1 h-1 overflow-hidden rounded-full bg-elevated">
              <div
                class="h-full rounded-full transition-[width] duration-200"
                :class="
                  task.status === 'error'
                    ? 'bg-red-400'
                    : task.status === 'cancelled'
                      ? 'bg-muted/40'
                      : 'bg-accent'
                "
                :style="{ width: `${task.status === 'error' ? 100 : taskPercent(task)}%` }"
              />
            </div>
            <p
              v-if="task.status === 'error' && task.error"
              class="mt-1 break-words text-[11px] leading-snug fg-danger"
            >
              {{ task.error }}
            </p>
          </div>
        </div>
      </div>
    </div>
  </Teleport>
</template>


<style scoped>
/* 手机端：上传面板占满宽度并像底部状态条一样贴着 Tab / 播放条上方，不再压住右侧内容 */
@media (max-width: 767.98px) {
  .upload-panel {
    left: 0.75rem;
    right: 0.75rem;
    width: auto;
    max-width: none;
    bottom: calc(var(--tabbar-h) + 0.75rem);
  }
  .upload-panel--music {
    bottom: calc(var(--tabbar-h) + 6rem);
  }
}
</style>