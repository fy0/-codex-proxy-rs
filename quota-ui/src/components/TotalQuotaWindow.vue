<script setup lang="ts">
import type { TotalCalibration, TotalUsage } from '../api/modules/quota'
import { computed, ref, useId, watch } from 'vue'
import { formatDate, formatUsd, isValidUsd } from '../presenter'

const props = defineProps<{
  accountName: string
  usage?: TotalUsage
  savedLimit?: string | null
  savedCalibration?: TotalCalibration | null
  disabled?: boolean
  calibrationDisabled?: boolean
}>()
const emit = defineEmits<{ calibrate: [amountUsd: string | null] }>()
const limit = defineModel<string | null>({ required: true })
const inputId = useId()
const previousLimit = ref(limit.value ?? '')
const calibrationAmount = ref('')
const invalid = computed(() => limit.value !== null && !isValidUsd(limit.value))
const calibrationInvalid = computed(() => calibrationAmount.value !== '' && !isValidUsd(calibrationAmount.value))
const pending = computed(() => limit.value !== (props.savedLimit ?? null))
const known = computed(() => props.usage?.usedUsd != null && formatUsd(props.usage.usedUsd) !== '未知')
const complete = computed(() => known.value && (props.usage?.complete ?? ['ready', 'reached'].includes(props.usage?.status ?? '')))
const canCalibrate = computed(() => !props.disabled && !props.calibrationDisabled && !pending.value && props.savedLimit != null)
const reasons = computed(() => props.usage?.incompleteReasons ?? [])
const reasonText = computed(() => {
  const labels: Record<string, string> = {
    not_observed: '尚未读取累计总费用统计',
    calibration_changed: '总费用校准已更新，等待新增费用统计',
    unpriced_records: '存在尚未计价的成功请求',
    unsupported_cost: '部分费用的币种或格式无法累计',
    analytics_lagging: '宿主统计仍在回填或存在延迟，已保留已知金额',
    range_truncated: '历史跨度超过 730 天，建议设置手工校准基准',
    read_failed: '总费用统计读取失败',
    read_timeout: '本次读取达到时间预算，已保留已知金额',
    observation_stale: '总费用观测较旧，等待更新',
  }
  return [
    ...new Set(reasons.value.map(reason => labels[reason] || `其他未齐原因：${reason}`)),
  ]
})
const state = computed(() => {
  if (!props.usage || props.usage.status === 'disabled') {
    if (pending.value && limit.value !== null)
      return { label: '保存后生效', tone: 'neutral' }
    if (props.savedLimit != null)
      return { label: '等待观测', tone: 'info' }
    return { label: '未开启', tone: 'neutral' }
  }
  const readyLabel = props.usage.calibration
    ? '已校准'
    : '记录正常'
  const unknownLabel = reasons.value.includes('unpriced_records')
    ? '有未计价请求'
    : '记录未齐'
  return {
    ready: { label: readyLabel, tone: 'success' },
    reached: { label: '达到总限额', tone: 'warning' },
    unknown: { label: unknownLabel, tone: 'info' },
    stale: { label: '待刷新', tone: 'info' },
  }[props.usage.status]
})
const width = computed(() => {
  if (!known.value || props.usage?.limitUsd == null)
    return 0
  const savedLimit = Number(props.usage.limitUsd)
  return savedLimit === 0
    ? 100
    : Math.min(100, Math.max(0, Number(props.usage.usedUsd) / savedLimit * 100))
})
const description = computed(() => {
  if (props.usage?.status === 'unknown')
    return '按已知总费用判断，未知记录不单独拦截'
  if (props.usage?.status === 'stale')
    return '等待总费用更新，未确认超限不拦截'
  if (pending.value)
    return '保存后按新总限额保护（不重置）'
  if (props.usage?.status === 'reached')
    return '已达总限额，需提高上限或重新校准后恢复'
  if (props.usage?.remainingUsd != null && props.savedLimit != null)
    return `剩余 ${formatUsd(props.usage.remainingUsd)}`
  return '累计总费用上限，不按日或周重置'
})
const zeroLimit = computed(() => limit.value !== null && isValidUsd(limit.value) && /^0+(?:\.0+)?$/.test(limit.value))

watch(limit, (value) => {
  if (value !== null)
    previousLimit.value = value
})

function toggle() {
  limit.value = limit.value === null
    ? previousLimit.value
    : null
}
function updateLimit(event: Event) {
  limit.value = (event.target as HTMLInputElement).value
}
function applyCalibration() {
  if (canCalibrate.value && isValidUsd(calibrationAmount.value))
    emit('calibrate', calibrationAmount.value)
}
</script>

