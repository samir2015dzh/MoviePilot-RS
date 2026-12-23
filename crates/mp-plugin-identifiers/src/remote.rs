//! 共享识别词（原 `RemoteIdentifiers`）。

use std::sync::Arc;
use std::time::Duration;

use mp_plugin::{
    Form, Manifest, Plugin, PluginContext, PluginError, PluginResult, Service, ServiceTrigger,
};
use mp_runtime::event::BoxFuture;
use mp_runtime::scheduler::CronTrigger;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use crate::block::{self, is_blank, marker};
use crate::fetch::fetch;
use crate::{IdentifierHost, edit_words, flag};

/// 登记信息，照抄原插件。
pub static REMOTE: Manifest = Manifest {
    desc: "从Github、Etherpad远程文件中获取共享识别词并应用",
    icon: "words.png",
    author: "honue",
    author_url: "https://github.com/honue",
    order: 10,
    ..Manifest::new("RemoteIdentifiers", "共享识别词", "2.4.1")
};

const DEFAULT_CRON: &str = "30 4 * * *";
const DEFAULT_URLS: &str = "https://raw.githubusercontent.com/Putarku/MoviePilot-Help/main/Words/TV.txt\n\
     https://raw.githubusercontent.com/Putarku/MoviePilot-Help/main/Words/anime.txt";
/// 插件数据：上次写入的行。原插件不存数据，退回 Python 版时它不看这一项。
const WRITTEN_KEY: &str = "SyncedIdentifiers";
/// “立即运行一次”的延迟，同原插件。
const ONCE_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct Remote {
    host: Arc<dyn IdentifierHost>,
    ctx: PluginContext,
    enabled: bool,
    skip_blank: bool,
    cron: Option<CronTrigger>,
    urls: Value,
}

pub(crate) async fn create(
    host: Arc<dyn IdentifierHost>,
    ctx: PluginContext,
    config: Map<String, Value>,
) -> PluginResult<Arc<dyn Plugin>> {
    let or = |key: &str, default: &str| {
        let value = config.get(key).filter(|_| flag(&config, key, false));
        value.cloned().unwrap_or_else(|| Value::from(default))
    };
    let cron = or("cron", DEFAULT_CRON);
    let enabled = flag(&config, "enable", false);
    let trigger = CronTrigger::from_crontab(cron.as_str().unwrap_or_default(), ctx.timezone());
    let this = Remote {
        host,
        ctx,
        enabled,
        // 从没保存过配置时为开；保存过却缺这一项的为关，同原插件。
        skip_blank: flag(&config, "flitter", config.is_empty()),
        cron: trigger
            .inspect_err(|reason| {
                if enabled {
                    warn!("定时任务周期写错了，不会定时更新：{reason}");
                }
            })
            .ok(),
        urls: or("file_urls", ""),
    };
    if flag(&config, "onlyonce", false) {
        info!("共享识别词：立即运行一次");
        let once = this.clone();
        this.ctx.later("立即运行一次", ONCE_DELAY, async move {
            once.sync().await
        });
        let saved = json!({
            "onlyonce": false,
            "cron": cron,
            "enable": this.enabled,
            "flitter": this.skip_blank,
            "file_urls": this.urls,
        });
        if let Value::Object(saved) = saved {
            this.ctx.save_config(&saved).await?;
        }
    }
    Ok(Arc::new(this))
}

