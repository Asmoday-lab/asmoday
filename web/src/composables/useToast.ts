/** 轻提示：显示消息，duration 毫秒后自动清空；连续触发只保留最后一条并重置计时 */
import { onScopeDispose, ref } from 'vue'

export function useToast(duration = 2400) {
  const toast = ref('')
  let timer: number | null = null

  function clear() {
    if (timer !== null) {
      window.clearTimeout(timer)
      timer = null
    }
  }

  function showToast(message: string) {
    clear()
    toast.value = message
    timer = window.setTimeout(() => {
      toast.value = ''
      timer = null
    }, duration)
  }

  onScopeDispose(clear)
  return { toast, showToast }
}
