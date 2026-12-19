//! 降智检测后台任务：按节奏给正常账号出题、复测并在确认降智后停号
//!
//! 周期只负责排期和发起，每轮考试在独立的后台任务里执行，周期不等待考试结束

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use gateway_core::account::ProviderAccountId;
use gateway_core::engine::probe::{AccountProbeErrorSource, AccountProbeTarget};
use gateway_core::error::GatewayErrorKind;
use gateway_core::routing::UpstreamModelId;
use gateway_core::task::{
    ScheduledTask, WorkerContribution, WorkerCycleContext, WorkerId, WorkerKind,
    WorkerLeaseRequest, WorkerRegistration, WorkerRunnable, WorkerSchedule, WorkerTaskError,
};
use gateway_core::upstream::UpstreamSendState;
use tokio::task::JoinSet;
use tracing::warn;

use super::judge::{judge, round_outcome};
use super::recovery::{protection, update_schedule};
use crate::freeze_recovery::{
    WORKER_INITIAL_BACKOFF, WORKER_LEASE_RENEWAL, WORKER_LEASE_TTL, WORKER_MAXIMUM_BACKOFF,
};
use crate::model::accounts::{
    AccountConnectionTestEvent, AccountConnectionTestOptions, AccountListQuery, AccountRecord,
    AccountStatus, BatchUpdateAccounts,
};
use crate::model::iq_probe::{
    IQ_PROBE_ANSWER_MAX_CHARS, IQ_PROBE_BREAKER_WINDOW_MINUTES, IqProbeAction, IqProbeAttempt,
    IqProbeAttemptVerdict, IqProbeKind, IqProbeOutcome, IqProbePauseAction, IqProbePending,
    IqProbeQuestion, IqProbeQuestionResult, IqProbeQuestionVerdict, IqProbeRound,
    IqProbeRoundDetail, IqProbeScheduleRow, IqProbeSettings,
};
use crate::model::{AdminError, MutationActor, MutationContext, PageSize, Revision};
use crate::ports::iq_probe::{IqProbeCommit, IqProbeProtection, IqProbeSettlement, IqProbeStore};
use crate::ports::store::{
    AccountGroupStore, AccountListContext, AccountRuntimeStore, AccountStore,
};
use crate::use_case::accounts::AccountsService;

/// 周期只负责排期和发起考试，考试本身在后台执行，不受周期长短限制
pub const IQ_PROBE_INTERVAL: Duration = Duration::from_secs(15);
/// 复用冻结恢复的 Worker 类型，以独立 owner 区分，避免改动 Core 的任务枚举
pub const IQ_PROBE_WORKER_OWNER: &str = "account-iq-probe";

/// 单次提问的最长等待；高推理强度的回答可能较慢
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(180);
/// 轮次结果只保留 7 天
const ROUND_RETENTION_DAYS: i64 = 7;
/// 清理过期轮次的最短间隔
const ROUND_PURGE_INTERVAL_MINUTES: i64 = 60;
/// 失败原因摘要的最大字符数
const ERROR_SUMMARY_CHARS: usize = 300;

/// 降智检测所需的管理端口组合
#[derive(Clone)]
pub struct IqProbeWorkerDeps {
    pub accounts: Arc<dyn AccountsService>,
    pub store: Arc<dyn AccountStore>,
    pub runtime: Arc<dyn AccountRuntimeStore>,
    pub groups: Arc<dyn AccountGroupStore>,
    pub revisions: tokio::sync::watch::Receiver<u64>,
    pub settlement_lock: Arc<tokio::sync::Mutex<()>>,
    pub probes: Arc<dyn IqProbeStore>,
}

pub struct IqProbeTask {
    runner: RoundRunner,
    /// 正在考试的账号；同一账号上一轮没结束时不开新一轮
    running: Arc<Mutex<HashSet<String>>>,
    tasks: Mutex<JoinSet<()>>,
    last_purge_at: Mutex<Option<DateTime<Utc>>>,
}

impl IqProbeTask {
    pub fn new(deps: IqProbeWorkerDeps) -> Self {
        Self {
            runner: RoundRunner { deps },
            running: Arc::new(Mutex::new(HashSet::new())),
            tasks: Mutex::new(JoinSet::new()),
            last_purge_at: Mutex::new(None),
        }
    }

