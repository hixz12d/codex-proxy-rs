import type { SelectOption } from '@codex-proxy/ui'
import type {
  Account,
  AccountConnectionTestEvent,
  AccountConnectionTestFailureEvent,
  AccountConnectionTestFailureSource,
  AccountConnectionTestRequestPayload,
  AccountModelsResponse,
} from '@/api'
import { CheckCircle2, Clock3, Wifi, XCircle } from '@lucide/vue'
import { clamp } from 'es-toolkit'
import { computed, onBeforeUnmount, ref, shallowRef, watch } from 'vue'
import { getAccountModels, refreshAccountModels, streamAccountConnectionTests } from '@/api'
import { ApiError } from '@/api/request'
import { useRequestState } from '@/composables/useRequestState'
import { t } from '@/i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'
import { CONNECTION_TEST_INPUT_MAX_LENGTH, connectionTestFailureText, connectionTestReasoningEffort } from '../../utils/connectionTest'

type ConnectionTestStatus = 'idle' | 'running' | 'success' | 'error'
type ConnectionTestLogTone = 'normal' | 'info' | 'success' | 'danger'

interface ConnectionTestLog {
  key: string
  time: string
  text: string
  tone: ConnectionTestLogTone
  detail: string
  failureMessage?: string
}

type ConnectionTestTimestamp = Pick<AccountConnectionTestEvent, 'occurredAtDisplay' | 'timeDisplay'>

const CONNECTION_TEST_SOURCE_LABEL = computed<Record<AccountConnectionTestFailureSource, string>>(() => ({
  gateway: t('accounts.connectionTest.stages.gateway'),
  provider: t('accounts.connectionTest.stages.provider'),
  upstream: t('accounts.connectionTest.stages.upstream'),
}))

function connectionTestFailureLabel(event: AccountConnectionTestFailureEvent) {
  return event.source
    ? CONNECTION_TEST_SOURCE_LABEL.value[event.source] || t('accounts.connectionTest.failed')
    : t('accounts.connectionTest.failed')
}

function connectionTestFailureDiagnostics(event: AccountConnectionTestFailureEvent) {
  return {
    error: event.error ?? null,
    gatewayErrorCode: event.gatewayErrorCode ?? null,
    proxyHint: event.proxyHint ?? null,
    sendState: event.sendState ?? null,
    upstreamStatus: event.upstreamStatus ?? null,
    providerErrorCode: event.providerErrorCode ?? null,
    providerErrorType: event.providerErrorType ?? null,
    upstreamContentType: event.upstreamContentType ?? null,
    upstreamBody: event.upstreamBody ?? null,
  }
}

