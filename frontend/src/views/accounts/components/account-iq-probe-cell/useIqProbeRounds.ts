import type { Ref } from 'vue'
import type { Account } from '@/api'
import type { IqProbePausedAccount, IqProbeRound } from '@/api/modules/iq-probe'

import { shallowRef, watch } from 'vue'
import { getIqProbeRounds } from '@/api/modules/iq-probe'

export interface AccountProbeResult {
  rounds: IqProbeRound[]
  pause?: IqProbePausedAccount
}

/**
 * 账号列表每次加载或刷新后按当前页账号取降智检测结果
 * 结果只是附加信息，失败时静默并让格子显示占位，不影响列表本身
 */
export function useIqProbeRounds(accounts: Ref<Account[]>) {
  // 取数成功后才有值；未取到或失败时为 null，格子统一显示占位
  const resultsByAccount = shallowRef<Map<string, AccountProbeResult> | null>(null)

  watch(accounts, async (rows, _, onCleanup) => {
    resultsByAccount.value = null
    const grouped = new Map<string, AccountProbeResult>()
    for (const row of rows)
      grouped.set(row.id, { rounds: [] })
    if (!grouped.size)
      return

    const current = new AbortController()
    onCleanup(() => current.abort())
    try {
      const { items, pausedAccounts } = await getIqProbeRounds([
        ...grouped.keys(),
      ], { silent: true, signal: current.signal })
      if (current.signal.aborted)
        return
      for (const round of items)
        grouped.get(round.accountId)?.rounds.push(round)
      // 历史可能已清理，当前暂停以同一响应的独立名单为准
      for (const pause of pausedAccounts ?? []) {
        const result = grouped.get(pause.accountId)
        if (result)
          result.pause = pause
      }
      resultsByAccount.value = grouped
    }
    catch {
      // 附加信息不可用时保留占位，不能将查询失败视作解除暂停
    }
  }, { immediate: true })

  return { resultsByAccount }
}
