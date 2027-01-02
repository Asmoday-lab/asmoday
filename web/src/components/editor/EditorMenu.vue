<script setup lang="ts">
/**
 * 编辑器设置菜单（文件编辑页顶栏 / 设置页源码模式共用）。
 *
 * 对齐 FileBrowser（Ace）设置菜单里真正常用的几项：自动换行、行号、当前行高亮、
 * 空格/Tab 显示、换行符显示、Tab 缩进、保存卫生、补全、Tab 宽度、字号；SQL 文件
 * 额外提供方言选择。弹层 Teleport 到 body 并用 fixed 定位，避免被设置页的
 * overflow-hidden 容器裁掉；点击遮罩或 Esc 关闭，Ctrl+, 切换。
 */
import { onBeforeUnmount, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import AppIcon from '../common/AppIcon.vue'
import type { LanguageKey } from '../../lib/languages'
import {
  EDITOR_FONT_MAX,
  EDITOR_FONT_MIN,
  EDITOR_TAB_SIZES,
  SQL_DIALECTS,
  editorPrefs,
  stepEditorFont,
  type EditorTabSize,
} from '../../composables/useEditorPrefs'

const props = defineProps<{
  /** 当前编辑语言：仅 SQL 时显示方言选择，其余场景可不传 */
  language?: LanguageKey
}>()

const { t } = useI18n()

const open = ref(false)
const trigger = ref<HTMLElement | null>(null)
const panelStyle = ref<Record<string, string>>({})

/** 分组的开关：显示类 / 缩进类 / 保存卫生类，组间用细分隔线 */
const toggleGroups = [
  [
    { key: 'wrap', label: 'files.editor.menu.wrap' },
    { key: 'lineNumbers', label: 'files.editor.menu.lineNumbers' },
    { key: 'highlightActiveLine', label: 'files.editor.menu.activeLine' },
    { key: 'showSpaces', label: 'files.editor.menu.showSpaces' },
    { key: 'showEol', label: 'files.editor.menu.showEol' },
    { key: 'autocomplete', label: 'files.editor.menu.autocomplete' },
  ],
  [{ key: 'indentWithTabs', label: 'files.editor.menu.indentWithTabs' }],
  [
    { key: 'trimOnSave', label: 'files.editor.menu.trimOnSave' },
    { key: 'finalNewline', label: 'files.editor.menu.finalNewline' },
  ],
] as const

function placePanel() {
  const el = trigger.value
  if (!el) return
  const rect = el.getBoundingClientRect()
  const top = Math.round(rect.bottom + 4)
  panelStyle.value = {
    top: `${top}px`,
    right: `${Math.max(8, Math.round(window.innerWidth - rect.right))}px`,
    // 菜单项变多后在小屏上可能超出视口，限高并允许内部滚动
    maxHeight: `${Math.max(180, window.innerHeight - top - 12)}px`,
  }
}

function toggle() {
  if (!open.value) placePanel()
  open.value = !open.value
}

function pickTabSize(size: EditorTabSize) {
  editorPrefs.tabSize = size
}

function resetFont() {
  stepEditorFont(14 - editorPrefs.fontSize)
}

function onKeydown(event: KeyboardEvent) {
  if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key === ',') {
    event.preventDefault()
    toggle()
    return
  }
  if (event.key === 'Escape' && open.value) {
    open.value = false
  }
}

function onViewportChange() {
  if (open.value) placePanel()
}

onMounted(() => {
  window.addEventListener('keydown', onKeydown)
  window.addEventListener('resize', onViewportChange)
  window.addEventListener('scroll', onViewportChange, true)
})

onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown)
  window.removeEventListener('resize', onViewportChange)
  window.removeEventListener('scroll', onViewportChange, true)
})
</script>

