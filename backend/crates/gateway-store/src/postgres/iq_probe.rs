//! 降智检测（fork 自有功能）的建表与 PostgreSQL 读写
//!
//! 原版迁移完成后幂等创建，恢复排期不占用旧版识别答错复测的字段

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::iq_probe::{
        IqProbeAction, IqProbeKind, IqProbeOutcome, IqProbePausedAccount, IqProbePending,
        IqProbeRound, IqProbeRoundDetail, IqProbeRoundsView, IqProbeScheduleRow, IqProbeSettings,
    },
    ports::{
        iq_probe::{
            IqProbeCommit, IqProbeProtection, IqProbeSettlement, IqProbeStore,
            StoredIqProbeSettings,
        },
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
    },
};
use sqlx::{PgConnection, PgPool, Row as _, postgres::PgRow, types::Json};

use crate::{StoreResult, admin_store_error, iq_probe_pause::IqProbePauses, postgres_unavailable};

const RESOURCE: &str = "iq probe";

const SCHEMA: &[&str] = &[
    "create table if not exists fork_iq_probe_settings (
        id smallint primary key check (id = 1),
        config jsonb not null,
        revision bigint not null default 1,
        slot_cursor_at timestamptz,
        updated_at timestamptz not null default now()
    )",
    "create table if not exists fork_iq_probe_schedule (
        account_id text primary key,
        next_due_at timestamptz not null,
        recheck_due_at timestamptz,
        last_started_at timestamptz
    )",
    "create table if not exists fork_iq_probe_state (
        account_id text primary key references provider_accounts(id) on delete cascade,
        version bigint not null check (version > 0),
        last_round_id text,
        recovery_passes smallint check (recovery_passes in (0,1)),
        follow_up_at timestamptz,
        failed_once boolean not null,
        overload_streak bigint not null,
        pending jsonb,
        check (recovery_passes is null or follow_up_at is not null)
    )",
    "create table if not exists fork_iq_probe_rounds (
        id text primary key,
        account_id text not null,
        kind text not null check (kind in ('scheduled','recheck')),
        started_at timestamptz not null,
        finished_at timestamptz not null,
        outcome text not null check (outcome in ('passed','passed_after_retry','failed','error')),
        action text not null check (action in ('none','disabled','breaker_held')),
        detail jsonb not null
    )",
    "create index if not exists fork_iq_probe_rounds_account_idx on fork_iq_probe_rounds (account_id, started_at desc)",
    "create index if not exists fork_iq_probe_rounds_action_idx on fork_iq_probe_rounds (action, finished_at)",
];

