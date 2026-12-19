<script setup lang="ts">
/**
 * CodeMirror 6 宿主组件。
 *
 * 本组件由 FilesView 通过 defineAsyncComponent + import() 按需加载，
 * CodeMirror 内核与各语言包因此都落在独立 chunk 里（设计文档 2.3）。
 * 语言包本身也在切换语言时才 import()。
 */
import { onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { Compartment, EditorState, RangeSetBuilder, type Extension } from '@codemirror/state'
import {
  Decoration,
  EditorView,
  ViewPlugin,
  WidgetType,
  drawSelection,
  dropCursor,
  highlightActiveLine,
  highlightActiveLineGutter,
  highlightSpecialChars,
  keymap,
  lineNumbers,
  rectangularSelection,
  type DecorationSet,
  type ViewUpdate,
} from '@codemirror/view'
import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands'
import {
  StreamLanguage,
  bracketMatching,
  defaultHighlightStyle,
  indentOnInput,
  indentUnit,
  syntaxHighlighting,
  type StreamParser,
} from '@codemirror/language'
import {
  gotoLine,
  openSearchPanel,
  search,
  searchKeymap,
} from '@codemirror/search'
import { oneDark } from '@codemirror/theme-one-dark'
import type { LanguageKey } from '../api/languages'
import { editorPrefs } from '../composables/useEditorPrefs'

const props = defineProps<{
  content: string
  language: LanguageKey
  dark: boolean
  /** 只读挂载点：禁止编辑，快捷键保存仍由外层拦截 */
  readonly?: boolean
}>()

const emit = defineEmits<{
  (e: 'change', value: string): void
  (e: 'save'): void
}>()

const host = ref<HTMLElement | null>(null)

let view: EditorView | null = null
let syncing = false
const languageSlot = new Compartment()
const themeSlot = new Compartment()
const fontSlot = new Compartment()
const wrapSlot = new Compartment()
const lineNumbersSlot = new Compartment()
const activeLineSlot = new Compartment()
const tabSlot = new Compartment()
const readOnlySlot = new Compartment()

function readOnlyExtension(): Extension {
  return props.readonly
    ? [EditorState.readOnly.of(true), EditorView.editable.of(false)]
    : []
}

/**
 * 有损文本里的原始字节占位：后端把无法解码的字节映射成 U+F0000 + byte
 * （见 src/core/text_codec.rs），这里在编辑器里渲染成 `\xNN` 小标签，
 * 文档里仍是那一个占位字符 —— 保存时后端原样还原成字节。
 */
const LOSSY_BYTE_BASE = 0xf0000
const LOSSY_BYTE_MAX = LOSSY_BYTE_BASE + 0xff

class LossyByteWidget extends WidgetType {
  readonly byte: number

  constructor(byte: number) {
    super()
    this.byte = byte
  }

  eq(other: WidgetType): boolean {
    return other instanceof LossyByteWidget && other.byte === this.byte
  }

  toDOM(): HTMLElement {
    const span = document.createElement('span')
    span.className = 'cm-lossy-byte'
    span.textContent = `\\x${this.byte.toString(16).padStart(2, '0')}`
    return span
  }
}

function lossyByteDecorations(view: EditorView): DecorationSet {
  const builder = new RangeSetBuilder<Decoration>()
  for (const { from, to } of view.visibleRanges) {
    const text = view.state.doc.sliceString(from, to)
    let pos = from
    for (const ch of text) {
      const code = ch.codePointAt(0)!
      if (code >= LOSSY_BYTE_BASE && code <= LOSSY_BYTE_MAX) {
        builder.add(
          pos,
          pos + ch.length,
          Decoration.replace({ widget: new LossyByteWidget(code - LOSSY_BYTE_BASE) }),
        )
      }
      pos += ch.length
    }
  }
  return builder.finish()
}

const lossyBytePlugin = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet
    constructor(view: EditorView) {
      this.decorations = lossyByteDecorations(view)
    }
    update(update: ViewUpdate) {
      if (update.docChanged || update.viewportChanged) {
        this.decorations = lossyByteDecorations(update.view)
      }
    }
  },
  { decorations: (plugin) => plugin.decorations },
)

