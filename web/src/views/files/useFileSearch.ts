/**
 * 文件搜索状态机：关键词防抖、递归开关持久化、游标续页与竞态令牌。
 *
 * 搜索是「递归 + 游标续页」的（设计文档 4.6）：默认只搜当前目录，
 * 打开开关就搜整棵子树；两种模式都没有结果条数上限，翻到底才停。
 * 视图只保留模板绑定与 toast，网络细节都在这里。
 */
import { onScopeDispose, ref, type Ref } from 'vue'
import { filesApi, type EntryInfo } from '../../api/files'
import { toSearchEntry } from './helpers'

/** 递归搜索偏好（localStorage） */
const SEARCH_RECURSIVE_KEY = 'asmoday.files.searchRecursive'

export interface FileSearchOptions {
  /** 当前浏览目录（绝对路径），搜索以它为根 */
  currentPath: Ref<string>
  /** 请求失败时回调：视图负责翻译错误并弹 toast */
  onError: (err: unknown) => void
}

export function useFileSearch({ currentPath, onError }: FileSearchOptions) {
  const searchTerm = ref('')
  const searchResults = ref<EntryInfo[] | null>(null)
  const searching = ref(false)
  const searchingMore = ref(false)
  /** 本页累计扫描过的条目数：关键词很窄时用它说明「还在往里翻」 */
  const searchScanned = ref(0)
  const searchHasMore = ref(false)
  const recursiveSearch = ref(localStorage.getItem(SEARCH_RECURSIVE_KEY) === '1')
  let searchCursor: string | null = null
  /** 竞态令牌：连续敲键时只接受最后一次请求的结果 */
  let searchToken = 0
  let searchTimer: number | undefined

  function scheduleSearch() {
    window.clearTimeout(searchTimer)
    searchTimer = window.setTimeout(runSearch, 260)
  }

  /** 切换「包含子目录」：持久化偏好并立刻重搜（否则开关看起来像没反应） */
  function toggleRecursiveSearch() {
    recursiveSearch.value = !recursiveSearch.value
    localStorage.setItem(SEARCH_RECURSIVE_KEY, recursiveSearch.value ? '1' : '0')
    if (searchTerm.value.trim()) void runSearch()
  }

  async function runSearch() {
    const keyword = searchTerm.value.trim()
    if (!keyword) {
      searchResults.value = null
      searchCursor = null
      searchHasMore.value = false
      searchScanned.value = 0
      return
    }
    const token = ++searchToken
    searching.value = true
    searchCursor = null
    searchHasMore.value = false
    try {
      const page = await filesApi.search(keyword, currentPath.value, {
        recursive: recursiveSearch.value,
      })
      if (token !== searchToken) return
      searchResults.value = page.items.map(toSearchEntry)
      searchScanned.value = page.scanned
      searchCursor = page.next_cursor
      searchHasMore.value = page.has_more
    } catch (err) {
      if (token !== searchToken) return
      onError(err)
    } finally {
      if (token === searchToken) searching.value = false
    }
  }

  /** 搜索结果触底续页：带上一页游标，按路径去重后再追加 */
  async function loadMoreSearch() {
    const keyword = searchTerm.value.trim()
    if (!keyword || !searchHasMore.value || searchingMore.value || !searchCursor) return
    const token = searchToken
    searchingMore.value = true
    try {
      const page = await filesApi.search(keyword, currentPath.value, {
        recursive: recursiveSearch.value,
        cursor: searchCursor,
      })
      if (token !== searchToken) return
      searchScanned.value += page.scanned
      const seen = new Set((searchResults.value ?? []).map((entry) => entry.path))
      const extra = page.items.filter((hit) => !seen.has(hit.path)).map(toSearchEntry)
      searchResults.value = [...(searchResults.value ?? []), ...extra]
      searchCursor = page.next_cursor
      searchHasMore.value = page.has_more
    } catch (err) {
      onError(err)
    } finally {
      searchingMore.value = false
    }
  }

  function clearSearch() {
    window.clearTimeout(searchTimer)
    searchToken += 1
    searchTerm.value = ''
    searchResults.value = null
    searchCursor = null
    searchHasMore.value = false
    searchScanned.value = 0
    searching.value = false
    searchingMore.value = false
  }

  onScopeDispose(() => window.clearTimeout(searchTimer))

  return {
    searchTerm,
    searchResults,
    searching,
    searchingMore,
    searchScanned,
    searchHasMore,
    recursiveSearch,
    scheduleSearch,
    toggleRecursiveSearch,
    runSearch,
    loadMoreSearch,
    clearSearch,
  }
}