<template>
  <section class="qg-window qg-daily-window qg-total-window" :class="{ 'qg-window-warning': state.tone === 'warning', 'qg-window-unknown': !known }" :aria-label="`${accountName} 总费用限额`">
    <div class="qg-window-heading">
      <span>总费用限额 <span class="qg-currency">USD</span></span>
      <span class="qg-badge" :class="`qg-badge-${state.tone}`">{{ state.label }}</span>
    </div>
    <div class="qg-daily-usage">
      <strong :title="known ? formatUsd(usage?.usedUsd) : undefined">{{ known ? formatUsd(usage?.usedUsd) : '—' }}</strong>
      <span>{{ known ? (usage?.calibration ? '校准后的累计总计' : complete ? '累计已记录' : '累计已知费用') : (savedLimit != null ? '尚无可计价记录' : '开启后统计') }}</span>
    </div>
    <div class="qg-daily-range">
      <span v-if="usage?.calibration">起算基准 {{ formatDate(usage.calibration.atMs) }} 起</span>
      <span v-else-if="usage?.coverageStartMs != null">账本起点 {{ formatDate(usage.coverageStartMs) }} 起</span>
      <span v-else>永久累计 · 不自动重置</span>
    </div>
    <div class="qg-progress" role="progressbar" :aria-label="`${accountName} 总费用使用率`" aria-valuemin="0" aria-valuemax="100" :aria-valuenow="known ? width : undefined" :aria-valuetext="known ? `${complete ? '累计已记录' : '累计已知'} ${formatUsd(usage?.usedUsd)} / ${formatUsd(usage?.limitUsd)}，按已保存总限额` : state.label">
      <div class="qg-progress-fill" :style="{ width: `${width}%` }" />
    </div>
    <div class="qg-window-controls qg-daily-controls">
      <div class="qg-switch-label">
        <button type="button" class="qg-switch" role="switch" :aria-checked="limit !== null" :aria-label="`${accountName} 总费用保护`" :disabled="disabled" @click="toggle">
          <span />
        </button>
        <span>{{ limit !== null ? '总限额' : '未开启保护' }}</span>
      </div>
      <div v-if="limit !== null" class="qg-number-field qg-money-field" :class="{ 'qg-field-invalid': invalid }">
        <input :id="inputId" type="text" inputmode="decimal" :value="limit" :aria-label="`${accountName} 总费用上限 USD`" :aria-invalid="invalid" :aria-describedby="`${inputId}-help`" placeholder="填写金额" autocomplete="off" spellcheck="false" :disabled="disabled" @input="updateLimit">
        <span>USD</span>
      </div>
    </div>
    <p :id="`${inputId}-help`" class="qg-daily-description" :class="{ 'qg-daily-error': invalid }">
      {{ invalid ? '填写非负金额：最多 18 位整数、12 位小数' : zeroLimit ? '0 将立即暂停该账号分配' : description }}
    </p>
    <p class="qg-window-reset qg-daily-reset">
      <span>不自动重置</span>
      <span v-if="usage?.unknownCostCount">{{ usage.unknownCostCount }} 笔费用未知</span>
    </p>
    <details class="qg-calibration">
      <summary>累计明细与手工校准</summary>
      <dl class="qg-ledger-breakdown">
        <div v-if="usage?.ledgerUsedUsd != null">
          <dt>CPR 累计账本费用</dt><dd>{{ formatUsd(usage.ledgerUsedUsd) }}</dd>
        </div>
        <div v-if="usage?.knownCostCount != null">
          <dt>已计价记录</dt><dd>{{ usage.knownCostCount }} 笔</dd>
        </div>
        <div v-if="usage?.unknownCostCount">
          <dt>未计价记录</dt><dd>{{ usage.unknownCostCount }} 笔</dd>
        </div>
        <template v-if="usage?.calibration">
          <div><dt>手工校准基准</dt><dd>{{ formatUsd(usage.calibration.amountUsd) }}</dd></div>
          <div><dt>校准后新增费用</dt><dd>{{ formatUsd(usage.postCalibrationUsedUsd) }}</dd></div>
        </template>
      </dl>
      <p v-for="reason in reasonText" :key="reason" class="qg-ledger-reason">
        {{ reason }}
      </p>
      <p v-if="usage?.calibration" class="qg-calibration-note">
        校准于 {{ formatDate(usage.calibration.atMs) }}，永久生效直至重新校准或清除。
      </p>
      <p class="qg-calibration-note">
        用于录入历史已用赠金/余额，或将当前已用清零为 0 重新起算。校准金额会叠加此后新发起的请求费用，不会随换日或切换时区失效。
      </p>
      <div class="qg-calibration-entry">
        <label :for="`${inputId}-calibration`">
          <span>当前累计已用 USD</span>
          <input :id="`${inputId}-calibration`" v-model="calibrationAmount" type="text" inputmode="decimal" :aria-label="`${accountName} 校准总已用 USD`" :aria-invalid="calibrationInvalid" :disabled="!canCalibrate" placeholder="输入已用金额（或 0 重置）" autocomplete="off" spellcheck="false" @keydown.enter.prevent="applyCalibration">
        </label>
        <p v-if="calibrationInvalid" class="qg-daily-error">
          填写非负金额，最多 18 位整数、12 位小数。
        </p>
      </div>
      <div class="qg-calibration-actions">
        <button type="button" class="qg-button qg-button-small qg-button-accent" :disabled="!canCalibrate || !isValidUsd(calibrationAmount)" @click="applyCalibration">
          设为当前总已用
        </button>
        <button v-if="savedCalibration" type="button" class="qg-button qg-button-small qg-button-quiet" :disabled="!canCalibrate" @click="emit('calibrate', null)">
          恢复自动累计
        </button>
      </div>
      <p v-if="!canCalibrate" class="qg-calibration-note">
        {{ savedLimit == null ? '先开启并保存总限额，再进行校准。' : '请先保存或撤销其他修改，并刷新页面后再校准。' }}
      </p>
    </details>
  </section>
</template>