/**
 * CSV / TSV 没有官方语法包：给一个极简 tokenizer 就够用（引号串 + 单元格）。
 * 同样走 `StreamLanguage` 通道，切换语言时才创建，不占首屏。
 */
const csvMode: StreamParser<null> = {
  name: 'csv',
  token(stream) {
    if (stream.match(/^"(?:[^"]|"")*"/)) return 'string'
    if (stream.match(/^[^,\t\r\n]+/)) return 'atom'
    stream.next()
    return null
  },
}

/** Makefile 同样没有官方包：只标目标、注释与变量，够读就行 */
const makefileMode: StreamParser<null> = {
  name: 'makefile',
  token(stream) {
    if (stream.sol() && stream.match(/^[^\s#:][^:=]*:(?!=)/)) return 'variableName'
    if (stream.match(/^#[^\n]*/)) return 'comment'
    if (stream.match(/^\$[({][^)}]+[)}]/)) return 'variableName.special'
    stream.next()
    return null
  },
}

/**
 * 各语言的动态加载器（设计文档 3.2.2.2）：只有真正切到该语言时才会下载对应 chunk。
 *
 * 用 `Record<LanguageKey, …>` 而不是 `Record<string, …>` 是刻意的：新增语言键却
 * 忘了写加载器，TypeScript 当场报错，不会等用户点开才发现「没高亮」。
 */
const languageLoaders: Record<LanguageKey, () => Promise<Extension>> = {
  plain: async () => [],
  json: async () => (await import('@codemirror/lang-json')).json(),
  yaml: async () => (await import('@codemirror/lang-yaml')).yaml(),
  xml: async () => (await import('@codemirror/lang-xml')).xml(),
  toml: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/toml')
    return StreamLanguage.define(mode.toml)
  },
  csv: async () => StreamLanguage.define(csvMode),
  properties: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/properties')
    return StreamLanguage.define(mode.properties)
  },
  html: async () => (await import('@codemirror/lang-html')).html(),
  css: async () => (await import('@codemirror/lang-css')).css(),
  scss: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/sass')
    return StreamLanguage.define(mode.sass)
  },
  javascript: async () => (await import('@codemirror/lang-javascript')).javascript(),
  typescript: async () =>
    (await import('@codemirror/lang-javascript')).javascript({ typescript: true }),
  jsx: async () => (await import('@codemirror/lang-javascript')).javascript({ jsx: true }),
  tsx: async () =>
    (await import('@codemirror/lang-javascript')).javascript({ typescript: true, jsx: true }),
  vue: async () => (await import('@codemirror/lang-vue')).vue(),
  // Svelte 没有官方语法包：单文件组件本质是 HTML + 表达式，用 HTML 模式兜底
  svelte: async () => (await import('@codemirror/lang-html')).html(),
  rust: async () => (await import('@codemirror/lang-rust')).rust(),
  python: async () => (await import('@codemirror/lang-python')).python(),
  go: async () => (await import('@codemirror/lang-go')).go(),
  java: async () => (await import('@codemirror/lang-java')).java(),
  cpp: async () => (await import('@codemirror/lang-cpp')).cpp(),
  csharp: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/clike')
    return StreamLanguage.define(mode.csharp)
  },
  php: async () => (await import('@codemirror/lang-php')).php(),
  ruby: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/ruby')
    return StreamLanguage.define(mode.ruby)
  },
  lua: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/lua')
    return StreamLanguage.define(mode.lua)
  },
  shell: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/shell')
    return StreamLanguage.define(mode.shell)
  },
  powershell: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/powershell')
    return StreamLanguage.define(mode.powerShell)
  },
  nginx: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/nginx')
    return StreamLanguage.define(mode.nginx)
  },
  dockerfile: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/dockerfile')
    return StreamLanguage.define(mode.dockerFile)
  },
  makefile: async () => StreamLanguage.define(makefileMode),
  sql: async () => (await import('@codemirror/lang-sql')).sql(),
  markdown: async () => (await import('@codemirror/lang-markdown')).markdown(),
  assembly: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/gas')
    return StreamLanguage.define(mode.gas)
  },
  protobuf: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/protobuf')
    return StreamLanguage.define(mode.protobuf)
  },
}