    pub(crate) fn into_worker(self) -> Result<WorkerContribution, AdminError> {
        let id = WorkerId::try_new(WorkerKind::AccountFreezeRecovery, IQ_PROBE_WORKER_OWNER)
            .map_err(|_| AdminError::internal("降智检测 Worker ID 不合法"))?;
        let schedule = WorkerSchedule::try_new(
            IQ_PROBE_INTERVAL,
            WORKER_INITIAL_BACKOFF,
            WORKER_MAXIMUM_BACKOFF,
            WORKER_LEASE_TTL,
            WORKER_LEASE_RENEWAL,
        )
        .map_err(|_| AdminError::internal("降智检测 Worker 调度配置不合法"))?;
        let lease = WorkerLeaseRequest::try_new(id.clone(), WORKER_LEASE_TTL)
            .map_err(|_| AdminError::internal("降智检测 Worker 租约配置不合法"))?;
        let registration = WorkerRegistration::try_new(
            id,
            WorkerRunnable::Scheduled {
                schedule,
                lease: Some(lease),
                task: Box::new(self),
            },
        )
        .map_err(|_| AdminError::internal("降智检测 Worker 注册信息不合法"))?;
        Ok(WorkerContribution::Registration(registration))
    }

    fn probes(&self) -> &dyn IqProbeStore {
        self.runner.deps.probes.as_ref()
    }

    /// 单个周期的检测逻辑；所有失败只记日志
    async fn run_cycle_inner(&self) {
        let now = Utc::now();
        // 回收已结束任务，Worker 被移除时 JoinSet 同时取消剩余等位和提问
        {
            let mut tasks = lock(&self.tasks);
            while let Some(result) = tasks.try_join_next() {
                if result.is_err() {
                    warn!("降智检测任务异常退出");
                }
            }
        }
        // 清理不依赖开关，关闭检测后旧结果仍按保留期删除
        self.purge(now).await;
        let (settings, revision, cursor) = match self.probes().load_settings().await {
            Ok(Some(settings)) => settings,
            Ok(None) => return,
            Err(error) => {
                warn!(error = %error, "读取降智检测设置失败");
                return;
            }
        };
        if !settings.enabled || settings.questions.is_empty() {
            return;
        }
        let Some((_, accounts)) = self.runner.normal_accounts(|account| account.id).await else {
            return;
        };
        let mut schedule = match self.probes().list_schedule().await {
            Ok(rows) => rows
                .into_iter()
                .map(|row| (row.account_id.clone(), row))
                .collect::<HashMap<_, _>>(),
            Err(error) => {
                warn!(error = %error, "读取降智检测排期失败");
                return;
            }
        };
        let mut slots = Vec::new();
        let mut cursor = cursor;
        let stagger = chrono::Duration::minutes(i64::from(settings.stagger_minutes));
        for id in &accounts {
            if !schedule.contains_key(id) {
                let at = cursor.map_or(now, |at| (at + stagger).max(now));
                slots.push((id.clone(), at));
                cursor = Some(at);
            }
        }
        if !slots.is_empty() {
            if let Err(error) = self.probes().assign_slots(revision, &slots).await {
                warn!(error = %error, "写入降智检测排期失败");
                return;
            }
            match self.probes().list_schedule().await {
                Ok(rows) => {
                    schedule = rows
                        .into_iter()
                        .map(|row| (row.account_id.clone(), row))
                        .collect()
                }
                Err(error) => {
                    warn!(error = %error, "读取降智检测排期失败");
                    return;
                }
            }
        }
        let settings = Arc::new(settings);
        // 恢复复测独立于普通排期，发题前仍然复核其他账号限制
        for row in schedule
            .values()
            .filter(|row| row.recovery_passes.is_some())
        {
            self.start_due_round(row, revision, &settings, now);
        }
        for account_id in accounts {
            if let Some(row) = schedule.get(&account_id)
                && row.recovery_passes.is_none()
            {
                self.start_due_round(row, revision, &settings, now);
            }
        }
    }

    async fn purge(&self, now: DateTime<Utc>) {
        if let Err(error) = self.probes().delete_orphan_schedule().await {
            warn!(error = %error, "清理已删除账号的降智检测排期失败");
        }
        let due = {
            let mut last = lock(&self.last_purge_at);
            if last.is_some_and(|at| {
                now - at < chrono::Duration::minutes(ROUND_PURGE_INTERVAL_MINUTES)
            }) {
                false
            } else {
                *last = Some(now);
                true
            }
        };
        if due
            && let Err(error) = self
                .probes()
                .delete_rounds_before(now - chrono::Duration::days(ROUND_RETENTION_DAYS))
                .await
        {
            warn!(error = %error, "清理过期降智检测结果失败");
        }
    }