/// 在原版迁移成功后创建 fork 自有表；只读连接不调用
pub(crate) async fn ensure_fork_iq_probe_schema(pool: &PgPool) -> StoreResult<()> {
    for &statement in SCHEMA {
        sqlx::query(statement)
            .execute(pool)
            .await
            .map_err(|source| postgres_unavailable("create fork iq probe tables", source))?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct PgIqProbeStore {
    pool: PgPool,
    cooldowns: Arc<crate::redis::RedisCredentialCooldownRepository>,
    pub(crate) pauses: Arc<IqProbePauses>,
}

impl PgIqProbeStore {
    #[must_use]
    pub fn new(
        pool: PgPool,
        cooldowns: Arc<crate::redis::RedisCredentialCooldownRepository>,
    ) -> Self {
        Self {
            pool,
            cooldowns,
            pauses: Arc::default(),
        }
    }

    // 对账与结算使用相同的写入顺序，先等待可能已发出但未确认的提交结束
    pub(crate) async fn hydrate(&self) -> StoreResult<()> {
        let _writer = self.pauses.writer.lock().await;
        self.reload_pauses()
            .await
            .map_err(|e| postgres_unavailable("load iq probe pauses", e))
    }

    async fn reload_pauses(&self) -> AdminStoreResult<()> {
        let mut tx = self.pool.begin().await.map_err(write_error)?;
        sqlx::query("select id from fork_iq_probe_settings where id = 1 for share")
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
        let paused = read_paused(&mut tx).await?;
        tx.commit().await.map_err(write_error)?;
        self.pauses.replace(paused);
        Ok(())
    }
}

#[async_trait]
impl IqProbeStore for PgIqProbeStore {
    async fn load_settings(&self) -> AdminStoreResult<Option<StoredIqProbeSettings>> {
        let row = sqlx::query(
            "select config, revision, slot_cursor_at from fork_iq_probe_settings where id = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| store_error("load iq probe settings", source))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let config: Json<IqProbeSettings> = row
            .try_get("config")
            .map_err(|source| store_error("decode iq probe settings", source))?;
        let revision: i64 = row
            .try_get("revision")
            .map_err(|source| store_error("decode iq probe revision", source))?;
        let cursor: Option<DateTime<Utc>> = row
            .try_get("slot_cursor_at")
            .map_err(|source| store_error("decode iq probe cursor", source))?;
        Ok(Some((
            config.0,
            u64::try_from(revision).map_err(|_| invalid("invalid revision"))?,
            cursor,
        )))
    }

    async fn save_settings(
        &self,
        settings: &IqProbeSettings,
        expected_revision: u64,
    ) -> AdminStoreResult<u64> {
        let expected = sql_revision(expected_revision)?;
        let mut tx = self.pool.begin().await.map_err(write_error)?;
        let previous: Option<Json<IqProbeSettings>> = sqlx::query_scalar(
            "select config from fork_iq_probe_settings where id = 1 and revision = $1 for update",
        )
        .bind(expected)
        .fetch_optional(&mut *tx)
        .await
        .map_err(write_error)?;
        let next: Option<i64> = if expected == 0 {
            sqlx::query_scalar(
                "insert into fork_iq_probe_settings (id, config, revision) values (1, $1, 1)
                 on conflict (id) do nothing returning revision",
            )
            .bind(Json(settings))
            .fetch_optional(&mut *tx)
            .await
        } else {
            sqlx::query_scalar(
                "update fork_iq_probe_settings set config = $1, revision = revision + 1, updated_at = now()
                 where id = 1 and revision = $2 returning revision",
            )
            .bind(Json(settings))
            .bind(expected)
            .fetch_optional(&mut *tx)
            .await
        }.map_err(write_error)?;
        let next = next.ok_or_else(|| {
            AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                RESOURCE,
                "settings revision changed",
            )
        })?;
        // 新题不能接着旧题的答案判分，暂停和已完成的独立复测不受影响
        if previous
            .as_ref()
            .is_some_and(|old| old.questions != settings.questions)
        {
            sqlx::query("update fork_iq_probe_state set pending = null, version = version + 1 where pending is not null")
                .execute(&mut *tx).await.map_err(write_error)?;
        }
        if settings.enabled && previous.is_none_or(|old| !old.enabled) {
            sqlx::query("delete from fork_iq_probe_schedule s where s.recheck_due_at is null
                and not exists (select 1 from fork_iq_probe_state t where t.account_id = s.account_id
                                and (t.follow_up_at is not null or t.pending is not null))")
                .execute(&mut *tx).await.map_err(write_error)?;
            sqlx::query("update fork_iq_probe_settings set slot_cursor_at = null where id = 1")
                .execute(&mut *tx)
                .await
                .map_err(write_error)?;
        }
        tx.commit().await.map_err(write_error)?;
        u64::try_from(next).map_err(|_| invalid("invalid revision"))
    }

    async fn assign_slots(
        &self,
        revision: u64,
        slots: &[(String, DateTime<Utc>)],
    ) -> AdminStoreResult<()> {
        if slots.is_empty() {
            return Ok(());
        }
        let (ids, times): (Vec<_>, Vec<_>) =
            slots.iter().map(|(id, at)| (id.as_str(), *at)).unzip();
        let mut tx = self.pool.begin().await.map_err(write_error)?;
        if lock_settings(&mut tx, revision).await?.is_none() {
            return Ok(());
        }
        sqlx::query(
            "with assigned as (
                 insert into fork_iq_probe_schedule (account_id, next_due_at)
                 select x.id, x.slot from unnest($1::text[], $2::timestamptz[]) x(id, slot)
                 join provider_accounts a on a.id = x.id where a.enabled
                 on conflict do nothing returning next_due_at
             ) update fork_iq_probe_settings set slot_cursor_at = (select max(next_due_at) from assigned)
               where id = 1 and exists (select 1 from assigned)",
        ).bind(ids).bind(times).execute(&mut *tx).await.map_err(write_error)?;
        tx.commit().await.map_err(write_error)
    }

    async fn list_schedule(&self) -> AdminStoreResult<Vec<IqProbeScheduleRow>> {
        let rows = sqlx::query(
            "select s.account_id, a.created_at, s.next_due_at, s.last_started_at,
                    coalesce(t.follow_up_at, s.recheck_due_at) as recheck_due_at,
                    coalesce(t.version, 0) as version, t.recovery_passes,
                    coalesce(t.overload_streak, 0) as overload_streak, t.pending,
                    (s.recheck_due_at is not null or coalesce(t.failed_once, false)) as failed_once
             from fork_iq_probe_schedule s join provider_accounts a on a.id = s.account_id
             left join fork_iq_probe_state t on t.account_id = s.account_id
             where a.enabled order by s.account_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| store_error("list iq probe schedule", e))?;
        rows.iter().map(decode_schedule).collect()
    }

    async fn paused_accounts(&self) -> AdminStoreResult<BTreeSet<String>> {
        let mut conn = self.pool.acquire().await.map_err(write_error)?;
        read_paused(&mut conn).await
    }

    async fn compatible_alternatives(
        &self,
        target: &str,
        candidates: &[&str],
    ) -> AdminStoreResult<BTreeSet<String>> {
        // 沿用选号时凭据版本与套餐对目录的约束。目录不同则不能仅凭账号权限推断可替代
        let rows = sqlx::query_as::<_, (String, i64)>(
            "with catalogs as (
                 select a.id, a.credential_revision, c.document_hash from provider_accounts a
                 left join provider_account_model_catalogs c on a.id=c.account_id
                   and a.credential_revision=c.credential_revision
                   and a.plan_type is not distinct from c.plan_type
                 where a.enabled and (a.id=$1 or a.id=any($2))
             )
             select c.id, c.credential_revision from catalogs c join catalogs t on t.id=$1
             where c.id<>t.id and c.document_hash is not distinct from t.document_hash",
        )
        .bind(target)
        .bind(candidates)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| store_error("compare iq probe model catalogs", e))?;
        self.cooldowns
            .without_scoped_cooldowns(rows)
            .await
            .map_err(|e| admin_store_error("read iq probe model cooldowns", e))
    }

    async fn is_current(&self, revision: u64, row: &IqProbeScheduleRow) -> AdminStoreResult<bool> {
        sqlx::query_scalar(
            "select exists(select 1 from fork_iq_probe_settings c
                 join fork_iq_probe_schedule s on s.account_id = $1
                 join provider_accounts a on a.id = s.account_id
                 left join fork_iq_probe_state t on t.account_id = s.account_id
                 where c.id = 1 and c.revision = $2 and (c.config->>'enabled')::boolean
                 and a.created_at = $3 and a.enabled and coalesce(t.version, 0) = $4)",
        )
        .bind(&row.account_id)
        .bind(sql_revision(revision)?)
        .bind(row.account_created_at)
        .bind(row.version)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| store_error("check iq probe task", e))
    }

    async fn delete_orphan_schedule(&self) -> AdminStoreResult<u64> {
        let _writer = self.pauses.writer.lock().await;
        let result = sqlx::query(
            "delete from fork_iq_probe_schedule s
             where not exists (select 1 from provider_accounts a where a.id = s.account_id)",
        )
        .execute(&self.pool)
        .await
        .map_err(|source| store_error("delete orphan iq probe schedule", source))?;
        // 账号删除通过外键直接清除状态，关闭检测时也要同步，并补偿提交途中取消
        self.reload_pauses().await?;
        Ok(result.rows_affected())
    }

    async fn settle(&self, command: IqProbeSettlement<'_>) -> AdminStoreResult<IqProbeCommit> {
        let _writer = self.pauses.writer.lock().await;
        let mut tx = self.pool.begin().await.map_err(write_error)?;
        let result = apply_settlement(&mut tx, &command).await?;
        if result == IqProbeCommit::Applied {
            let id = &command.schedule.account_id;
            let paused = command.schedule.recovery_passes.is_some();
            // 提交窗口内保守阻止新派单，解除必须等提交确认
            if paused {
                self.pauses.set(id, true);
            }
            if let Err(error) = tx.commit().await {
                self.reload_pauses().await?;
                return Err(write_error(error));
            }
            if !paused {
                self.pauses.set(id, false);
            }
        }
        Ok(result)
    }

    async fn list_recent_rounds(
        &self,
        account_ids: &[String],
        per_account: u32,
    ) -> AdminStoreResult<IqProbeRoundsView> {
        // 同一快照下读取历史与当前暂停，无历史时也必须返回暂停进度
        let mut tx = self.pool.begin().await.map_err(write_error)?;
        sqlx::query("set transaction isolation level repeatable read read only")
            .execute(&mut *tx)
            .await
            .map_err(write_error)?;
        let rows = sqlx::query(
            "select id, account_id, kind, started_at, finished_at, outcome, action, detail
             from (
                 select r.*, row_number() over (partition by account_id order by started_at desc, id desc) as rank
                 from fork_iq_probe_rounds r
                 where account_id = any($1)
             ) ranked
             where rank <= $2
             order by account_id, started_at desc, id desc",
        )
        .bind(account_ids)
        .bind(i64::from(per_account))
        .fetch_all(&mut *tx)
        .await
        .map_err(|source| store_error("list iq probe rounds", source))?;
        let paused = sqlx::query_as::<_, (String, i16)>(
            "select account_id, recovery_passes from fork_iq_probe_state
             where account_id = any($1) and recovery_passes is not null order by account_id",
        )
        .bind(account_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| store_error("list iq probe pauses", e))?;
        tx.commit().await.map_err(write_error)?;
        Ok(IqProbeRoundsView {
            items: rows
                .iter()
                .map(decode_round)
                .collect::<AdminStoreResult<_>>()?,
            paused_accounts: paused
                .into_iter()
                .map(|(account_id, passes)| {
                    Ok(IqProbePausedAccount {
                        account_id,
                        recovery_passes: decode_passes(passes)?,
                    })
                })
                .collect::<AdminStoreResult<_>>()?,
        })
    }

    async fn count_actions_since(
        &self,
        action: IqProbeAction,
        since: DateTime<Utc>,
    ) -> AdminStoreResult<u32> {
        let count: i64 = sqlx::query_scalar(
            "select count(*) from fork_iq_probe_rounds where action = $1 and finished_at >= $2",
        )
        .bind(action.as_str())
        .bind(since)
        .fetch_one(&self.pool)
        .await
        .map_err(|source| store_error("count iq probe actions", source))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn delete_rounds_before(&self, before: DateTime<Utc>) -> AdminStoreResult<u64> {
        let result = sqlx::query("delete from fork_iq_probe_rounds where started_at < $1")
            .bind(before)
            .execute(&self.pool)
            .await
            .map_err(|source| store_error("delete expired iq probe rounds", source))?;
        Ok(result.rows_affected())
    }
}

