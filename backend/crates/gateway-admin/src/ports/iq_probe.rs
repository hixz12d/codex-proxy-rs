//! 降智检测的持久化端口：设置、账号排期与轮次结果都在 fork 自有表中

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::store::AdminStoreResult;
use crate::model::Revision;
use crate::model::iq_probe::{
    IqProbeAction, IqProbeRound, IqProbeRoundsView, IqProbeScheduleRow, IqProbeSettings,
};

/// 已保存的设置、版本与错开排队游标
pub type StoredIqProbeSettings = (IqProbeSettings, u64, Option<DateTime<Utc>>);

/// Admin 选出各受影响范围的替代账号，Store 在提交前检查快照仍有效
pub struct IqProbeProtection {
    pub config_revision: Revision,
    pub paused: BTreeSet<String>,
    pub alternatives: BTreeMap<String, DateTime<Utc>>,
}

/// 排期携带原版本及下一状态，等待容量时只保存进度
pub struct IqProbeSettlement<'a> {
    pub revision: u64,
    pub schedule: &'a IqProbeScheduleRow,
    pub round: Option<&'a IqProbeRound>,
    pub protection: Option<&'a IqProbeProtection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IqProbeCommit {
    Applied,
    AlreadyProcessed,
    Stale,
    ProtectionChanged,
}

#[async_trait]
pub trait IqProbeStore: Send + Sync {
    /// 没有设置行时返回 `None`，由调用方使用默认设置
    async fn load_settings(&self) -> AdminStoreResult<Option<StoredIqProbeSettings>>;

    /// 按 revision 比较写入并返回新版本；从无到有时 `expected_revision` 为 0
    ///
    /// revision 不符时返回 `Conflict`
    async fn save_settings(
        &self,
        settings: &IqProbeSettings,
        expected_revision: u64,
    ) -> AdminStoreResult<u64>;

    /// 只插入缺失的账号，游标与首次排期一起提交
    async fn assign_slots(
        &self,
        revision: u64,
        slots: &[(String, DateTime<Utc>)],
    ) -> AdminStoreResult<()>;

    async fn list_schedule(&self) -> AdminStoreResult<Vec<IqProbeScheduleRow>>;

    async fn paused_accounts(&self) -> AdminStoreResult<BTreeSet<String>>;

    /// 只保留与目标原生目录一致、未被单模型冷却限制的替代账号
    async fn compatible_alternatives(
        &self,
        target: &str,
        candidates: &[&str],
    ) -> AdminStoreResult<BTreeSet<String>>;

    async fn is_current(&self, revision: u64, row: &IqProbeScheduleRow) -> AdminStoreResult<bool>;

    /// 删除账号已不存在的排期，返回删除行数
    async fn delete_orphan_schedule(&self) -> AdminStoreResult<u64>;

    async fn settle(&self, command: IqProbeSettlement<'_>) -> AdminStoreResult<IqProbeCommit>;

    /// 每个账号按开测时间倒序取最近 `per_account` 轮
    async fn list_recent_rounds(
        &self,
        account_ids: &[String],
        per_account: u32,
    ) -> AdminStoreResult<IqProbeRoundsView>;

    /// 统计 `finished_at >= since` 且处置为 `action` 的轮次数
    async fn count_actions_since(
        &self,
        action: IqProbeAction,
        since: DateTime<Utc>,
    ) -> AdminStoreResult<u32>;

    /// 删除开测时间早于 `before` 的轮次，返回删除行数
    async fn delete_rounds_before(&self, before: DateTime<Utc>) -> AdminStoreResult<u64>;
}
