//! 从 Python 版切换前的只读检查（工单 #109），命令行为 `moviepilot precheck`。
//!
//! 两条硬要求：
//!
//! - **只读**。配置用 [`Settings::load_read_only`] 读取，不写回、不建目录；数据库只用一条连接，会话设为默认只读，每项
//!   检查各在一个 `READ ONLY` 事务里，结束时回滚；不联网，不连下载器、媒体服务器和站点；目录能不能写只看权限，不试写。
//! - **不带密钥**。报告的全部文字只能经 [`Report::seal`] 得到，在那里统一清理；数据库错误只给错误代码和说明，不给原文；
//!   查询不读站点、下载器等的密钥字段。
//!
//! 一项出错不影响其余项；没查到的显示为「无法判断」，不会算作通过。识别词、过滤规则和模板用正式运行的同一段代码试编译、
//! 试渲染，不另写一套判断；「能用但结果可能不同」的写法见 [`dialect`]。

pub mod dialect;
mod keys;
mod naming;
mod queues;
mod reader;
mod redact;
mod removed;
mod report;
mod rules;
mod storage;
mod words;

mod database;

use std::collections::BTreeSet;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::task::Poll;

use mp_config::{ConfigError, Environment, Settings};

pub use naming::{check_naming_template, check_notice_template};
pub use redact::Redactor;
pub use report::{Finding, Item, Level, Report, Status};
pub use rules::check_rule_pattern;
pub use words::check_custom_word;

use reader::Reader;

/// 各项的标识与名称，按输出顺序。
const ITEMS: [(&str, &str); 9] = [
    CONFIG,
    database::ITEM,
    queues::ITEM,
    keys::ITEM,
    words::ITEM,
    rules::ITEM,
    naming::ITEM,
    removed::ITEM,
    storage::ITEM,
];

const CONFIG: (&str, &str) = ("config", "配置文件");

/// 执行一项检查；中途崩溃时只影响这一项，没做完的事务随连接的下一次使用回滚。
async fn guarded(item: (&'static str, &'static str), check: impl Future<Output = Item>) -> Item {
    let mut check = pin!(check);
    poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| check.as_mut().poll(cx))).unwrap_or_else(|_| {
            let reason = "检查这一项时程序出错，没有结果";
            Poll::Ready(Item::unchecked(item.0, item.1, reason))
        })
    })
    .await
}

/// 配置错误的说明；只给设置的名称，不给填写的值。
fn describe(error: &ConfigError) -> String {
    match error {
        ConfigError::Validation { errors } => {
            let fields: BTreeSet<&str> = errors.iter().map(|error| error.field).collect();
            let fields: Vec<&str> = fields.into_iter().collect();
            format!("{} 的值不符合要求", fields.join("、"))
        }
        ConfigError::Source { field, origin } => {
            format!("{field} 的值不是正确的 JSON（写在{origin}里）")
        }
        ConfigError::Io { path, source } => {
            format!("读不了 {}（{:?}）", path.display(), source.kind())
        }
        _ => "设置有误".to_owned(),
    }
}

/// 配置读不出来时其余各项都没法查。
fn aborted(config: Item, reason: &str) -> Report {
    let items = std::iter::once(config)
        .chain(
            ITEMS[1..]
                .iter()
                .map(|(id, title)| Item::unchecked(id, title, reason)),
        )
        .collect();
    Report::seal(items, &Redactor::default())
}

fn config_item(env: &Environment, settings: Option<&Settings>) -> Item {
    let mut item = Item::new(CONFIG.0, CONFIG.1);
    let dir = env.config_dir();
    item.summary = format!("配置目录：{}", dir.display());
    if !dir.is_dir() {
        item.action(
            "配置目录不存在，下面的结果都不可靠",
            "用环境变量 CONFIG_DIR 指明配置目录，指向 app.env 所在的那一层",
        );
    } else if !env.env_file().is_file() {
        item.review(
            "配置目录里没有 app.env，只用了环境变量和默认值",
            "如果平时把设置都写在容器的环境变量里，这是正常的；否则请检查 CONFIG_DIR 是否指对了地方",
        );
    }
    if settings.is_some() {
        item.info("读取方式与正式运行相同，但不会像正式运行那样改写 app.env 和新建目录");
    }
    item
}

/// 执行全部检查。
pub async fn run(env: Environment) -> Report {
    let mut config = config_item(&env, None);
    let settings = match Settings::load_read_only(env.clone()) {
        Ok(settings) => settings,
        Err(ConfigError::UnsupportedDatabaseType { .. }) => {
            config.action(
                "DB_TYPE 设置的不是 PostgreSQL。Rust 版只支持 PostgreSQL，不支持 SQLite，检查到此为止",
                "先在 Python 版里把数据迁移到 PostgreSQL，再重新检查",
            );
            return aborted(config, "数据库类型不受支持，没有检查");
        }
        Err(error) => {
            config.action(
                format!(
                    "配置读不出来：{}。Rust 版启动时也会因此失败",
                    describe(&error)
                ),
                "按提示改正 app.env 或环境变量里对应的设置",
            );
            return aborted(config, "配置读不出来，没有检查");
        }
    };
    let redactor = Redactor::from_settings(&settings);
    let mut items = vec![config_item(&env, Some(&settings))];

    let mut reader = Reader::connect(&settings).await;
    items.push(guarded(database::ITEM, database::check(&mut reader, &settings)).await);
    items.push(guarded(queues::ITEM, queues::check(&mut reader)).await);
    items.push(guarded(keys::ITEM, async { keys::check(&env, &settings) }).await);
    items.push(guarded(words::ITEM, words::check(&mut reader, &redactor)).await);
    items.push(guarded(rules::ITEM, rules::check(&mut reader, &redactor)).await);
    items.push(
        guarded(
            naming::ITEM,
            naming::check(&mut reader, &settings, &redactor),
        )
        .await,
    );
    items.push(
        guarded(
            removed::ITEM,
            removed::check(&mut reader, &env, &settings, &redactor),
        )
        .await,
    );
    items.push(guarded(storage::ITEM, storage::check(&mut reader, &settings)).await);
    reader.close().await;
    debug_assert!(items.iter().zip(ITEMS).all(|(item, (id, _))| item.id == id));
    Report::seal(items, &redactor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_errors_name_the_setting_but_not_its_value() {
        let error = |field| mp_config::FieldError {
            field,
            message: "收到 SECRET".to_owned(),
        };
        let errors = vec![error("API_TOKEN"), error("API_TOKEN")];
        assert_eq!(
            describe(&ConfigError::Validation { errors }),
            "API_TOKEN 的值不符合要求"
        );
    }

    #[tokio::test]
    async fn a_crash_only_affects_its_own_item() {
        let crashed = guarded(words::ITEM, async { panic!("内容 SECRET") }).await;
        assert_eq!(crashed.status(), Status::Unknown);
        assert_eq!(crashed.id, "words");
        assert!(!format!("{crashed:?}").contains("SECRET"));
        let fine = guarded(rules::ITEM, async { Item::new("rules", "过滤规则") }).await;
        assert_eq!(fine.status(), Status::Pass);
    }
}
