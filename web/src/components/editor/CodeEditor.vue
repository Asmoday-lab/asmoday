<script setup lang="ts">
/**
 * CodeMirror 6 宿主组件。
 *
 * 本组件由 FilesView 通过 defineAsyncComponent + import() 按需加载，
 * CodeMirror 内核与各语言包因此都落在独立 chunk 里（设计文档 2.3）。
 * 语言包本身也在切换语言时才 import()。
 */
import { onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { autocompletion, closeBrackets, closeBracketsKeymap } from '@codemirror/autocomplete'
import {
  Compartment,
  EditorSelection,
  EditorState,
  RangeSetBuilder,
  countColumn,
  type ChangeSpec,
  type Extension,
  type StateCommand,
} from '@codemirror/state'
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
  highlightWhitespace,
  keymap,
  lineNumbers,
  rectangularSelection,
  scrollPastEnd,
  type DecorationSet,
  type ViewUpdate,
} from '@codemirror/view'
import {
  defaultKeymap,
  history,
  historyKeymap,
  indentLess,
  indentMore,
} from '@codemirror/commands'
import {
  LanguageDescription,
  LanguageSupport,
  StreamLanguage,
  bracketMatching,
  defaultHighlightStyle,
  foldGutter,
  foldKeymap,
  indentOnInput,
  indentUnit,
  syntaxHighlighting,
  type StreamParser,
} from '@codemirror/language'
import {
  gotoLine,
  highlightSelectionMatches,
  openSearchPanel,
  search,
  searchKeymap,
} from '@codemirror/search'
import { oneDark } from '@codemirror/theme-one-dark'
import type { EolType } from '../../api/files'
import type { LanguageKey } from '../../lib/languages'
import { editorPrefs } from '../../composables/useEditorPrefs'