<template>
  <div class="relative shrink-0">
    <button
      ref="trigger"
      type="button"
      class="grid size-8 place-items-center rounded-md text-muted transition-colors hover:bg-elevated hover:text-ink"
      :class="open ? 'bg-elevated text-ink' : ''"
      :title="t('files.editor.menu.toggle')"
      :aria-expanded="open"
      aria-haspopup="menu"
      data-testid="editor-menu-toggle"
      @click="toggle"
    >
      <AppIcon name="gear" :size="16" />
    </button>

    <Teleport to="body">
      <div
        v-if="open"
        class="fixed inset-0 z-[80]"
        data-testid="editor-menu-backdrop"
        @click="open = false"
      />
      <div
        v-if="open"
        class="fixed z-[85] w-60 max-w-[calc(100vw-1rem)] overflow-x-hidden overflow-y-auto overscroll-contain rounded-lg border border-line bg-elevated p-1.5 text-xs text-ink shadow-xl"
        :style="panelStyle"
        role="menu"
        data-testid="editor-menu"
      >
        <p class="px-2 py-1 text-[10px] tracking-wide text-muted uppercase">
          {{ t('files.editor.menu.title') }}
        </p>

        <template v-for="(group, groupIndex) in toggleGroups" :key="groupIndex">
          <div v-if="groupIndex > 0" class="my-1 border-t border-line" />
          <button
            v-for="item in group"
            :key="item.key"
            type="button"
            role="switch"
            :aria-checked="editorPrefs[item.key]"
            class="flex w-full items-center justify-between rounded-md px-2 py-1.5 text-left transition-colors hover:bg-panel"
            :data-testid="`editor-menu-${item.key}`"
            @click="editorPrefs[item.key] = !editorPrefs[item.key]"
          >
            <span>{{ t(item.label) }}</span>
            <span
              class="relative h-4 w-7 rounded-full transition-colors"
              :class="editorPrefs[item.key] ? 'bg-accent' : 'bg-muted/30'"
            >
              <span
                class="absolute top-0.5 size-3 rounded-full bg-white transition-transform"
                :class="editorPrefs[item.key] ? 'translate-x-3.5' : 'translate-x-0.5'"
              />
            </span>
          </button>
        </template>

        <div v-if="props.language === 'sql'" class="flex items-center justify-between px-2 py-1.5">
          <span class="text-muted">{{ t('files.editor.menu.sqlDialect') }}</span>
          <select
            v-model="editorPrefs.sqlDialect"
            class="h-7 max-w-[112px] rounded-md border border-line bg-panel px-1.5 font-mono text-[11px] text-ink outline-none focus:border-accent"
            data-testid="editor-menu-sqlDialect"
          >
            <option v-for="item in SQL_DIALECTS" :key="item.value" :value="item.value">
              {{ item.label }}
            </option>
          </select>
        </div>

        <div class="my-1 border-t border-line" />

        <div class="flex items-center justify-between px-2 py-1.5">
          <span class="text-muted">{{ t('files.editor.menu.tabSize') }}</span>
          <div
            class="flex items-center overflow-hidden rounded-md border border-line bg-panel"
            data-testid="editor-menu-tabSize"
          >
            <button
              v-for="size in EDITOR_TAB_SIZES"
              :key="size"
              type="button"
              class="h-7 w-8 text-center font-mono text-[11px] transition-colors"
              :class="
                editorPrefs.tabSize === size
                  ? 'bg-accent text-white'
                  : 'text-muted hover:text-ink'
              "
              @click="pickTabSize(size)"
            >
              {{ size }}
            </button>
          </div>
        </div>

        <div class="flex items-center justify-between px-2 py-1.5">
          <span class="text-muted">{{ t('files.editor.menu.fontSize') }}</span>
          <div
            class="flex items-center overflow-hidden rounded-md border border-line bg-panel"
            data-testid="editor-menu-font"
          >
            <button
              type="button"
              class="grid size-7 place-items-center text-muted transition-colors hover:text-ink disabled:opacity-30 disabled:hover:text-muted"
              :disabled="editorPrefs.fontSize <= EDITOR_FONT_MIN"
              :title="t('files.editor.fontSmaller')"
              @click="stepEditorFont(-1)"
            >
              <AppIcon name="minus" :size="12" />
            </button>
            <button
              type="button"
              class="h-7 w-11 border-x border-line text-center font-mono text-[11px] text-muted transition-colors hover:bg-panel hover:text-ink"
              :title="t('files.editor.fontReset')"
              @click="resetFont"
            >
              {{ editorPrefs.fontSize }}px
            </button>
            <button
              type="button"
              class="grid size-7 place-items-center text-muted transition-colors hover:text-ink disabled:opacity-30 disabled:hover:text-muted"
              :disabled="editorPrefs.fontSize >= EDITOR_FONT_MAX"
              :title="t('files.editor.fontLarger')"
              @click="stepEditorFont(1)"
            >
              <AppIcon name="plus" :size="12" />
            </button>
          </div>
        </div>

        <p class="hidden px-2 pt-1 pb-0.5 font-mono text-[10px] leading-relaxed text-muted sm:block">
          {{ t('files.editor.menu.shortcuts') }}
        </p>
      </div>
    </Teleport>
  </div>
</template>
