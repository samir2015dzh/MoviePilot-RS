//! 订阅规则自动填充（工单 #100）。

use std::sync::Arc;

use mp_plugin::Registration;
use mp_plugin_subscribegroup::Deps;
use mp_plugin_subscribegroup::host::ChainCategories;

use super::Runtimes;

pub fn registration(runtimes: &Runtimes<'_>) -> Registration {
    mp_plugin_subscribegroup::registration(Deps {
        pool: runtimes.auth.pool().clone(),
        categories: Arc::new(ChainCategories(runtimes.chain.clone())),
    })
}