fn sql_revision(value: u64) -> AdminStoreResult<i64> {
    i64::try_from(value).map_err(|_| invalid("invalid revision"))
}

fn decode_passes(passes: i16) -> AdminStoreResult<u8> {
    u8::try_from(passes).map_err(|_| invalid("invalid recovery passes"))
}

fn write_error(source: sqlx::Error) -> AdminStoreError {
    store_error("update iq probe state", source)
}

// 所有账号共享同一把设置行锁，暂停名额检查与发布前的状态写入不能交错
async fn lock_settings(conn: &mut PgConnection, revision: u64) -> AdminStoreResult<Option<i64>> {
    sqlx::query_scalar(
        "select (config->>'breakerThreshold')::bigint from fork_iq_probe_settings
         where id = 1 and revision = $1 and (config->>'enabled')::boolean for update",
    )
    .bind(sql_revision(revision)?)
    .fetch_optional(conn)
    .await
    .map_err(write_error)
}

async fn read_paused(conn: &mut PgConnection) -> AdminStoreResult<BTreeSet<String>> {
    let ids = sqlx::query_scalar::<_, String>(
        "select account_id from fork_iq_probe_state where recovery_passes is not null",
    )
    .fetch_all(conn)
    .await
    .map_err(|e| store_error("read iq probe pauses", e))?;
    Ok(ids.into_iter().collect())
}

