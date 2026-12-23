//! 内置插件：识别词同步两件（工单 #101）。
//!
//! | 标识 | 原插件 | 作用 |
//! | --- | --- | --- |
//! | `RemoteIdentifiers` | `jxxghp/MoviePilot-Plugins` 2.4.1（234c794） | 按 cron 拉取共享识别词，写进全局识别词 |
//! | `USyncIdentifiers` | `wikrin/MoviePilot-Plugins` 1.0.0（6f6d022） | 订阅增、改、删、完成时，把订阅自带的识别词同步到全局识别词 |
//!
//! 标识、表单、配置键与数据键同原插件，Python 版存下的配置与数据直接沿用。两件互不依赖，只是改的是同一份配置：系统配置
//! `CustomIdentifiers`。改写都经 [`IdentifierHost::edit`]，在一个事务里读出、修改、写回，插件自己的记录也在同一个事务里，
//! 与设置页保存互相排队。
//!
//! # 不动所有者手写的识别词
//!
//! 全局识别词是一个数组，手写的与插件写的混在一起。原插件认不清哪些是自己写的，会误删或误改手写内容：
//!
//! | 插件 | 原来的情形 | 现在 |
//! | --- | --- | --- |
//! | 共享 | 标记行之后全部当作自己的：写在后面的（设置页里接着往下写就是这样）下次同步被删 | 记下每次写了哪些行，只换掉这些 |
//! | 共享 | 任何一行只要含有 `RemoteIdentifiers`，从它开始全部删掉 | 只认整行相同的标记行 |
//! | 共享 | 手工改过标记行之后的某一行，下次同步改回去 | 改过的行是手写的，留在原位；原来那一行照常写回 |
//! | 共享 | 返回网页（`<!DOCTYPE html>`）、空内容时照样写入，原有的共享识别词全没了，网页源码成了识别词 | 当作失败，什么都不动 |
//! | 共享 | 分身与本体共用标记行，互相删掉对方的 | 各用各的标记行 |
//! | 订阅 | 订阅里有一行与手写的相同：手写的被挪到最前面，订阅删除、完成或改掉这一行时一起删掉 | 手写的已经有了就不再写，也永远不动它 |
//! | 订阅 | 从没同步过的订阅被删除时，按内容删掉全局里相同的行 | 没写过的不删 |
//! | 订阅 | 订阅识别词里有空行时，手写里的空行全被删掉 | 空行不写也不删 |
//! | 订阅 | 手工又加了一遍同步过的行，撤下时两行都删 | 只撤下自己写的一行 |
//! | 两件 | 先读后写，中间设置页或另一件的保存被盖掉 | 同一个事务，按键排队 |
//!
//! 原则是有记录证明是插件写的才删，没有就留着。下面这些分不出来，按左边的理由处理：
//!
//! - 刚从 Python 版切换过来，共享识别词没有上次写入的记录：标记行之后与这次拉到的相同才换，其余留下并提醒所有者查看，里面可能有
//!   已经从共享词表里去掉的旧行。
//! - 退回 Python 版用过一阵再换回来：期间 Python 更新共享识别词时不记录，对不上的行一样留下，但不再提醒。
//! - Python 版的订阅同步把手写的行当成自己的记进了 `FullIdentifiers`：切换后没法再分辨，按记录当作插件写的。
//! - 标记行被删掉：后面的行都归所有者，新的一段另外写在最后。
//!
//! # 其他有意不同
//!
//! - 手写里已经有的识别词，插件不再写一遍（注释照写）：同一条集数偏移执行两次，集数就错了。
//! - 几个订阅共用一行时，最后一个用它的订阅撤下才删；原插件第一个撤下就删。
//! - 订阅识别词清空时撤下原来写的，原插件不处理；“立即运行一次”会撤下已经不存在的订阅留下的行，并换掉停用期间改过的。
//! - 订阅事件按数据库里当前的识别词处理，不用事件里的快照：重复或迟到的投递不会把旧的写回来。读写失败时返回错误，由 Outbox 重试。
//! - `GITHUB_TOKEN` 只经 HTTPS 发给 GitHub 自己的域名。原插件只要地址里出现 `github` 就发，词表清单里的地址可以把它骗走。
//! - 词表清单（`.json`）里的地址不能指向本机与内网的 IP，除非清单本身就在那台主机上。按域名解析到内网的不检查。
//! - 有大小、行数、单行长度与地址数的上限（见 [`mod@fetch`]）；编译后过大的正则跳过，否则几百行 `\w{100}` 就能耗光内存。
//! - 日志里的地址不带查询参数与账号。
//!
//! 照搬的：全部地址都成功才写入；`.json` 清单里的地址按词表读，不再当作清单；地址里有 `etherpad` 而没有 `export` 时补
//! `/export/txt`；没有填地址时撤下自己的一段。