impl Remote {
    async fn sync(&self) -> PluginResult<()> {
        let urls = self
            .urls
            .as_str()
            .ok_or_else(|| PluginError::new("远程文件地址写错了，应为一行一个地址"))?;
        let mut lines = fetch(&self.host.network(), urls)
            .await
            .map_err(|reason| PluginError::new(format!("{reason}；识别词保持不变")))?;
        if self.skip_blank {
            lines.retain(|line| !line.is_empty());
        }
        let ctx = self.ctx.clone();
        let (count, kept, first) = edit_words(&*self.host, move |db, current| {
            Box::pin(async move {
                let written: Option<Vec<String>> = ctx
                    .data_in(db, WRITTEN_KEY)
                    .await?
                    .and_then(|value| serde_json::from_value(value).ok());
                let done = block::replace(current, &marker(ctx.id()), written.as_deref(), &lines);
                ctx.save_data_in(db, WRITTEN_KEY, &Value::from(done.written.clone()))
                    .await?;
                let count = done.written.iter().filter(|line| !is_blank(line)).count();
                let summary = (count, done.kept, written.is_none());
                Ok((Some(done.list), summary))
            })
        })
        .await?;
        info!("共享识别词已更新，写入 {count} 行");
        if first && kept > 0 {
            let text = format!(
                "全局识别词里，共享识别词标记之后有 {kept} 行不在当前的共享词表里，分不清是手写的还是旧的共享识别词，\
                 已全部保留。请在设置里查看，删掉不需要的"
            );
            warn!("{text}");
            self.ctx.alert(REMOTE.name, &text);
        }
        Ok(())
    }
}

impl Plugin for Remote {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn form(&self) -> BoxFuture<'_, PluginResult<Form>> {
        Box::pin(async { Ok(form()) })
    }

    fn services(&self) -> Vec<Service> {
        let service = |cron| Service {
            id: "RemoteIdentifiers".into(),
            name: "获取远端识别词".into(),
            trigger: ServiceTrigger::Crontab(cron),
            timeout: None,
        };
        self.cron.clone().map(service).into_iter().collect()
    }

    fn run_service<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, PluginResult<()>> {
        Box::pin(self.sync())
    }
}

fn column(width: u8, component: &str, props: &Value) -> Value {
    json!({
        "component": "VCol",
        "props": {"cols": 12, "md": width},
        "content": [{"component": component, "props": props}],
    })
}

fn notice(kind: &str, text: &str) -> Value {
    json!({"component": "VRow", "content": [{
        "component": "VCol",
        "props": {"cols": 12},
        "content": [{
            "component": "VAlert",
            "props": {"type": kind, "variant": "tonal", "text": text},
        }],
    }]})
}

fn form() -> Form {
    let switch = |width, model: &str, label: &str| {
        column(width, "VSwitch", &json!({"model": model, "label": label}))
    };
    let cron = json!({"model": "cron", "label": "定时任务周期", "placeholder": DEFAULT_CRON});
    let urls = json!({
        "model": "file_urls",
        "rows": 6,
        "label": "远程文件地址（一行一个）",
        "placeholder": "如果是Github文件地址请注意填写包含raw的! 这个才是文件地址，其他的是这个文件的页面地址",
    });
    let model = json!({
        "enable": false,
        "onlyonce": false,
        "flitter": true,
        "cron": DEFAULT_CRON,
        "file_urls": DEFAULT_URLS,
    });
    Form {
        conf: vec![json!({"component": "VForm", "content": [
            {"component": "VRow", "content": [
                switch(2, "enable", "启用插件"),
                switch(2, "flitter", "过滤空白行"),
                switch(3, "onlyonce", "立即运行一次"),
                column(4, "VTextField", &cron),
            ]},
            {"component": "VRow", "content": [column(12, "VTextarea", &urls)]},
            notice(
                "success",
                "可自己创建分享地址（支持Github及Etherpad），Github需要raw的源文件地址，文件格式与系统中配置格式一致即可。",
            ),
            notice(
                "info",
                "以下共享识别词由第三方审核维护，推荐使用：\
                 https://raw.githubusercontent.com/Putarku/MoviePilot-Help/main/Words/TV.txt、\
                 https://raw.githubusercontent.com/Putarku/MoviePilot-Help/main/Words/anime.txt",
            ),
        ]})],
        model: match model {
            Value::Object(model) => model,
            _ => Map::new(),
        },
    }
}