async fn protection_current(
    conn: &mut PgConnection,
    account_id: &str,
    protection: &IqProbeProtection,
    limit: i64,
) -> AdminStoreResult<bool> {
    let paused = read_paused(conn).await?;
    if paused != protection.paused
        || paused.len() >= usize::try_from(limit).unwrap_or(0)
        || protection.alternatives.is_empty()
        || protection
            .alternatives
            .keys()
            .any(|id| id == account_id || paused.contains(id))
    {
        return Ok(false);
    }
    // 只锁定 Admin 用作保护依据的账号，期间凭据、额度或权限有变则重新评估
    let ids = protection.alternatives.keys().collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, (String, DateTime<Utc>)>(
        "select id, updated_at from provider_accounts where id = any($1) and enabled order by id for share",
    ).bind(&ids).fetch_all(conn).await.map_err(write_error)?;
    Ok(rows.len() == ids.len()
        && rows
            .iter()
            .all(|(id, at)| protection.alternatives.get(id) == Some(at)))
}

async fn apply_settlement(
    conn: &mut PgConnection,
    command: &IqProbeSettlement<'_>,
) -> AdminStoreResult<IqProbeCommit> {
    let row = command.schedule;
    let Some(limit) = lock_settings(conn, command.revision).await? else {
        return Ok(IqProbeCommit::Stale);
    };
    // 与账号批量更新保持相同锁序，避免持有账号锁再等待配置行
    if let Some(protection) = command.protection {
        let revision: i64 = sqlx::query_scalar(
            "select config_revision from runtime_settings where id = 1 for share",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(write_error)?;
        if revision != sql_revision(protection.config_revision.get())? {
            return Ok(IqProbeCommit::ProtectionChanged);
        }
    }
    let current = sqlx::query(
        "select a.enabled, coalesce(t.version, 0) as version, t.last_round_id,
                t.recovery_passes is not null as paused, t.pending->>'id' as pending_id
         from provider_accounts a join fork_iq_probe_schedule s on s.account_id = a.id
         left join fork_iq_probe_state t on t.account_id = a.id
         where a.id = $1 and a.created_at = $2 for share of a",
    )
    .bind(&row.account_id)
    .bind(row.account_created_at)
    .fetch_optional(&mut *conn)
    .await
    .map_err(write_error)?;
    let Some(current) = current else {
        return Ok(IqProbeCommit::Stale);
    };
    let id = match (command.round, &row.pending) {
        (Some(round), None) if round.account_id == row.account_id => &round.id,
        (None, Some(pending)) => &pending.id,
        _ => return Err(invalid("invalid iq probe settlement")),
    };
    let last: Option<String> = current.try_get("last_round_id").map_err(write_error)?;
    if last.as_ref() == Some(id) {
        return Ok(IqProbeCommit::AlreadyProcessed);
    }
    let pending: Option<String> = current.try_get("pending_id").map_err(write_error)?;
    let version: i64 = current.try_get("version").map_err(write_error)?;
    let enabled: bool = current.try_get("enabled").map_err(write_error)?;
    let paused: bool = current.try_get("paused").map_err(write_error)?;
    // 自动停用由 Admin 先提交，只有该轮的停用回执可在停用后入账
    let disabled = command
        .round
        .is_some_and(|r| r.action == IqProbeAction::Disabled);
    if version != row.version
        || enabled == disabled
        || pending.as_ref().is_some_and(|prior| prior != id)
        || ((!enabled || command.round.is_none()) && paused != row.recovery_passes.is_some())
    {
        return Ok(IqProbeCommit::Stale);
    }
    if !paused && row.recovery_passes.is_some() {
        let protection = command
            .protection
            .ok_or_else(|| invalid("missing iq probe protection"))?;
        if !protection_current(conn, &row.account_id, protection, limit).await? {
            return Ok(IqProbeCommit::ProtectionChanged);
        }
    }
    if let Some(round) = command.round {
        let inserted = sqlx::query(
            "insert into fork_iq_probe_rounds
                 (id, account_id, kind, started_at, finished_at, outcome, action, detail)
             values ($1, $2, $3, $4, $5, $6, $7, $8) on conflict (id) do nothing",
        )
        .bind(&round.id)
        .bind(&round.account_id)
        .bind(round.kind.as_str())
        .bind(round.started_at)
        .bind(round.finished_at)
        .bind(round.outcome.as_str())
        .bind(round.action.as_str())
        .bind(Json(&round.detail))
        .execute(&mut *conn)
        .await
        .map_err(write_error)?;
        if inserted.rows_affected() == 0 {
            return Ok(IqProbeCommit::AlreadyProcessed);
        }
    }
    // 旧版把 recheck_due_at 当作停号前置证据，只允许真实答错的普通复测写入
    let ordinary_failure = row.failed_once && row.recovery_passes.is_none();
    sqlx::query(
        "update fork_iq_probe_schedule set next_due_at = $2, last_started_at = $3,
         recheck_due_at = $4 where account_id = $1",
    )
    .bind(&row.account_id)
    .bind(row.next_due_at)
    .bind(row.last_started_at)
    .bind(row.recheck_due_at.filter(|_| ordinary_failure))
    .execute(&mut *conn)
    .await
    .map_err(write_error)?;
    sqlx::query(
        "insert into fork_iq_probe_state
            (account_id, version, last_round_id, recovery_passes, follow_up_at, failed_once, overload_streak, pending)
         values ($1, 1, $2, $3, $4, $5, $6, $7)
         on conflict (account_id) do update set version = fork_iq_probe_state.version + 1,
            last_round_id = coalesce(excluded.last_round_id, fork_iq_probe_state.last_round_id),
            recovery_passes = excluded.recovery_passes, follow_up_at = excluded.follow_up_at,
            failed_once = excluded.failed_once, overload_streak = excluded.overload_streak, pending = excluded.pending",
    ).bind(&row.account_id).bind(command.round.map(|r| &r.id)).bind(row.recovery_passes.map(i16::from))
        .bind(row.recheck_due_at.filter(|_| !ordinary_failure)).bind(row.failed_once && !ordinary_failure)
        .bind(i64::from(row.overload_streak)).bind(row.pending.as_ref().map(Json))
        .execute(conn).await.map_err(write_error)?;
    Ok(IqProbeCommit::Applied)
}

fn decode_schedule(row: &PgRow) -> AdminStoreResult<IqProbeScheduleRow> {
    let decode = |source| store_error("decode iq probe schedule", source);
    Ok(IqProbeScheduleRow {
        account_id: row.try_get("account_id").map_err(decode)?,
        account_created_at: row.try_get("created_at").map_err(decode)?,
        version: row.try_get("version").map_err(decode)?,
        recovery_passes: row
            .try_get::<Option<i16>, _>("recovery_passes")
            .map_err(decode)?
            .map(decode_passes)
            .transpose()?,
        overload_streak: u32::try_from(row.try_get::<i64, _>("overload_streak").map_err(decode)?)
            .map_err(|_| invalid("invalid overload streak"))?,
        failed_once: row.try_get("failed_once").map_err(decode)?,
        pending: row
            .try_get::<Option<Json<IqProbePending>>, _>("pending")
            .map_err(decode)?
            .map(|value| value.0),
        next_due_at: row.try_get("next_due_at").map_err(decode)?,
        recheck_due_at: row.try_get("recheck_due_at").map_err(decode)?,
        last_started_at: row.try_get("last_started_at").map_err(decode)?,
    })
}

fn decode_round(row: &PgRow) -> AdminStoreResult<IqProbeRound> {
    let decode = |source| store_error("decode iq probe round", source);
    let kind: String = row.try_get("kind").map_err(decode)?;
    let outcome: String = row.try_get("outcome").map_err(decode)?;
    let action: String = row.try_get("action").map_err(decode)?;
    let detail: Json<IqProbeRoundDetail> = row.try_get("detail").map_err(decode)?;
    Ok(IqProbeRound {
        id: row.try_get("id").map_err(decode)?,
        account_id: row.try_get("account_id").map_err(decode)?,
        kind: IqProbeKind::parse(&kind).ok_or_else(|| invalid("unknown round kind"))?,
        started_at: row.try_get("started_at").map_err(decode)?,
        finished_at: row.try_get("finished_at").map_err(decode)?,
        outcome: IqProbeOutcome::parse(&outcome).ok_or_else(|| invalid("unknown round outcome"))?,
        action: IqProbeAction::parse(&action).ok_or_else(|| invalid("unknown round action"))?,
        detail: detail.0,
    })
}

fn invalid(message: &'static str) -> AdminStoreError {
    AdminStoreError::new(AdminStoreErrorKind::Invalid, RESOURCE, message)
}

fn store_error(operation: &'static str, source: sqlx::Error) -> AdminStoreError {
    admin_store_error(RESOURCE, postgres_unavailable(operation, source))
}
