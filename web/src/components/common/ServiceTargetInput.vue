<script setup lang="ts">
/**
 * 外部服务目标地址输入：协议下拉 + 地址输入，不用手动敲 http:// / https://。
 *
 * 对外仍然只维护一个完整 URL（`modelValue` = `协议 + :// + 地址`），
 * 与 `draft.services[].target_url`、配置快照比较、保存请求保持同一口径；
 * 粘贴整条 URL 时自动拆出协议并切到对应选项。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'

type Scheme = 'http' | 'https'

const props = defineProps<{ modelValue: string }>()
const emit = defineEmits<{ 'update:modelValue': [string] }>()

const { t } = useI18n()

const SCHEME_RE = /^(https?):\/\//i

function splitTarget(value: string): { scheme: Scheme; address: string } {
  const raw = value.trim()
  const match = SCHEME_RE.exec(raw)
  if (match) {
    return {
      scheme: match[1].toLowerCase() as Scheme,
      address: raw.slice(match[0].length),
    }
  }
  return { scheme: 'http', address: raw }
}

const scheme = ref<Scheme>(splitTarget(props.modelValue).scheme)

// 外部重置/加载配置时同步协议；只有带协议的值才能覆盖本地选择
watch(
  () => props.modelValue,
  (value) => {
    if (SCHEME_RE.test(value.trim())) scheme.value = splitTarget(value).scheme
  },
)

const address = computed({
  get: () => splitTarget(props.modelValue).address,
  set: (value: string) => {
    const match = SCHEME_RE.exec(value.trimStart())
    if (match) {
      scheme.value = match[1].toLowerCase() as Scheme
      emit('update:modelValue', `${scheme.value}://${value.trimStart().slice(match[0].length)}`)
      return
    }
    emit('update:modelValue', `${scheme.value}://${value}`)
  },
})

function onSchemeChange(event: Event) {
  scheme.value = (event.target as HTMLSelectElement).value as Scheme
  // 还没填地址时只记住本地选择，不把 `https://` 这种半截值写进配置
  const rest = splitTarget(props.modelValue).address
  if (rest) emit('update:modelValue', `${scheme.value}://${rest}`)
}
</script>

<template>
  <div
    class="flex min-w-0 flex-1 items-center rounded-lg border border-line bg-elevated focus-within:border-accent"
  >
    <select
      :value="scheme"
      :aria-label="t('settings.advanced.serviceScheme')"
      class="shrink-0 cursor-pointer border-r border-line bg-transparent py-1.5 pl-2 pr-1 font-mono text-xs text-muted outline-none"
      data-testid="service-scheme"
      @change="onSchemeChange"
    >
      <option value="http">http://</option>
      <option value="https">https://</option>
    </select>
    <input
      v-model="address"
      :placeholder="t('settings.advanced.serviceTargetPlaceholder')"
      :aria-label="t('settings.advanced.serviceTarget')"
      class="min-w-0 flex-1 bg-transparent px-2 py-1.5 font-mono text-xs text-ink outline-none"
      data-testid="service-target"
    />
  </div>
</template>
