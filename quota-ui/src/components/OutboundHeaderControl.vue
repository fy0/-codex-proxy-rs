<script setup lang="ts">
import type { AccountRule, UserAgentMode } from '../api/modules/quota'
import { computed, useId } from 'vue'
import { isValidUserAgent } from '../presenter'

defineProps<{
  accountName: string
  disabled?: boolean
}>()
const rule = defineModel<AccountRule>({ required: true })
const selectId = useId()
const inputId = useId()

const mode = computed<UserAgentMode>(() => rule.value.userAgentMode ?? 'default')
const stripCodex = computed(() => rule.value.stripCodexHeaders === true)
const customUa = computed(() => rule.value.customUserAgent ?? '')
const showCustomInput = computed(() => mode.value === 'custom' || mode.value === 'passthrough')
const customInvalid = computed(() => {
  if (mode.value === 'custom')
    return !isValidUserAgent(customUa.value)
  if (mode.value === 'passthrough' && customUa.value.length > 0)
    return !isValidUserAgent(customUa.value)
  return false
})

const modeBadge = computed(() => {
  switch (mode.value) {
    case 'passthrough':
      return { label: '透传客户端 UA', tone: 'info' }
    case 'custom':
      return { label: '自定义 UA', tone: 'info' }
    case 'remove':
      return { label: '移除 UA', tone: 'info' }
    default:
      return stripCodex.value
        ? { label: '默认 UA', tone: 'neutral' }
        : { label: '跟随 CPRS', tone: 'neutral' }
  }
})

function updateMode(event: Event) {
  const next = (event.target as HTMLSelectElement).value as UserAgentMode
  rule.value = {
    ...rule.value,
    userAgentMode: next === 'default'
      ? null
      : next,
  }
}

function updateCustomUa(event: Event) {
  const value = (event.target as HTMLInputElement).value
  rule.value = {
    ...rule.value,
    customUserAgent: value === ''
      ? null
      : value,
  }
}

function toggleStripCodex() {
  rule.value = {
    ...rule.value,
    stripCodexHeaders: !stripCodex.value,
  }
}
</script>

<template>
  <section class="qg-outbound" :aria-label="`${accountName} 出站请求头`">
    <div class="qg-outbound-heading">
      <div class="qg-outbound-title">
        <span>出站请求头</span>
        <span class="qg-currency">User-Agent / Codex 头</span>
      </div>
      <div class="qg-outbound-badges">
        <span class="qg-badge" :class="`qg-badge-${modeBadge.tone}`">{{ modeBadge.label }}</span>
        <span v-if="stripCodex" class="qg-badge qg-badge-success">移除 Codex 头</span>
      </div>
    </div>
    <div class="qg-outbound-controls">
      <div class="qg-outbound-field">
        <label :for="selectId">
          <span>User-Agent 模式</span>
          <select
            :id="selectId"
            class="qg-outbound-select"
            :value="mode"
            :aria-label="`${accountName} 出站 User-Agent 模式`"
            :disabled="disabled"
            @change="updateMode"
          >
            <option value="default">
              跟随 CPRS 默认
            </option>
            <option value="passthrough">
              透传下游客户端 User-Agent
            </option>
            <option value="custom">
              自定义 User-Agent
            </option>
            <option value="remove">
              移除 User-Agent
            </option>
          </select>
        </label>
      </div>
      <div v-if="showCustomInput" class="qg-outbound-field qg-outbound-field-grow">
        <label :for="inputId">
          <span>{{ mode === 'custom' ? '自定义 User-Agent（必填）' : '客户端未传 UA 时的回退值（留空则移除）' }}</span>
          <input
            :id="inputId"
            type="text"
            class="qg-outbound-input"
            :class="{ 'qg-field-invalid': customInvalid }"
            :value="customUa"
            :aria-label="`${accountName} 自定义 User-Agent`"
            :aria-invalid="customInvalid"
            :placeholder="mode === 'custom' ? '例如 OpenAI/JS 4.104.0 或 Mozilla/5.0 ...' : '可选，留空时移除 User-Agent'"
            autocomplete="off"
            spellcheck="false"
            :disabled="disabled"
            @input="updateCustomUa"
          >
        </label>
        <p v-if="customInvalid" class="qg-daily-error">
          {{ mode === 'custom' ? '请填写 1–512 字节可见 ASCII 字符串。' : '仅允许 1–512 字节可见 ASCII 字符，或留空。' }}
        </p>
      </div>
      <div class="qg-outbound-toggle">
        <button
          type="button"
          class="qg-switch"
          role="switch"
          :aria-checked="stripCodex"
          :aria-label="`${accountName} 移除 Codex 特征请求头`"
          :disabled="disabled"
          @click="toggleStripCodex"
        >
          <span />
        </button>
        <span class="qg-outbound-toggle-copy">
          <strong>移除 Codex 特征请求头</strong>
          <small>移除 originator / version / x-codex-*（API Key 赠金推荐开启，需在实例绑定 middleware.outbound）</small>
        </span>
      </div>
    </div>
  </section>
</template>