async function resolveLanguage(key: LanguageKey): Promise<Extension> {
  const loader = languageLoaders[key]
  if (!loader) return []
  try {
    return await loader()
  } catch (err) {
    console.warn('[asmoday] 语言包加载失败，回退纯文本', key, err)
    return []
  }
}

function currentFontSize(): number {
  const size = editorPrefs.fontSize
  return Number.isFinite(size) ? Math.min(20, Math.max(11, Math.round(size))) : 14
}

/** 这些偏好各自成段：改设置时只重配对应 Compartment，撤销栈、光标、滚动位置都保住 */
function wrapExtension(): Extension {
  return editorPrefs.wrap ? EditorView.lineWrapping : []
}

function lineNumbersExtension(): Extension {
  return editorPrefs.lineNumbers ? lineNumbers() : []
}

function activeLineExtension(): Extension {
  return editorPrefs.highlightActiveLine
    ? [highlightActiveLine(), highlightActiveLineGutter()]
    : []
}

function tabExtension(): Extension {
  const size = editorPrefs.tabSize
  return [EditorState.tabSize.of(size), indentUnit.of(' '.repeat(size))]
}

/**
 * 字号单独成段：顶栏的 A−/A+ 只重配这个 compartment，
 * 编辑器实例本身不重建（撤销栈、滚动位置、光标都保住）。
 */
function fontTheme(): Extension {
  const size = currentFontSize()
  return EditorView.theme({
    '&': { height: '100%', fontSize: `${size}px` },
    '.cm-gutters': { fontSize: `${Math.max(10, size - 1)}px` },
  })
}

function baseExtensions(): Extension[] {
  return [
    highlightSpecialChars(),
    lossyBytePlugin,
    history(),
    drawSelection(),
    dropCursor(),
    indentOnInput(),
    bracketMatching(),
    rectangularSelection(),
    syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
    search({ top: true }),
    keymap.of([
      {
        key: 'Mod-s',
        preventDefault: true,
        run: () => {
          emit('save')
          return true
        },
      },
      { key: 'Mod-g', preventDefault: true, run: gotoLine },
      { key: 'Mod-h', preventDefault: true, run: openSearchPanel },
      ...defaultKeymap,
      ...historyKeymap,
      ...searchKeymap,
      indentWithTab,
    ]),
    EditorView.updateListener.of((update) => {
      if (!update.docChanged || syncing) return
      emit('change', update.state.doc.toString())
    }),
    EditorView.theme({
      // 字号见 fontTheme()：源码模式 14px 起步（13px 在 1080p 上偏小，用户反馈看不清）
      '.cm-scroller': { fontFamily: 'var(--font-app-mono)', lineHeight: '1.7' },
      '.cm-content': { padding: '14px 0' },
      // 无法解码的原始字节占位（\xNN）：醒目的琥珀色小标签，提醒这里不是普通文本
      '.cm-lossy-byte': {
        padding: '0 3px',
        margin: '0 1px',
        borderRadius: '3px',
        backgroundColor: 'rgba(245, 158, 11, 0.18)',
        color: 'var(--tone-warn)',
        fontFamily: 'var(--font-app-mono)',
        fontSize: '0.85em',
        whiteSpace: 'nowrap',
      },
      // 查找/替换面板（search top）：跟随站点主题，深色下不出现白底输入框
      '.cm-panels': { backgroundColor: 'var(--bg-panel)', color: 'var(--text-main)' },
      '.cm-panel.cm-search': {
        padding: '6px 8px',
        fontFamily: 'var(--font-app-sans)',
        fontSize: '12px',
      },
      '.cm-panel.cm-search label': { color: 'var(--text-muted)', fontSize: '11px' },
      '.cm-textfield': {
        backgroundColor: 'var(--bg-elevated)',
        color: 'var(--text-main)',
        border: '1px solid var(--border-color)',
        borderRadius: '6px',
        padding: '3px 6px',
      },
      '.cm-button': {
        backgroundImage: 'none',
        backgroundColor: 'var(--bg-elevated)',
        color: 'var(--text-main)',
        border: '1px solid var(--border-color)',
        borderRadius: '6px',
        padding: '3px 8px',
      },
    }),
  ]
}