const props = defineProps<{
  content: string
  language: LanguageKey
  dark: boolean
  /** 文件当前换行符风格：只用于行尾标记显示（正文已由后端归一成 \n） */
  eol?: EolType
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
const whitespaceSlot = new Compartment()
const autocompleteSlot = new Compartment()

/**
 * 有损打开文本里的原始字节占位：后端把无法解码的字节映射成 U+F0000 + byte
 * （见 src/core/text_codec.rs），这里在编辑器里渲染成 `\xNN` 小标签；
 * 文档里仍是那一个占位字符 —— 保存时后端原样还原成字节。
 */
const LOSSY_BYTE_BASE = 0xf0000
const LOSSY_BYTE_MAX = LOSSY_BYTE_BASE + 0xff

/**
 * 制表符箭头的 mask 图（形状同 @codemirror/view 内置样式，去掉写死的 #888）。
 * 内置是 background-image 的 data URI，颜色没法用 CSS 变量替换，所以这里改用
 * mask + background-color 上色，箭头才能跟随主题；老浏览器加 -webkit- 前缀。
 * stroke-width 从 1 加到 1.5：mask 高度只有 1em，1px 的线在窄箭头处只剩半个像素，会几乎看不见。
 */
const TAB_ARROW_MASK = `url("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='200' height='20'><path fill='none' stroke='black' stroke-width='1.5' d='M1 10H196L190 5M190 15L196 10M197 4L197 16'/></svg>")`

class LossyByteWidget extends WidgetType {
  byte: number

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
    // 占位字符在平面 15，是代理对（JS 里 length 为 2），按码位迭代取 length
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
 * 行尾换行符标记：按当前文件的换行风格显示 LF / CRLF 徽标。
 * 用 widget 而不是 .cm-line::after：空行在 CM 里带一个 <br>，伪元素会掉到下一行。
 * 只在真正带换行的行尾添加（最后一行没有换行符时不标），纯装饰、不进文档、
 * 不参与复制、不影响光标偏移。正文已被后端归一成 \n，所以只能显示文件级风格。
 */
class EolMarkerWidget extends WidgetType {
  label: string

  constructor(label: string) {
    super()
    this.label = label
  }

  eq(other: WidgetType): boolean {
    return other instanceof EolMarkerWidget && other.label === this.label
  }

  toDOM(): HTMLElement {
    const span = document.createElement('span')
    span.className = 'cm-eol-marker'
    span.textContent = this.label
    span.setAttribute('aria-hidden', 'true')
    return span
  }

  ignoreEvent(): boolean {
    return true
  }
}

function eolDecorations(view: EditorView, widget: EolMarkerWidget): DecorationSet {
  const builder = new RangeSetBuilder<Decoration>()
  let lastLine = -1
  const totalLines = view.state.doc.lines
  for (const { from, to } of view.visibleRanges) {
    let pos = from
    while (pos <= to) {
      const line = view.state.doc.lineAt(pos)
      if (line.number !== lastLine) {
        if (line.number < totalLines) {
          builder.add(line.to, line.to, Decoration.widget({ widget, side: 1 }))
        }
        lastLine = line.number
      }
      pos = line.to + 1
    }
  }
  return builder.finish()
}

function eolMarkerExtension(): Extension {
  const widget = new EolMarkerWidget(props.eol === 'crlf' ? 'CRLF' : 'LF')
  return ViewPlugin.fromClass(
    class {
      decorations: DecorationSet
      constructor(view: EditorView) {
        this.decorations = eolDecorations(view, widget)
      }
      update(update: ViewUpdate) {
        if (update.docChanged || update.viewportChanged) {
          this.decorations = eolDecorations(update.view, widget)
        }
      }
    },
    { decorations: (plugin) => plugin.decorations },
  )
}

/** 空格/Tab 与行尾换行符各自独立开关，默认都关 */
function whitespaceExtension(): Extension {
  const ext: Extension[] = []
  if (editorPrefs.showSpaces) ext.push(highlightWhitespace())
  if (editorPrefs.showEol) ext.push(eolMarkerExtension())
  return ext
}

/** 补全只对带 completion 源的语言生效（HTML/CSS/JS/TS 等），其余语言无成本 */
function autocompleteExtension(): Extension {
  return editorPrefs.autocomplete ? autocompletion() : []
}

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
 * Markdown 围栏代码块语言：全部复用已有语言包按需加载，不引入新依赖。
 * alias 覆盖 CommonMark 围栏 info string 里常见的简写（```js / ```ts / ```bash 等）。
 */
const markdownCodeLanguages: readonly LanguageDescription[] = [
  LanguageDescription.of({
    name: 'JavaScript',
    alias: ['js', 'mjs', 'cjs'],
    load: async () => (await import('@codemirror/lang-javascript')).javascript(),
  }),
  LanguageDescription.of({
    name: 'JSX',
    alias: ['jsx'],
    load: async () => (await import('@codemirror/lang-javascript')).javascript({ jsx: true }),
  }),
  LanguageDescription.of({
    name: 'TypeScript',
    alias: ['ts'],
    load: async () => (await import('@codemirror/lang-javascript')).javascript({ typescript: true }),
  }),
  LanguageDescription.of({
    name: 'TSX',
    alias: ['tsx'],
    load: async () =>
      (await import('@codemirror/lang-javascript')).javascript({ typescript: true, jsx: true }),
  }),
  LanguageDescription.of({
    name: 'JSON',
    alias: ['jsonc', 'json5'],
    load: async () => (await import('@codemirror/lang-json')).json(),
  }),
  LanguageDescription.of({
    name: 'HTML',
    alias: ['htm'],
    load: async () => (await import('@codemirror/lang-html')).html(),
  }),
  LanguageDescription.of({
    name: 'CSS',
    alias: [],
    load: async () => (await import('@codemirror/lang-css')).css(),
  }),
  LanguageDescription.of({
    name: 'Python',
    alias: ['py'],
    load: async () => (await import('@codemirror/lang-python')).python(),
  }),
  LanguageDescription.of({
    name: 'Rust',
    alias: ['rs'],
    load: async () => (await import('@codemirror/lang-rust')).rust(),
  }),
  LanguageDescription.of({
    name: 'Go',
    alias: ['golang'],
    load: async () => (await import('@codemirror/lang-go')).go(),
  }),
  LanguageDescription.of({
    name: 'Java',
    alias: [],
    load: async () => (await import('@codemirror/lang-java')).java(),
  }),
  LanguageDescription.of({
    name: 'C++',
    alias: ['cpp', 'c', 'h', 'hpp', 'cc', 'cxx'],
    load: async () => (await import('@codemirror/lang-cpp')).cpp(),
  }),
  LanguageDescription.of({
    name: 'PHP',
    alias: [],
    load: async () => (await import('@codemirror/lang-php')).php(),
  }),
  LanguageDescription.of({
    name: 'SQL',
    alias: [],
    load: async () => (await import('@codemirror/lang-sql')).sql(),
  }),
  LanguageDescription.of({
    name: 'YAML',
    alias: ['yml'],
    load: async () => (await import('@codemirror/lang-yaml')).yaml(),
  }),
  LanguageDescription.of({
    name: 'XML',
    alias: ['svg'],
    load: async () => (await import('@codemirror/lang-xml')).xml(),
  }),
  LanguageDescription.of({
    name: 'Bash',
    alias: ['sh', 'zsh', 'shell', 'ksh'],
    load: async () => {
      const mode = await import('@codemirror/legacy-modes/mode/shell')
      return new LanguageSupport(StreamLanguage.define(mode.shell))
    },
  }),
  LanguageDescription.of({
    name: 'TOML',
    alias: [],
    load: async () => {
      const mode = await import('@codemirror/legacy-modes/mode/toml')
      return new LanguageSupport(StreamLanguage.define(mode.toml))
    },
  }),
  LanguageDescription.of({
    name: 'INI',
    alias: ['properties', 'conf', 'cfg', 'env'],
    load: async () => {
      const mode = await import('@codemirror/legacy-modes/mode/properties')
      return new LanguageSupport(StreamLanguage.define(mode.properties))
    },
  }),
  LanguageDescription.of({
    name: 'Nginx',
    alias: [],
    load: async () => {
      const mode = await import('@codemirror/legacy-modes/mode/nginx')
      return new LanguageSupport(StreamLanguage.define(mode.nginx))
    },
  }),
  LanguageDescription.of({
    name: 'Dockerfile',
    alias: ['docker'],
    load: async () => {
      const mode = await import('@codemirror/legacy-modes/mode/dockerfile')
      return new LanguageSupport(StreamLanguage.define(mode.dockerFile))
    },
  }),
]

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
  stylus: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/stylus')
    return StreamLanguage.define(mode.stylus)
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
  sql: async () => {
    const mod = await import('@codemirror/lang-sql')
    const dialects = {
      standard: mod.StandardSQL,
      postgresql: mod.PostgreSQL,
      mysql: mod.MySQL,
      sqlite: mod.SQLite,
      mssql: mod.MSSQL,
    } as const
    return mod.sql({ dialect: dialects[editorPrefs.sqlDialect] })
  },
  markdown: async () =>
    (await import('@codemirror/lang-markdown')).markdown({
      codeLanguages: markdownCodeLanguages,
    }),
  assembly: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/gas')
    return StreamLanguage.define(mode.gas)
  },
  protobuf: async () => {
    const mode = await import('@codemirror/legacy-modes/mode/protobuf')
    return StreamLanguage.define(mode.protobuf)
  },
}

/**
 * 有折叠能力的语言（走 Lezer 语法且带 fold 属性）。
 * legacy/手写模式没有折叠节点，不放 foldGutter 是为了避免留出一条空白折叠栏。
 */
const foldingLanguages: ReadonlySet<LanguageKey> = new Set([
  'json',
  'yaml',
  'xml',
  'html',
  'css',
  'javascript',
  'typescript',
  'jsx',
  'tsx',
  'svelte',
  'rust',
  'python',
  'go',
  'java',
  'cpp',
  'php',
  'sql',
  'markdown',
])

function withFolding(key: LanguageKey, language: Extension): Extension {
  return foldingLanguages.has(key) ? [language, foldGutter()] : language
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

let languageRun = 0

/** 切换语言 / 切换 SQL 方言时重配 languageSlot；用序号丢弃过期的异步加载结果 */
async function reconfigureLanguage(key: LanguageKey) {
  const run = ++languageRun
  const extension = await resolveLanguage(key)
  if (!view || run !== languageRun) return
  view.dispatch({ effects: languageSlot.reconfigure(withFolding(key, extension)) })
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
  return [
    EditorState.tabSize.of(size),
    indentUnit.of(editorPrefs.indentWithTabs ? '\t' : ' '.repeat(size)),
  ]
}

/**
 * Tab 键：无选区时在光标处插入缩进，有选区时整块缩进。
 *
 * 不用 @codemirror/commands 的 `indentWithTab`：它绑定 `indentMore`，光标在行中
 * 也会从行首把整行右移，不符合桌面编辑器惯例。空格模式按下一制表位补齐
 * （列 0 时就插一个 Tab 宽度）；Shift+Tab 仍由 indentLess 处理反缩进。
 */
const insertIndent: StateCommand = ({ state, dispatch }) => {
  if (state.readOnly) return false
  if (state.selection.ranges.some((range) => !range.empty)) {
    return indentMore({ state, dispatch })
  }
  const tabs = editorPrefs.indentWithTabs
  const tabSize = editorPrefs.tabSize
  dispatch(
    state.update(
      state.changeByRange((range) => {
        let insert = '\t'
        if (!tabs) {
          const line = state.doc.lineAt(range.head)
          const col = countColumn(line.text.slice(0, range.head - line.from), tabSize)
          const width = tabSize - (col % tabSize)
          insert = ' '.repeat(width || tabSize)
        }
        return {
          changes: { from: range.from, to: range.to, insert },
          range: EditorSelection.cursor(range.from + insert.length),
        }
      }),
      { scrollIntoView: true, userEvent: 'input.indent' },
    ),
  )
  return true
}

/** 保存前按偏好清理行尾空白 / 补末尾换行；走事务保证可撤销且与编辑器内容同步 */
function applySaveHygiene(): void {
  if (!view) return
  const { state } = view
  const changes: ChangeSpec[] = []
  if (editorPrefs.trimOnSave) {
    const doc = state.doc
    for (let number = 1; number <= doc.lines; number += 1) {
      const line = doc.line(number)
      const trailing = /[ \t]+$/.exec(line.text)
      if (trailing) {
        changes.push({ from: line.to - trailing[0].length, to: line.to, insert: '' })
      }
    }
  }
  if (editorPrefs.finalNewline) {
    const last = state.doc.line(state.doc.lines)
    // 末尾已有换行时 CM 会多出一个空行，此时最后一行文本为空，不用再补
    if (last.text.length > 0) {
      changes.push({ from: state.doc.length, insert: '\n' })
    }
  }
  if (changes.length) view.dispatch({ changes, scrollIntoView: false })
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
    scrollPastEnd(),
    closeBrackets(),
    lossyBytePlugin,
    history(),
    drawSelection(),
    dropCursor(),
    indentOnInput(),
    bracketMatching(),
    rectangularSelection(),
    syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
    search({ top: true }),
    highlightSelectionMatches(),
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
      ...closeBracketsKeymap,
      ...defaultKeymap,
      ...historyKeymap,
      ...searchKeymap,
      ...foldKeymap,
      { key: 'Tab', run: insertIndent, shift: indentLess },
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
      // 空格圆点：CM 内置是 .4em 网格 + 20% 实心圆，#aaa/--text-muted 的亮度在深色底上
      // 偏重。这里收到 .3em / 12%，并配更淡的 --editor-ws-dot：实测像素峰值约 72（内置约 100+），
      // 视觉上是 1–2px 的淡点。注意 highlightWhitespace 给每个空格单独包 span 且背景 no-repeat，
      // 位置必须用 center：内置的 `calc(min(50%, 0px))` 恒等于 0，圆点会贴到格子左缘。
      '.cm-highlightSpace': {
        background:
          'radial-gradient(circle at 50% 50%, var(--editor-ws-dot) 12%, transparent 0) no-repeat',
        backgroundSize: '.3em',
        backgroundPosition: 'center',
      },
      // 制表符箭头：内置 SVG 颜色写死 #888 且高度占满行高；改 mask + 主题色，高度收到 1em
      '.cm-highlightTab': {
        backgroundImage: 'none',
        backgroundColor: 'var(--editor-ws-tab)',
        WebkitMaskImage: TAB_ARROW_MASK,
        maskImage: TAB_ARROW_MASK,
        WebkitMaskRepeat: 'no-repeat',
        maskRepeat: 'no-repeat',
        WebkitMaskPosition: 'right 90%',
        maskPosition: 'right 90%',
        WebkitMaskSize: 'auto 1em',
        maskSize: 'auto 1em',
      },
      // 行尾换行符标记（EolMarkerWidget）：仿 Notepad++ 的细边框小徽标，跟随主题
      '.cm-eol-marker': {
        display: 'inline-block',
        marginLeft: '3px',
        padding: '0 3px',
        border: '1px solid var(--border-color)',
        borderRadius: '2px',
        color: 'var(--text-muted)',
        fontFamily: 'var(--font-app-mono)',
        fontSize: '0.68em',
        lineHeight: '1.35',
        letterSpacing: '0.02em',
        verticalAlign: 'middle',
        opacity: '0.72',
        userSelect: 'none',
        pointerEvents: 'none',
      },
      // 选中词的其它出现位置：用站点强调色替代内置的亮绿色
      '.cm-selectionMatch': { backgroundColor: 'var(--accent-soft)' },
      // 折叠栏：移动端留出可点宽度，颜色跟随主题
      '.cm-foldGutter .cm-gutterElement': {
        color: 'var(--text-muted)',
        padding: '0 5px',
        cursor: 'pointer',
        userSelect: 'none',
      },
      '.cm-foldGutter .cm-gutterElement:hover': { color: 'var(--text-main)' },
      '.cm-foldPlaceholder': {
        background: 'var(--bg-elevated)',
        border: '1px solid var(--border-color)',
        color: 'var(--text-muted)',
        borderRadius: '4px',
        padding: '0 4px',
      },
      // 定位到行（Mod-g）与查找/替换面板（search top）：跟随站点主题，深色下不出现白底输入框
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
  const initialLanguage = props.language
  const language = await resolveLanguage(initialLanguage)
  if (!host.value) return

  view = new EditorView({
    parent: host.value,
    state: EditorState.create({
      doc: props.content,
      extensions: [
        ...baseExtensions(),
        themeSlot.of(props.dark ? oneDark : []),
        fontSlot.of(fontTheme()),
        wrapSlot.of(wrapExtension()),
        // 行号 gutter 必须排在语言扩展（foldGutter）之前，否则折叠栏会跑到行号左侧
        lineNumbersSlot.of(lineNumbersExtension()),
        languageSlot.of(withFolding(initialLanguage, language)),
        activeLineSlot.of(activeLineExtension()),
        tabSlot.of(tabExtension()),
        whitespaceSlot.of(whitespaceExtension()),
        autocompleteSlot.of(autocompleteExtension()),
      ],
    }),
  })
  // 首次语言包还在加载时用户已经切了语言：以最新 props 为准
  if (props.language !== initialLanguage) void reconfigureLanguage(props.language)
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
  (next) => {
    void reconfigureLanguage(next)
  },
)

// 切换 SQL 方言：只重配语言，不动文档和撤销栈
watch(
  () => editorPrefs.sqlDialect,
  () => {
    if (props.language === 'sql') void reconfigureLanguage('sql')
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
  () => editorPrefs.indentWithTabs,
  () => {
    view?.dispatch({ effects: tabSlot.reconfigure(tabExtension()) })
  },
)

watch(
  [() => editorPrefs.showSpaces, () => editorPrefs.showEol],
  () => {
    view?.dispatch({ effects: whitespaceSlot.reconfigure(whitespaceExtension()) })
  },
)

// 状态栏切换 LF / CRLF 时，行尾徽标即时跟着变
watch(
  () => props.eol,
  () => {
    if (editorPrefs.showEol) {
      view?.dispatch({ effects: whitespaceSlot.reconfigure(whitespaceExtension()) })
    }
  },
)

watch(
  () => editorPrefs.autocomplete,
  () => {
    view?.dispatch({ effects: autocompleteSlot.reconfigure(autocompleteExtension()) })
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
  applySaveHygiene,
})
</script>

<template>
  <div ref="host" class="h-full w-full overflow-hidden bg-panel text-left" />
</template>