    fn start_due_round(
        &self,
        row: &IqProbeScheduleRow,
        revision: u64,
        settings: &Arc<IqProbeSettings>,
        now: DateTime<Utc>,
    ) {
        let Some(kind) = row.due(now) else {
            return;
        };
        let Some(guard) = RunningGuard::acquire(&self.running, &row.account_id) else {
            return;
        };
        let mut row = row.clone();
        if kind == IqProbeKind::Scheduled && row.pending.is_none() {
            row.next_due_at = now + chrono::Duration::minutes(i64::from(settings.interval_minutes));
            row.last_started_at = Some(now);
        }
        let runner = self.runner.clone();
        let settings = Arc::clone(settings);
        lock(&self.tasks).spawn(async move {
            let _guard = guard;
            runner.run_round(row, revision, kind, &settings).await;
        });
    }
}

impl ScheduledTask for IqProbeTask {
    /// 任何情况都返回成功，任务报错会让健康检查变红
    fn run_cycle(
        &self,
        context: WorkerCycleContext,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            if context.cancellation().is_cancelled() {
                return Ok(());
            }
            self.run_cycle_inner().await;
            Ok(())
        })
    }
}

/// 在后台执行单轮考试与结束处理
#[derive(Clone)]
struct RoundRunner {
    deps: IqProbeWorkerDeps,
}

impl RoundRunner {
    /// 排期只收集 ID，过载处置保留授权和状态快照，不能拼接不同配置版本
    async fn normal_accounts<T>(
        &self,
        project: impl Fn(AccountRecord) -> T,
    ) -> Option<(Revision, Vec<T>)> {
        let runtime = self.deps.runtime.active_rate_limits().await.ok()?;
        let page_size = PageSize::new(PageSize::MAX).ok()?;
        let mut accounts = Vec::new();
        let mut revision = None;
        for page in 1.. {
            let query = AccountListQuery {
                page,
                page_size,
                provider_kind: None,
                group_filter: None,
                search: None,
                status: Some(AccountStatus::Normal),
                sort: None,
            };
            let result = self
                .deps
                .store
                .list_accounts(
                    query,
                    AccountListContext {
                        runtime: runtime.clone(),
                        plan_sort: None,
                    },
                )
                .await
                .ok()?;
            if revision.is_some_and(|previous| previous != result.config_revision) {
                return None;
            }
            revision = Some(result.config_revision);
            let count = result.items.len();
            accounts.extend(result.items.into_iter().map(|item| project(item.account)));
            if count < usize::from(PageSize::MAX) {
                break;
            }
        }
        Some((revision?, accounts))
    }

    async fn ready(&self, revision: u64, row: &IqProbeScheduleRow) -> bool {
        let Ok(runtime) = self
            .deps
            .runtime
            .account_rate_limits(std::slice::from_ref(&row.account_id))
            .await
        else {
            return false;
        };
        matches!(self.deps.store.load_account(&row.account_id, runtime).await,
            Ok(Some(item)) if item.projection.status == AccountStatus::Normal)
            && matches!(self.deps.probes.is_current(revision, row).await, Ok(true))
    }

