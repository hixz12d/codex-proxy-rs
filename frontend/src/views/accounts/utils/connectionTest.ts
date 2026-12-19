import type { AccountConnectionTestFailureEvent, AccountConnectionTestReasoningEffort } from '@/api'
import { computed } from 'vue'
import { t } from '@/i18n'
import { providerAccounts } from '@/providers/accounts'

// 「默认」对应空字符串，提交时不传 reasoningEffort
export const CONNECTION_TEST_REASONING_OPTIONS = computed<Array<{ label: string, value: '' | AccountConnectionTestReasoningEffort }>>(() => [
  {
    label: t('accounts.connectionTest.defaultReasoning'),
    value: '',
  },
  { label: 'none', value: 'none' },
  { label: 'minimal', value: 'minimal' },
  { label: 'low', value: 'low' },
  { label: 'medium', value: 'medium' },
  { label: 'high', value: 'high' },
  { label: 'xhigh', value: 'xhigh' },
])

export const CONNECTION_TEST_INPUT_MAX_LENGTH = 8000

export function connectionTestReasoningEffort(value: string): AccountConnectionTestReasoningEffort | null {
  return CONNECTION_TEST_REASONING_OPTIONS.value.some(option => option.value && option.value === value)
    ? value as AccountConnectionTestReasoningEffort
    : null
}

const CONNECTION_TEST_FAILURE_TEXT = computed<Record<string, string>>(() => ({
  invalid_request: t('accounts.connectionTest.errors.invalidRequest'),
  unsupported: t('accounts.connectionTest.errors.unsupported'),
  unauthorized: t('accounts.connectionTest.errors.credentials'),
  policy_denied: t('accounts.connectionTest.errors.policyRejected'),
  model_not_found: t('accounts.connectionTest.errors.modelNotFound'),
  no_available_provider: t('accounts.connectionTest.errors.accountUnavailable'),
  account_capacity_unavailable: t('accounts.connectionTest.errors.capacityUnavailable'),
  provider_infrastructure_unavailable: t('accounts.connectionTest.errors.infrastructureUnavailable'),
  rate_limited: t('accounts.connectionTest.errors.rateLimited'),
  upstream_unavailable: t('accounts.connectionTest.errors.upstreamUnavailable'),
  timeout: t('accounts.connectionTest.errors.timeout'),
  cancelled: t('accounts.connectionTest.errors.canceled'),
  internal_error: t('accounts.connectionTest.errors.internal'),
}))

export function connectionTestFailureText(event: AccountConnectionTestFailureEvent, provider?: string) {
  if (event.source === 'upstream') {
    const message = providerAccounts(provider)?.upstreamTestFailure?.(event.upstreamStatus, event.providerErrorCode)
    if (message)
      return message
  }
  if (event.source === 'provider' && event.sendState === 'not_sent') {
    switch (event.proxyHint) {
      case 'invalid_configuration': return t('accounts.connectionTest.errors.proxyInvalid')
      case 'unreachable': return t('accounts.connectionTest.errors.proxyUnreachable')
      case 'tunnel_failed': return t('accounts.connectionTest.errors.proxyTunnelFailed')
      case 'check_proxy': return t('accounts.connectionTest.errors.checkProxy')
    }
    if (event.gatewayErrorCode === 'upstream_unavailable')
      return t('accounts.connectionTest.errors.notSent')
  }
  return event.gatewayErrorCode
    ? CONNECTION_TEST_FAILURE_TEXT.value[event.gatewayErrorCode] || t('accounts.connectionTest.errors.unknown')
    : t('accounts.connectionTest.errors.failed')
}
