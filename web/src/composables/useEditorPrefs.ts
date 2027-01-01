/**
 * 编辑器偏好（自动换行 / 行号 / 当前行高亮 / 空白与换行显示 / Tab 缩进 /
 * 保存卫生 / SQL 方言 / 补全 / Tab 宽度 / 字号）。
 *
 * 模块级单例：文件编辑页、设置页源码模式和编辑器设置菜单共用同一份状态，
 * 改动后通过各自的 watcher 热重配 CodeMirror 的 Compartment，不重建编辑器实例。
 * 全部存 localStorage，刷新后保持；隐私模式下写入失败不影响本次会话。
 */
import { reactive, watch } from 'vue'

export type EditorTabSize = 2 | 4 | 8
export type SqlDialectKey = 'standard' | 'postgresql' | 'mysql' | 'sqlite' | 'mssql'

export const EDITOR_FONT_MIN = 11
export const EDITOR_FONT_MAX = 20
export const EDITOR_FONT_DEFAULT = 14
export const EDITOR_TAB_SIZES: readonly EditorTabSize[] = [2, 4, 8]

export const SQL_DIALECTS: readonly { value: SqlDialectKey; label: string }[] = [
  { value: 'standard', label: 'Standard SQL' },
  { value: 'postgresql', label: 'PostgreSQL' },
  { value: 'mysql', label: 'MySQL' },
  { value: 'sqlite', label: 'SQLite' },
  { value: 'mssql', label: 'SQL Server' },
]

const PREFS_KEY = 'asmoday.editor.prefs'
/** 沿用旧键，已有用户的字号偏好不丢 */
const FONT_KEY = 'asmoday.editor.fontSize'

export interface EditorPrefs {
  /** 软换行：默认开启，超长单行不撑出横向滚动条（与 FileBrowser 的 wrap: true 对齐） */
  wrap: boolean
  lineNumbers: boolean
  highlightActiveLine: boolean
  /** 显示空格与 Tab 标记：默认关，避免小屏与长文件视觉噪音 */
  showSpaces: boolean
  /** 显示行尾换行符标记（LF / CRLF 取自当前文件）：默认关 */
  showEol: boolean
  /** Tab 键与缩进插入真实 Tab：默认关（插入空格）；Makefile 等场景可手动打开 */
  indentWithTabs: boolean
  /** 保存时清理行尾空白：默认关，开启后保存会实际改写文件内容 */
  trimOnSave: boolean
  /** 保存时补文件末尾换行：默认关，开启后保存会实际改写文件内容 */
  finalNewline: boolean
  /** SQL 高亮/补全使用哪种方言；只影响解析，不改写 SQL 文本 */
  sqlDialect: SqlDialectKey
  /** 输入时弹出补全：桌面默认开，窄屏（触屏）默认关，可手动切换 */
  autocomplete: boolean
  tabSize: EditorTabSize
  fontSize: number
}

function readFontSize(): number {
  const fallback =
    typeof window !== 'undefined' && window.innerWidth < 640
      ? 13
      : EDITOR_FONT_DEFAULT
  try {
    const raw = Number(localStorage.getItem(FONT_KEY))
    if (Number.isFinite(raw) && raw >= EDITOR_FONT_MIN && raw <= EDITOR_FONT_MAX) {
      return Math.round(raw)
    }
  } catch {
    /* 隐私模式下 localStorage 可能不可用，用默认值即可 */
  }
  return fallback
}

function readPrefs(): EditorPrefs {
  const prefs: EditorPrefs = {
    wrap: true,
    lineNumbers: true,
    highlightActiveLine: true,
    showSpaces: false,
    showEol: false,
    indentWithTabs: false,
    trimOnSave: false,
    finalNewline: false,
    sqlDialect: 'standard',
    // 与字号默认值同一套宽屏判定：桌面端直接可用，手机端不主动弹补全
    autocomplete: typeof window !== 'undefined' && window.innerWidth >= 640,
    tabSize: 4,
    fontSize: readFontSize(),
  }
  try {
    const raw = localStorage.getItem(PREFS_KEY)
    if (!raw) return prefs
    const saved = JSON.parse(raw) as Partial<EditorPrefs> & {
      /** 旧版的单个「显示空白符」开关，迁移到两个新开关 */
      showWhitespace?: boolean
    }
    if (typeof saved.wrap === 'boolean') prefs.wrap = saved.wrap
    if (typeof saved.lineNumbers === 'boolean') prefs.lineNumbers = saved.lineNumbers
    if (typeof saved.highlightActiveLine === 'boolean') {
      prefs.highlightActiveLine = saved.highlightActiveLine
    }
    const legacyWhitespace =
      typeof saved.showWhitespace === 'boolean' ? saved.showWhitespace : undefined
    if (typeof saved.showSpaces === 'boolean') prefs.showSpaces = saved.showSpaces
    else if (legacyWhitespace !== undefined) prefs.showSpaces = legacyWhitespace
    if (typeof saved.showEol === 'boolean') prefs.showEol = saved.showEol
    else if (legacyWhitespace !== undefined) prefs.showEol = legacyWhitespace
    if (typeof saved.indentWithTabs === 'boolean') prefs.indentWithTabs = saved.indentWithTabs
    if (typeof saved.trimOnSave === 'boolean') prefs.trimOnSave = saved.trimOnSave
    if (typeof saved.finalNewline === 'boolean') prefs.finalNewline = saved.finalNewline
    if (SQL_DIALECTS.some((dialect) => dialect.value === saved.sqlDialect)) {
      prefs.sqlDialect = saved.sqlDialect as SqlDialectKey
    }
    if (typeof saved.autocomplete === 'boolean') prefs.autocomplete = saved.autocomplete
    if (EDITOR_TAB_SIZES.includes(saved.tabSize as EditorTabSize)) {
      prefs.tabSize = saved.tabSize as EditorTabSize
    }
  } catch {
    /* 存储内容损坏或不可用：退回默认值 */
  }
  return prefs
}

export const editorPrefs = reactive<EditorPrefs>(readPrefs())

watch(
  editorPrefs,
  (next) => {
    try {
      const { fontSize, ...rest } = next
      localStorage.setItem(PREFS_KEY, JSON.stringify(rest))
      localStorage.setItem(FONT_KEY, String(fontSize))
    } catch {
      /* 存不下就算了，本次会话仍然生效 */
    }
  },
  { deep: true },
)

export function setEditorFontSize(next: number) {
  if (!Number.isFinite(next)) return
  const clamped = Math.min(
    EDITOR_FONT_MAX,
    Math.max(EDITOR_FONT_MIN, Math.round(next)),
  )
  if (clamped !== editorPrefs.fontSize) editorPrefs.fontSize = clamped
}

export function stepEditorFont(delta: number) {
  setEditorFontSize(editorPrefs.fontSize + delta)
}