    async fn run_round(
        &self,
        mut row: IqProbeScheduleRow,
        revision: u64,
        kind: IqProbeKind,
        settings: &IqProbeSettings,
    ) {
        let Ok(account) = ProviderAccountId::new(row.account_id.clone()) else {
            return;
        };
        // 恢复期间账号可能先停用再启用，仅凭当前 enabled 无法识别旧回答
        let recovery_version = if row.recovery_passes.is_some() {
            let Ok(Some(record)) = self.deps.store.load_account_record(&account).await else {
                return;
            };
            Some(record.updated_at)
        } else {
            None
        };
        let mut pending = row.pending.take().unwrap_or_else(|| IqProbePending {
            id: IqProbeRound::new_id(),
            kind,
            started_at: Utc::now(),
            retry_at: Utc::now(),
            questions: Vec::with_capacity(settings.questions.len()),
            attempts: Vec::new(),
        });
        let mut revisions = self.deps.revisions.clone();
        for question in settings.questions.iter().skip(pending.questions.len()) {
            let result = tokio::select! {
                biased;
                _ = revisions.wait_for(|current| *current > revision) => return,
                result = self.ask_question(&account, question, &mut pending.attempts, &row, revision) => result,
            };
            let result = match result {
                Ok(result) => result,
                Err(Interrupted::Stale) => return,
                Err(Interrupted::Capacity) => {
                    // 仅由下次周期捡起，保留原题的答错和过载次数
                    pending.retry_at = Utc::now();
                    row.pending = Some(pending);
                    let command = IqProbeSettlement {
                        revision,
                        schedule: &row,
                        round: None,
                        protection: None,
                    };
                    if let Err(error) = self.deps.probes.settle(command).await {
                        warn!(account_id = row.account_id, error = %error, "保存降智检测补测进度失败");
                    }
                    return;
                }
            };
            let overloaded = result.overloaded;
            pending.questions.push(result);
            if overloaded {
                break;
            }
        }
        let overloaded = pending
            .questions
            .last()
            .is_some_and(|question| question.overloaded);
        let mut round = IqProbeRound {
            id: pending.id,
            account_id: row.account_id.clone(),
            kind,
            started_at: pending.started_at,
            finished_at: Utc::now(),
            outcome: round_outcome(&pending.questions),
            action: IqProbeAction::None,
            detail: IqProbeRoundDetail {
                questions: pending.questions,
                ..Default::default()
            },
        };
        let _lock = self.deps.settlement_lock.lock().await;
        if let Some(version) = recovery_version
            && !matches!(self.deps.store.load_account_record(&account).await,
                Ok(Some(record)) if record.updated_at == version)
        {
            return;
        }
        if !matches!(self.deps.probes.is_current(revision, &row).await, Ok(true)) {
            return;
        }
        if row.failed_once && round.outcome == IqProbeOutcome::Failed {
            round.action = self.disable_or_hold(&round, settings).await;
        }
        let needs_protection = overloaded && row.recovery_passes.is_none();
        update_schedule(&mut row, &mut round, settings, overloaded);
        // 保护快照变化时从头复核，持续冲突则只记录未暂停并安排复测
        for attempt in 0..=2 {
            let mut protection = None;
            if needs_protection {
                if attempt < 2 {
                    protection = self.check_protection(&row.account_id, revision).await;
                }
                row.recovery_passes = protection.as_ref().map(|_| 0);
                round.detail.recovery_passes = row.recovery_passes;
                round.detail.pause_action = Some(if protection.is_some() {
                    IqProbePauseAction::Paused
                } else {
                    IqProbePauseAction::Held
                });
            }
            let command = IqProbeSettlement {
                revision,
                schedule: &row,
                round: Some(&round),
                protection: protection.as_ref(),
            };
            match self.deps.probes.settle(command).await {
                Ok(IqProbeCommit::ProtectionChanged) => continue,
                Ok(_) => break,
                Err(error) => {
                    warn!(account_id = round.account_id, round_id = round.id, error = %error, "写入降智检测结果失败");
                    break;
                }
            }
        }
    }

