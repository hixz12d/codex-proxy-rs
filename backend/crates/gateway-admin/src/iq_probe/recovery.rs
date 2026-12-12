//! 按整轮结果安排复测，核对暂停影响的全部账号和分组模型范围

use std::collections::{BTreeMap, BTreeSet};

use chrono::Duration;
use gateway_core::account::{AccountModelAccess, AccountModelAccessMode};
use gateway_core::routing::AccountGroupId;

use crate::model::account_groups::AccountGroupListQuery;
use crate::model::accounts::AccountRecord;
use crate::model::iq_probe::{
    IqProbeOutcome, IqProbePauseAction, IqProbeRound, IqProbeScheduleRow, IqProbeSettings,
};
use crate::model::{PageSize, Revision};
use crate::ports::iq_probe::IqProbeProtection;
use crate::ports::store::AccountGroupStore;

/// 持续过载时依次等待一个、两个、四个、八个复测间隔
pub(super) fn update_schedule(
    row: &mut IqProbeScheduleRow,
    round: &mut IqProbeRound,
    settings: &IqProbeSettings,
    overloaded: bool,
) {
    let delay = Duration::minutes(i64::from(settings.recheck_delay_minutes));
    row.failed_once = !row.failed_once && round.outcome == IqProbeOutcome::Failed;
    row.overload_streak = if overloaded && row.recovery_passes.is_some() {
        row.overload_streak.saturating_add(1).min(4)
    } else if overloaded {
        // 受保护时从未停派；之后首次真正暂停仍须按一个复测间隔排期
        1
    } else {
        0
    };
    if let Some(passes) = row.recovery_passes {
        let passes = match round.outcome {
            IqProbeOutcome::Passed | IqProbeOutcome::PassedAfterRetry => passes + 1,
            IqProbeOutcome::Failed | IqProbeOutcome::Error => 0,
        };
        round.detail.recovery_passes = Some(passes);
        if passes >= 2 {
            row.recovery_passes = None;
            round.detail.pause_action = Some(IqProbePauseAction::Resumed);
            row.next_due_at =
                round.finished_at + Duration::minutes(i64::from(settings.interval_minutes));
        } else {
            row.recovery_passes = Some(passes);
            round.detail.pause_action = Some(IqProbePauseAction::Kept);
        }
    }
    row.recheck_due_at = (overloaded || row.failed_once || row.recovery_passes.is_some())
        .then(|| round.finished_at + delay * (1_i32 << row.overload_streak.saturating_sub(1)));
}

/// 每个范围分别选出能覆盖原账号全部模型的替代号，提交时校验这些账号的版本
pub(super) async fn protection(
    groups: &dyn AccountGroupStore,
    target_id: &str,
    accounts: &[AccountRecord],
    config_revision: Revision,
    paused: BTreeSet<String>,
) -> Option<IqProbeProtection> {
    let target = accounts.iter().find(|account| account.id == target_id)?;
    let mut alternatives = BTreeMap::new();
    let mut cover = |group: Option<&AccountGroupId>, policy: &AccountModelAccess| {
        // 账号与分组白名单没有交集时，该组本就不依赖这个账号
        if [policy, &target.model_access].into_iter().any(|access| {
            access.mode() == AccountModelAccessMode::Allowlist
                && !access
                    .models()
                    .iter()
                    .any(|model| policy.allows(model) && target.model_access.allows(model))
        }) {
            return Some(());
        }
        let alternative = accounts.iter().find(|account| {
            account.id != target.id
                && group.is_none_or(|id| account.groups.iter().any(|g| g.enabled && &g.id == id))
                && covers(&target.model_access, policy, &account.model_access)
        })?;
        alternatives.insert(alternative.id.clone(), alternative.updated_at);
        Some(())
    };
    cover(None, &AccountModelAccess::all())?;
    let mut remaining = target
        .groups
        .iter()
        .filter(|group| group.enabled)
        .map(|group| &group.id)
        .collect::<BTreeSet<_>>();
    let page_size = PageSize::new(PageSize::MAX).ok()?;
    for page in 1.. {
        if remaining.is_empty() {
            break;
        }
        let result = groups
            .list_account_groups(AccountGroupListQuery {
                page,
                page_size,
                search: None,
                enabled: Some(true),
            })
            .await
            .ok()?;
        if result.config_revision != config_revision || result.items.is_empty() {
            return None;
        }
        for group in result.items {
            if remaining.remove(&group.id) {
                cover(Some(&group.id), &group.model_access)?;
            }
        }
    }
    Some(IqProbeProtection {
        config_revision,
        paused,
        alternatives,
    })
}

/// 有白名单时枚举交集，否则只需检查替代号拒绝的型号是否本就不可用
fn covers(
    target: &AccountModelAccess,
    group: &AccountModelAccess,
    alternative: &AccountModelAccess,
) -> bool {
    let allowed = |model: &str| target.allows(model) && group.allows(model);
    if let Some(list) = [target, group]
        .into_iter()
        .find(|access| access.mode() == AccountModelAccessMode::Allowlist)
    {
        return list
            .models()
            .iter()
            .all(|model| !allowed(model) || alternative.allows(model));
    }
    alternative.mode() != AccountModelAccessMode::Allowlist
        && alternative.models().iter().all(|model| !allowed(model))
}
