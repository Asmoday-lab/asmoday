<script setup lang="ts">
/**
 * 解压弹窗（zip / tar / tar.gz）。
 *
 * 调用方式：宿主持有 `<ExtractDialog ref="extractDialog" :current-dir="currentPath" />`，
 * 右键压缩包时调用 `extractDialog.open(target)`；解压成功后组件发 `done`，宿主据此刷新列表。
 *
 * 约定：
 * - 默认解压到压缩包同目录的「同名文件夹」（去掉扩展名），可改名或勾选直接解压到当前目录；
 * - 冲突策略必须由用户明确选择（默认自动重命名），不替用户决定覆盖；
 * - 只支持 zip / tar / tar.gz，符号链接与特殊条目会由后端跳过并在完成提示里给出数量。
 */
import { useEventListener } from '@vueuse/core'
import { computed, nextTick, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { filesApi, type OnConflict } from '../../api/files'

export interface ExtractTarget {
  name: string
  path: string
}

const props = defineProps<{
  /** 压缩包所在的当前目录（仅用于展示目标路径预览） */
  currentDir: string
}>()

const emit = defineEmits<{
  (e: 'done', payload: { dest: string }): void
  (e: 'toast', message: string): void
}>()

const { t } = useI18n()

const target = ref<ExtractTarget | null>(null)
const folder = ref('')
const direct = ref(false)
const conflict = ref<OnConflict>('rename')
const busy = ref(false)
const error = ref('')

const isOpen = computed(() => target.value !== null)
const canSubmit = computed(
  () => target.value !== null && !busy.value && (direct.value || folder.value.trim().length > 0),
)

const destPreview = computed(() => {
  const base = props.currentDir.replace(/\/+$/, '')
  if (direct.value) return base || '/'
  const name = folder.value.trim()
  return name ? `${base}/${name}` : base || '/'
})

/** 去掉压缩包后缀得到默认目标文件夹名 */
function archiveStem(name: string): string {
  const lower = name.toLowerCase()
  if (lower.endsWith('.tar.gz')) return name.slice(0, -7)
  if (lower.endsWith('.tgz')) return name.slice(0, -4)
  if (lower.endsWith('.zip')) return name.slice(0, -4)
  if (lower.endsWith('.tar')) return name.slice(0, -4)
  return name
}

function open(entry: ExtractTarget) {
  target.value = { name: entry.name, path: entry.path }
  folder.value = archiveStem(entry.name)
  direct.value = false
  conflict.value = 'rename'
  busy.value = false
  error.value = ''
  void nextTick(() => {
    const input = document.querySelector<HTMLInputElement>('[data-testid="extract-folder"]')
    input?.focus()
    input?.select()
  })
}

function close() {
  if (busy.value) return
  target.value = null
}

async function submit() {
  const current = target.value
  if (!current || !canSubmit.value) return
  busy.value = true
  error.value = ''
  try {
    const result = await filesApi.extract(
      current.path,
      direct.value ? '' : folder.value.trim(),
      conflict.value,
    )
    emit(
      'toast',
      result.skipped > 0
        ? t('files.extract.doneSkipped', { files: result.files, skipped: result.skipped })
        : t('files.extract.done', { files: result.files }),
    )
    target.value = null
    emit('done', { dest: result.dest })
  } catch (err) {
    error.value = err instanceof Error ? err.message : t('files.extract.failed')
  } finally {
    busy.value = false
  }
}

useEventListener(window, 'keydown', (event: KeyboardEvent) => {
  if (event.key !== 'Escape' || !target.value || busy.value) return
  event.preventDefault()
  close()
})

defineExpose({ open, isOpen })
</script>

<template>
  <div
    v-if="target"
    class="fixed inset-0 z-50 grid place-items-center modal-overlay bg-black/50 p-4"
    @click.self="close"
  >
    <div
      class="w-full max-w-sm modal-card rounded-2xl border border-line bg-panel p-5 shadow-xl"
      data-testid="extract-dialog"
    >
      <p class="text-sm font-medium text-ink">{{ t('files.extract.title') }}</p>
      <p class="mt-0.5 break-all text-[12px] text-muted">{{ target.name }}</p>

      <label class="mt-4 block text-[12px] text-muted">
        {{ t('files.extract.folderLabel') }}
        <input
          v-model="folder"
          type="text"
          :disabled="direct || busy"
          :placeholder="t('files.extract.folderPlaceholder')"
          class="mt-1 w-full rounded-lg border border-line bg-elevated px-3 py-2 text-xs text-ink outline-none focus:border-accent disabled:opacity-50"
          data-testid="extract-folder"
          autocapitalize="none"
          autocorrect="off"
          spellcheck="false"
          @keydown.enter="submit"
        />
      </label>
      <label class="mt-2 flex min-h-11 items-center gap-2.5 text-sm text-muted">
        <input v-model="direct" type="checkbox" :disabled="busy" class="accent-accent" />
        {{ t('files.extract.direct') }}
      </label>
      <p class="mt-1.5 break-all text-[11px] text-muted">{{ destPreview }}</p>

      <label class="mt-4 block text-[12px] text-muted">
        {{ t('files.extract.conflictLabel') }}
        <select
          v-model="conflict"
          :disabled="busy"
          class="mt-1 w-full rounded-lg border border-line bg-elevated px-3 py-2 text-xs text-ink outline-none focus:border-accent disabled:opacity-50"
          data-testid="extract-conflict"
        >
          <option value="rename">{{ t('files.extract.conflictRename') }}</option>
          <option value="skip">{{ t('files.extract.conflictSkip') }}</option>
          <option value="overwrite">{{ t('files.extract.conflictOverwrite') }}</option>
        </select>
      </label>

      <p class="mt-2 text-[11px] leading-relaxed text-muted">{{ t('files.extract.formats') }}</p>
      <p v-if="error" class="mt-3 break-words text-xs fg-danger">{{ error }}</p>

      <div class="modal-actions mt-5">
        <button
          class="rounded-lg border border-line px-3 py-1.5 text-xs text-muted transition-colors hover:text-ink disabled:opacity-50"
          :disabled="busy"
          @click="close"
        >
          {{ t('common.action.cancel') }}
        </button>
        <button
          class="rounded-lg bg-accent px-3 py-1.5 text-xs font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
          :disabled="!canSubmit"
          data-testid="extract-submit"
          @click="submit"
        >
          {{ busy ? t('files.extract.working') : t('files.extract.submit') }}
        </button>
      </div>
    </div>
  </div>
</template>
