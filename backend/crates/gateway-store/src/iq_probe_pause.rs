//! 单实例业务派单使用的降智检测暂停投影

use std::collections::BTreeSet;
use std::sync::RwLock;

#[derive(Default)]
pub(crate) struct IqProbePauses {
    // 串行化数据库提交与视图发布，读取不等待数据库
    pub(crate) writer: tokio::sync::Mutex<()>,
    accounts: RwLock<BTreeSet<String>>,
}

impl IqProbePauses {
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.accounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }

    pub(crate) fn replace(&self, accounts: BTreeSet<String>) {
        *self
            .accounts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = accounts;
    }

    pub(crate) fn set(&self, id: &str, paused: bool) {
        let mut accounts = self
            .accounts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if paused {
            accounts.insert(id.to_owned());
        } else {
            accounts.remove(id);
        }
    }
}