mod block;
pub mod fetch;
mod ledger;
mod remote;
mod usync;

use std::sync::Arc;

use mp_plugin::{PluginError, PluginResult, Registration};
use mp_runtime::event::BoxFuture;
use serde_json::{Map, Value};
use sqlx::PgConnection;
use tokio::sync::oneshot;

pub use fetch::Network;
pub use remote::REMOTE;
pub use usync::USYNC;

/// 对全局识别词的一次修改：参数是所在的事务与当前值，返回新值；`None` 表示不变，事务照常提交。
pub type Edit = Box<
    dyn for<'c> FnOnce(&'c mut PgConnection, Value) -> BoxFuture<'c, PluginResult<Option<Value>>>
        + Send,
>;

/// 两个插件要用的宿主能力。
pub trait IdentifierHost: Send + Sync {
    /// 在一个事务里改写系统配置 `CustomIdentifiers`，与其他写入排队；提交后等识别端换用新的识别词再返回。
    ///
    /// 调用方中途取消时，已经开始的改写与刷新也要做完。
    fn edit(&self, edit: Edit) -> BoxFuture<'_, PluginResult<()>>;
    /// 访问远程词表的网络设置，每次同步时取当前值。
    fn network(&self) -> Network;
}

/// 登记两个插件。
#[must_use]
pub fn registrations(host: &Arc<dyn IdentifierHost>) -> Vec<Registration> {
    let (remote, usync) = (Arc::clone(host), Arc::clone(host));
    vec![
        Registration::new(&REMOTE, move |ctx, config| {
            remote::create(Arc::clone(&remote), ctx, config)
        }),
        Registration::new(&USYNC, move |ctx, config| {
            usync::create(Arc::clone(&usync), ctx, config)
        }),
    ]
}

/// 修改全局识别词并带回结果。不是数组的值不改：那不是识别词，覆盖就丢了。
async fn edit_words<T, F>(host: &dyn IdentifierHost, change: F) -> PluginResult<T>
where
    T: Send + 'static,
    F: for<'c> FnOnce(
            &'c mut PgConnection,
            Vec<Value>,
        ) -> BoxFuture<'c, PluginResult<(Option<Vec<Value>>, T)>>
        + Send
        + 'static,
{
    let (done, result) = oneshot::channel();
    host.edit(Box::new(move |db, current| {
        Box::pin(async move {
            let words = match current {
                Value::Null => Vec::new(),
                Value::Array(words) => words,
                _ => return Err(PluginError::new("全局识别词的格式不对，没有改动")),
            };
            let (words, value) = change(db, words).await?;
            let _ = done.send(value);
            Ok(words.map(Value::Array))
        })
    }))
    .await?;
    result
        .await
        .map_err(|_| PluginError::new("全局识别词没有改动"))
}

/// 配置里的开关，按 Python 的真值判断；没有这一项时用 `missing`。
fn flag(config: &Map<String, Value>, key: &str, missing: bool) -> bool {
    match config.get(key) {
        None => missing,
        Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}