export function useAccountConnectionTest(onComplete: () => void) {
  const showConnectionTestModal = shallowRef(false)
  const testingAccount = shallowRef<Account | null>(null)
  const connectionTestStatus = shallowRef<ConnectionTestStatus>('idle')
  const connectionTestModel = shallowRef('')
  const connectionTestContent = shallowRef('')
  const connectionTestLogs = ref<ConnectionTestLog[]>([])
  const connectionTestError = shallowRef('')
  const connectionTestStartedAt = shallowRef('')
  const connectionTestFinishedAt = shallowRef('')
  const connectionTestDurationMs = shallowRef<number | null>(null)
  const modelsRequest = useRequestState()
  const modelsRequestMode = shallowRef<'load' | 'refresh'>('load')
  const loadingConnectionTestModels = computed(() => modelsRequest.loading.value && modelsRequestMode.value === 'load')
  const refreshingConnectionTestModels = computed(() => modelsRequest.loading.value && modelsRequestMode.value === 'refresh')
  const connectionTestSelectedModel = shallowRef('')
  const connectionTestModelOptions = ref<SelectOption[]>([])
  const connectionTestInputText = shallowRef('')
  const connectionTestReasoning = shallowRef('')
  const connectionTestRun = shallowRef<AbortController>()
  const testingAccountId = computed(() => connectionTestRun.value ? testingAccount.value?.id : undefined)
  let connectionTestStartedAtMs = 0

  const connectionTestStatusView = computed(() => {
    if (connectionTestStatus.value === 'running') {
      return {
        label: t('accounts.connectionTest.testing'),
        description: t('accounts.connectionTest.runningDescription'),
        icon: Clock3,
        badge: 'bg-z-info-container text-z-info-on-container',
        iconClass: 'text-z-info',
      }
    }
    if (connectionTestStatus.value === 'success') {
      return {
        label: t('accounts.connectionTest.successTitle'),
        description: t('accounts.connectionTest.completedDescription'),
        icon: CheckCircle2,
        badge: 'bg-z-success-container text-z-success-on-container',
        iconClass: 'text-z-success',
      }
    }
    if (connectionTestStatus.value === 'error') {
      return {
        label: t('accounts.connectionTest.failed'),
        description: connectionTestLogs.value.at(-1)?.failureMessage,
        icon: XCircle,
        badge: 'bg-z-error-container text-z-error-on-container',
        iconClass: 'text-z-error',
      }
    }
    return {
      label: t('accounts.connectionTest.readyTitle'),
      description: t('accounts.connectionTest.readyDescription'),
      icon: Wifi,
      badge: 'bg-z-fill-quaternary text-z-text-secondary',
      iconClass: 'text-z-text-quaternary',
    }
  })

  function openConnectionTest(account: Account) {
    abortConnectionTest()
    testingAccount.value = account
    connectionTestSelectedModel.value = ''
    connectionTestModelOptions.value = []
    showConnectionTestModal.value = true
    resetConnectionTest()
    void loadConnectionTestModels(account)
  }

  function resetConnectionTest() {
    connectionTestStatus.value = 'idle'
    connectionTestModel.value = ''
    connectionTestContent.value = ''
    connectionTestLogs.value = []
    connectionTestError.value = ''
    connectionTestStartedAt.value = ''
    connectionTestFinishedAt.value = ''
    connectionTestDurationMs.value = null
    connectionTestStartedAtMs = 0
  }

  function formatConnectionTestDetail(value: unknown) {
    if (value === undefined || value === null || value === '')
      return ''
    if (typeof value === 'string')
      return value
    return JSON.stringify(value, null, 2)
  }

  function connectionTestRequestText(payload?: AccountConnectionTestRequestPayload) {
    const texts = (payload?.input ?? [])
      .flatMap(item => item.content ?? [])
      .filter(item => item.type === 'input_text' && item.text)
      .map(item => item.text)
    return texts.join('\n')
  }

  function connectionTestLogItem(
    key: string,
    text: string,
    tone: ConnectionTestLogTone = 'normal',
    detail?: unknown,
    event?: ConnectionTestTimestamp,
  ): ConnectionTestLog {
    return {
      key,
      time: event?.timeDisplay ?? '',
      text,
      tone,
      detail: formatConnectionTestDetail(detail),
    }
  }

  function appendConnectionTestLog(
    text: string,
    tone: ConnectionTestLogTone = 'normal',
    detail?: unknown,
    event?: ConnectionTestTimestamp,
  ) {
    connectionTestLogs.value = [
      ...connectionTestLogs.value,
      connectionTestLogItem(`${Date.now()}-${connectionTestLogs.value.length}`, text, tone, detail, event),
    ]
  }

  function setConnectionTestLog(
    key: string,
    text: string,
    tone: ConnectionTestLogTone = 'normal',
    detail?: unknown,
    event?: ConnectionTestTimestamp,
  ) {
    const index = connectionTestLogs.value.findIndex(item => item.key === key)
    const next = connectionTestLogItem(key, text, tone, detail, event)
    if (index === -1) {
      connectionTestLogs.value = [...connectionTestLogs.value, next]
      return
    }
    connectionTestLogs.value = connectionTestLogs.value.map((item, itemIndex) =>
      itemIndex === index
        ? { ...next, time: item.time }
        : item,
    )
  }

  function finishConnectionTest(status: 'success' | 'error', event?: ConnectionTestTimestamp) {
    connectionTestStatus.value = status
    connectionTestFinishedAt.value = event?.occurredAtDisplay ?? ''
    connectionTestDurationMs.value = clamp(
      performance.now() - connectionTestStartedAtMs,
      0,
      Number.POSITIVE_INFINITY,
    )
  }

  function abortConnectionTest() {
    connectionTestRun.value?.abort()
    connectionTestRun.value = undefined
  }

  function recordConnectionTestFailure(
    key: string,
    label: string,
    message: string,
    detail?: unknown,
    event?: ConnectionTestTimestamp,
  ) {
    connectionTestLogs.value.push({
      ...connectionTestLogItem(key, label, 'danger', detail, event),
      failureMessage: message,
    })
    finishConnectionTest('error', event)
  }

  function handleConnectionTestEvent(event: AccountConnectionTestEvent) {
    if (event.type === 'test_start') {
      connectionTestStartedAt.value = event.occurredAtDisplay ?? ''
      connectionTestModel.value = event.model || connectionTestModel.value
      appendConnectionTestLog(t('accounts.connectionTest.starting', { value: connectionTestModel.value || t('accounts.connectionTest.errors.modelRequired') }), 'info', undefined, event)
      return
    }
    if (event.type === 'request') {
      setConnectionTestLog('request', t('accounts.connectionTest.events.request'), 'info', connectionTestRequestText(event.payload), event)
      return
    }
    if (event.type === 'content' && event.text) {
      connectionTestContent.value += event.text
      setConnectionTestLog('response', t('accounts.connectionTest.events.response'), 'success', connectionTestContent.value, event)
      return
    }
    if (event.type === 'test_complete') {
      if (!connectionTestContent.value) {
        setConnectionTestLog('response', t('accounts.connectionTest.events.completed'), 'success', t('accounts.connectionTest.emptyResponse'), event)
      }
      appendConnectionTestLog(t('accounts.connectionTest.testCompleted'), 'success', undefined, event)
      finishConnectionTest('success', event)
      abortConnectionTest()
      onComplete()
      return
    }
    if (event.type === 'error') {
      recordConnectionTestFailure(
        `failure-${event.source || 'unknown'}`,
        connectionTestFailureLabel(event),
        connectionTestFailureText(event, testingAccount.value?.provider),
        connectionTestFailureDiagnostics(event),
        event,
      )
      abortConnectionTest()
      onComplete()
    }
  }

  async function loadConnectionTestModels(account = testingAccount.value, refresh = false) {
    if (!account?.id || !showConnectionTestModal.value || account.id !== testingAccount.value?.id)
      return
    // 初次查询与主动刷新属于同一弹窗会话，旧请求不得覆盖新账号或新一轮查询。
    const requestId = modelsRequest.start()
    modelsRequestMode.value = refresh ? 'refresh' : 'load'
    connectionTestError.value = ''
    try {
      const requestOptions = { signal: modelsRequest.signal }
      const result = refresh
        ? await refreshAccountModels({ accountId: account.id, provider: account.provider }, requestOptions)
        : await getAccountModels({ accountId: account.id }, requestOptions)
      if (!modelsRequest.isCurrent(requestId))
        return
      applyConnectionTestModels(result.models, account, refresh)
      if (refresh) {
        onComplete()
        ZNotification.success({
          message: t('accounts.connectionTest.modelsRefreshed', { count: result.models.length }),
        })
      }
      else if (!connectionTestSelectedModel.value) {
        connectionTestError.value = t('accounts.connectionTest.noModelsAvailable')
      }
    }
    catch (error: unknown) {
      if (!modelsRequest.isCurrent(requestId))
        return
      connectionTestError.value = errorMessage(error)
      if (!refresh)
        applyConnectionTestModels([], account)
    }
    finally {
      modelsRequest.finish(requestId)
    }
  }

  function applyConnectionTestModels(catalog: AccountModelsResponse['models'], account: Account, preserveSelection = false) {
    const previousSelection = preserveSelection ? connectionTestSelectedModel.value : ''
    const labels = new Map(catalog.map(model => [model.id, model.label || model.id]))
    if (account.modelAccess.mode === 'allowlist') {
      for (const id of account.modelAccess.models) {
        if (!labels.has(id))
          labels.set(id, id)
      }
    }
    connectionTestModelOptions.value = Array.from(labels, ([value, label]) => ({
      value,
      label,
      description: value === label
        ? undefined
        : value,
    }))
    connectionTestSelectedModel.value = labels.has(previousSelection)
      ? previousSelection
      : connectionTestModelOptions.value[0]?.value || ''
  }

  async function handleRefreshConnectionTestModels(account = testingAccount.value) {
    if (modelsRequest.loading.value)
      return
    await loadConnectionTestModels(account, true)
  }

  async function handleTestConnection() {
    const account = testingAccount.value
    if (!account || connectionTestRun.value)
      return
    if (!connectionTestSelectedModel.value) {
      connectionTestError.value = t('accounts.connectionTest.errors.modelRequired')
      return
    }
    const inputText = connectionTestInputText.value.trim()
    if (inputText.length > CONNECTION_TEST_INPUT_MAX_LENGTH) {
      connectionTestError.value = t('accounts.connectionTest.errors.inputTooLong', { count: CONNECTION_TEST_INPUT_MAX_LENGTH })
      return
    }
    resetConnectionTest()
    connectionTestStatus.value = 'running'
    connectionTestModel.value = connectionTestSelectedModel.value
    connectionTestStartedAtMs = performance.now()
    const controller = new AbortController()
    connectionTestRun.value = controller
    try {
      await streamAccountConnectionTests(
        {
          accountIds: [account.id],
          modelId: connectionTestModel.value,
          inputText: inputText || null,
          reasoningEffort: connectionTestReasoningEffort(connectionTestReasoning.value),
        },
        {
          signal: controller.signal,
          onEvent: (event) => {
            // 弹窗关闭、切换账号或收到终态后，忽略这一轮剩余的事件
            if (controller.signal.aborted || event.accountId !== account.id)
              return
            handleConnectionTestEvent(event)
          },
        },
      )
      if (!controller.signal.aborted)
        recordConnectionTestFailure('failure', t('accounts.connectionTest.failed'), t('accounts.connectionTest.errors.disconnected'))
    }
    catch (error: unknown) {
      if (controller.signal.aborted)
        return
      recordConnectionTestFailure('failure', t('accounts.connectionTest.failed'), errorMessage(error, t('accounts.connectionTest.errors.failed')))
      if (error instanceof ApiError && error.status === 401)
        onComplete()
    }
    finally {
      if (connectionTestRun.value === controller)
        abortConnectionTest()
    }
  }

  watch([
    showConnectionTestModal,
    () => testingAccount.value?.id,
  ], ([open]) => {
    modelsRequest.invalidate({ resetLoading: open })
    if (!open) {
      abortConnectionTest()
    }
  }, { flush: 'sync' })

  onBeforeUnmount(abortConnectionTest)

  return {
    showConnectionTestModal,
    testingAccount,
    connectionTestStatus,
    connectionTestModel,
    connectionTestLogs,
    connectionTestError,
    connectionTestStartedAt,
    connectionTestFinishedAt,
    connectionTestDurationMs,
    testingAccountId,
    loadingConnectionTestModels,
    refreshingConnectionTestModels,
    connectionTestSelectedModel,
    connectionTestModelOptions,
    connectionTestInputText,
    connectionTestReasoning,
    connectionTestStatusView,
    openConnectionTest,
    handleRefreshConnectionTestModels,
    handleTestConnection,
  }
}