async function mountEditor() {
  if (!host.value) return
  const language = await resolveLanguage(props.language)

  view = new EditorView({
    parent: host.value,
    state: EditorState.create({
      doc: props.content,
      extensions: [
        ...baseExtensions(),
        languageSlot.of(language),
        themeSlot.of(props.dark ? oneDark : []),
        fontSlot.of(fontTheme()),
        wrapSlot.of(wrapExtension()),
        lineNumbersSlot.of(lineNumbersExtension()),
        activeLineSlot.of(activeLineExtension()),
        tabSlot.of(tabExtension()),
        readOnlySlot.of(readOnlyExtension()),
      ],
    }),
  })
  view.focus()
}

onMounted(mountEditor)

onBeforeUnmount(() => {
  view?.destroy()
  view = null
})

// 外部内容变化（例如重新载入文件）时整体替换
watch(
  () => props.content,
  (next) => {
    if (!view || view.state.doc.toString() === next) return
    syncing = true
    view.dispatch({
      changes: { from: 0, to: view.state.doc.length, insert: next },
    })
    syncing = false
  },
)

// 切换语言
watch(
  () => props.language,
  async (next) => {
    if (!view) return
    const extension = await resolveLanguage(next)
    view.dispatch({ effects: languageSlot.reconfigure(extension) })
  },
)

// 只读锁定（只读挂载点）：只重配只读段，不重建编辑器
watch(
  () => props.readonly,
  (on) => {
    view?.dispatch({ effects: readOnlySlot.reconfigure(on ? readOnlyExtension() : []) })
  },
)

// 跟随全局深浅色
watch(
  () => props.dark,
  (next) => {
    view?.dispatch({ effects: themeSlot.reconfigure(next ? oneDark : []) })
  },
)

// 编辑器偏好：只重配对应 Compartment，不重建实例
watch(
  () => editorPrefs.wrap,
  (on) => {
    view?.dispatch({
      effects: wrapSlot.reconfigure(on ? EditorView.lineWrapping : []),
    })
  },
)

watch(
  () => editorPrefs.lineNumbers,
  (on) => {
    view?.dispatch({
      effects: lineNumbersSlot.reconfigure(on ? lineNumbers() : []),
    })
  },
)

watch(
  () => editorPrefs.highlightActiveLine,
  (on) => {
    view?.dispatch({
      effects: activeLineSlot.reconfigure(
        on ? [highlightActiveLine(), highlightActiveLineGutter()] : [],
      ),
    })
  },
)

watch(
  () => editorPrefs.tabSize,
  () => {
    view?.dispatch({ effects: tabSlot.reconfigure(tabExtension()) })
  },
)

watch(
  () => editorPrefs.fontSize,
  () => {
    view?.dispatch({ effects: fontSlot.reconfigure(fontTheme()) })
  },
)

defineExpose({
  focus: () => view?.focus(),
})
</script>

<template>
  <div ref="host" class="h-full w-full overflow-hidden bg-panel text-left" />
</template>
