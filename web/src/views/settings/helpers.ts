/**
 * 设置页的纯辅助类型与校验：反代服务结构、注入头折叠与目标地址校验。
 */
import { APP_BASE } from '../../lib/base'

export interface Service {
  id: string
  name: string
  icon?: string
  type: string
  target_url: string
  strip_prefix: boolean
  rewrite_html: boolean
  insecure_skip_verify: boolean
  inject_headers: Record<string, string>
}

export interface HeaderRow {
  uid: number
  name: string
  value: string
}

/** 折叠回后端的 BTreeMap：空头名丢弃，重名后写的覆盖先写的 */
export function foldHeaders(rows: HeaderRow[]): Record<string, string> {
  const out: Record<string, string> = {}
  for (const row of rows) {
    const name = row.name.trim()
    if (name) out[name] = row.value
  }
  return out
}

/** 与后端一致只接受 http/https；这里再校验一次 host，避免保存 `http://` 这种空壳地址 */
export function isHttpTarget(value: string): boolean {
  if (!/^https?:\/\//.test(value)) return false
  try {
    const url = new URL(value)
    return url.hostname.length > 0
  } catch {
    return false
  }
}

/** 反代地址常驻可见：id 是 URL 的一段，不该藏在输入框里只露半截 */
export function proxyPath(service: Service): string {
  return `${APP_BASE}/proxy/${service.id.trim() || '<id>'}/`
}