    async fn check_protection(&self, id: &str, revision: u64) -> Option<IqProbeProtection> {
        let (settings, current, _) = self.deps.probes.load_settings().await.ok()??;
        let paused = self.deps.probes.paused_accounts().await.ok()?;
        if current != revision
            || !settings.enabled
            || paused.len() >= usize::try_from(settings.breaker_threshold).ok()?
        {
            return None;
        }
        let (config, mut accounts) = self.normal_accounts(std::convert::identity).await?;
        let target = accounts.iter().find(|account| account.id == id)?;
        let candidates = accounts
            .iter()
            .filter(|account| {
                account.id != id
                    && account.provider_kind == target.provider_kind
                    && account.authentication_kind == target.authentication_kind
                    && account.plan_type == target.plan_type
                    && !paused.contains(&account.id)
            })
            .map(|account| account.id.as_str())
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return None;
        }
        // 不能确认替代资格时保留接单，避免保护检查长时间占住串行处置锁
        let eligible = tokio::time::timeout(
            Duration::from_secs(2),
            self.deps.probes.compatible_alternatives(id, &candidates),
        )
        .await
        .ok()?
        .ok()?;
        accounts.retain(|account| account.id == id || eligible.contains(&account.id));
        let snapshot = protection(self.deps.groups.as_ref(), id, &accounts, config, paused).await?;
        let ids = snapshot.alternatives.keys().cloned().collect::<Vec<_>>();
        let runtime = self.deps.runtime.account_rate_limits(&ids).await.ok()?;
        if runtime
            .cooldown
            .values()
            .any(|limit| limit.is_active(std::time::SystemTime::now()))
        {
            return None;
        }
        Some(snapshot)
    }

    /// 复测仍不及格时停用账号；窗口内自动停号已达阈值时熔断，只标红不停号
    async fn disable_or_hold(
        &self,
        round: &IqProbeRound,
        settings: &IqProbeSettings,
    ) -> IqProbeAction {
        let since =
            Utc::now() - chrono::Duration::minutes(i64::from(IQ_PROBE_BREAKER_WINDOW_MINUTES));
        let disabled_in_window = match self
            .deps
            .probes
            .count_actions_since(IqProbeAction::Disabled, since)
            .await
        {
            Ok(count) => count,
            Err(error) => {
                // 无法确认熔断状态时不冒险停号，下一轮定时测试会再次判断
                warn!(account_id = round.account_id, error = %error, "读取降智检测熔断计数失败，本次不停号");
                return IqProbeAction::None;
            }
        };
        if disabled_in_window >= settings.breaker_threshold {
            warn!(
                account_id = round.account_id,
                round_id = round.id,
                disabled_in_window,
                "降智检测复测不及格，熔断生效未停号"
            );
            return IqProbeAction::BreakerHeld;
        }
        let context = MutationContext {
            actor: MutationActor::System,
            request_id: format!("iq-probe:{}", round.id),
        };
        let command = BatchUpdateAccounts {
            quota_settings: None,
            auto_use_quota_credits: None,
            account_ids: vec![round.account_id.clone()],
            enabled: Some(false),
            concurrency_limit: None,
            weight: None,
            model_access: None,
            group_ids: None,
            outbound_proxy: None,
        };
        match self.deps.accounts.batch_update(&context, command).await {
            Ok(_) => {
                warn!(
                    account_id = round.account_id,
                    round_id = round.id,
                    "降智检测复测不及格，已停用账号"
                );
                IqProbeAction::Disabled
            }
            Err(error) => {
                // 账号可能已被删除或停用，只记日志
                warn!(
                    account_id = round.account_id,
                    round_id = round.id,
                    error = %error,
                    "降智检测停用账号失败"
                );
                IqProbeAction::None
            }
        }
    }

    async fn ask_question(
        &self,
        account: &ProviderAccountId,
        question: &IqProbeQuestion,
        attempts: &mut Vec<IqProbeAttempt>,
        row: &IqProbeScheduleRow,
        revision: u64,
    ) -> Result<IqProbeQuestionResult, Interrupted> {
        let mut answers = attempts.iter().filter(|a| !a.overloaded).count();
        let mut streak = attempts.iter().rev().take_while(|a| a.overloaded).count();
        let model = UpstreamModelId::new(question.model.clone());
        let verdict = loop {
            if !self.ready(revision, row).await {
                return Err(Interrupted::Stale);
            }
            let attempt = match &model {
                Ok(model) => self.ask_once(account, model, question).await?,
                Err(_) => IqProbeAttempt {
                    overloaded: false,
                    answer: String::new(),
                    verdict: IqProbeAttemptVerdict::Error,
                    error: Some("模型名不合法".to_owned()),
                    elapsed_ms: 0,
                },
            };
            let verdict = attempt.verdict;
            let overloaded = attempt.overloaded;
            attempts.push(attempt);
            if overloaded {
                streak += 1;
                if streak >= 3 {
                    break IqProbeQuestionVerdict::Error;
                }
                tokio::time::sleep(Duration::from_secs(if streak == 1 { 1 } else { 3 })).await;
                continue;
            }
            streak = 0;
            answers += 1;
            match verdict {
                IqProbeAttemptVerdict::Pass if answers == 1 => {
                    break IqProbeQuestionVerdict::Passed;
                }
                IqProbeAttemptVerdict::Pass => break IqProbeQuestionVerdict::PassedAfterRetry,
                IqProbeAttemptVerdict::Error => break IqProbeQuestionVerdict::Error,
                IqProbeAttemptVerdict::Fail | IqProbeAttemptVerdict::Unclear => {
                    if answers >= question.max_attempts as usize {
                        break IqProbeQuestionVerdict::Failed;
                    }
                }
            }
        };
        Ok(IqProbeQuestionResult {
            overloaded: streak >= 3,
            prompt: question.prompt.clone(),
            model: question.model.clone(),
            reasoning_effort: question.reasoning_effort.clone(),
            verdict,
            attempts: std::mem::take(attempts),
        })
    }

    async fn ask_once(
        &self,
        account: &ProviderAccountId,
        model: &UpstreamModelId,
        question: &IqProbeQuestion,
    ) -> Result<IqProbeAttempt, Interrupted> {
        let started = Instant::now();
        let answer = tokio::time::timeout(
            ATTEMPT_TIMEOUT,
            self.collect_answer(account, model, question),
        )
        .await
        .unwrap_or_else(|_| {
            Err(AskError::failure(format!(
                "超过 {} 秒未完成",
                ATTEMPT_TIMEOUT.as_secs()
            )))
        });
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match answer {
            Ok(answer) => Ok(IqProbeAttempt {
                overloaded: false,
                verdict: judge(&answer, &question.pass_keywords, &question.fail_keywords),
                answer: truncate_chars(&answer, IQ_PROBE_ANSWER_MAX_CHARS),
                error: None,
                elapsed_ms,
            }),
            Err(AskError::Capacity) => Err(Interrupted::Capacity),
            Err(AskError::Failure {
                overloaded,
                summary,
            }) => Ok(IqProbeAttempt {
                overloaded,
                answer: String::new(),
                verdict: IqProbeAttemptVerdict::Error,
                error: Some(summary),
                elapsed_ms,
            }),
        }
    }

    /// 拼接回答文本；收到失败事件或没有完成事件都算没拿到回答
    async fn collect_answer(
        &self,
        account: &ProviderAccountId,
        model: &UpstreamModelId,
        question: &IqProbeQuestion,
    ) -> Result<String, AskError> {
        let options = AccountConnectionTestOptions {
            input_text: Some(question.prompt.clone()),
            reasoning_effort: question.reasoning_effort.clone(),
        };
        let mut events = self
            .deps
            .accounts
            .test_connection(
                AccountProbeTarget::IqProbe(account.clone()),
                model.clone(),
                options,
            )
            .await
            .map_err(|error| {
                AskError::failure(truncate_chars(error.message(), ERROR_SUMMARY_CHARS))
            })?;
        let mut answer = String::new();
        let mut completed = false;
        while let Some(event) = events.next().await {
            match event {
                AccountConnectionTestEvent::Content { text } => answer.push_str(&text),
                AccountConnectionTestEvent::Completed => completed = true,
                AccountConnectionTestEvent::Failed {
                    source,
                    gateway_error_code,
                    send_state,
                    provider_error_code,
                    provider_error_type,
                    upstream_status,
                    message,
                    ..
                } => {
                    if source != AccountProbeErrorSource::Upstream
                        && send_state == Some(UpstreamSendState::NotSent)
                        && matches!(
                            gateway_error_code,
                            GatewayErrorKind::AccountCapacityUnavailable
                                | GatewayErrorKind::ConcurrencyQueueFull
                                | GatewayErrorKind::ConcurrencyQueueTimeout
                        )
                    {
                        return Err(AskError::Capacity);
                    }
                    let overloaded = source == AccountProbeErrorSource::Upstream
                        && super::judge::overloaded(
                            provider_error_code.as_deref(),
                            provider_error_type.as_deref(),
                            upstream_status,
                            &message,
                        );
                    let summary = match upstream_status {
                        Some(status) => format!("上游 {status}：{message}"),
                        None => message,
                    };
                    let summary = truncate_chars(&summary, ERROR_SUMMARY_CHARS);
                    return Err(AskError::Failure {
                        overloaded,
                        summary,
                    });
                }
                AccountConnectionTestEvent::Started { .. }
                | AccountConnectionTestEvent::Request { .. } => {}
            }
        }
        if completed {
            Ok(answer)
        } else {
            Err(AskError::failure("上游未返回完成事件".to_owned()))
        }
    }
}

enum Interrupted {
    Capacity,
    Stale,
}

enum AskError {
    Capacity,
    Failure { overloaded: bool, summary: String },
}

impl AskError {
    fn failure(summary: String) -> Self {
        Self::Failure {
            overloaded: false,
            summary,
        }
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 记录账号正在考试；考试任务结束（含异常退出）时自动移除
struct RunningGuard {
    running: Arc<Mutex<HashSet<String>>>,
    account_id: String,
}

impl RunningGuard {
    fn acquire(running: &Arc<Mutex<HashSet<String>>>, account_id: &str) -> Option<Self> {
        lock(running).insert(account_id.to_owned()).then(|| Self {
            running: Arc::clone(running),
            account_id: account_id.to_owned(),
        })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        lock(&self.running).remove(&self.account_id);
    }
}
