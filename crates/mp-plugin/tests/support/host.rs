//! 记录通知与系统消息、可以改认证等级的测试宿主。

use std::sync::{Arc, Mutex};

use jiff::tz::TimeZone;
use mp_message::Message;
use mp_plugin::Host;
use mp_runtime::event::BoxFuture;
use serde_json::{Value, json};

/// 记录通知与系统消息的宿主。
pub struct TestHost {
    level: Mutex<i64>,
    pub messages: Mutex<Vec<Value>>,
    pub alerts: Mutex<Vec<(String, String)>>,
}

impl TestHost {
    pub fn new(level: i64) -> Arc<Self> {
        Arc::new(Self {
            level: Mutex::new(level),
            messages: Mutex::default(),
            alerts: Mutex::default(),
        })
    }

    pub fn set_level(&self, level: i64) {
        *self.level.lock().expect("锁") = level;
    }
}

impl Host for TestHost {
    fn auth_level(&self) -> i64 {
        *self.level.lock().expect("锁")
    }

    fn timezone(&self) -> TimeZone {
        TimeZone::get("Asia/Shanghai").expect("时区")
    }

    fn notify(&self, message: Message) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.messages.lock().expect("锁").push(json!({
                "mtype": message.mtype,
                "title": message.title,
                "text": message.text,
                "link": message.link,
            }));
        })
    }

    fn alert(&self, title: &str, text: &str) {
        let mut alerts = self.alerts.lock().expect("锁");
        alerts.push((title.to_owned(), text.to_owned()));
    }

    fn plugin_link(&self, instance_id: &str) -> Option<String> {
        Some(format!(
            "https://mp.example/#/plugins?tab=installed&id={instance_id}"
        ))
    }
}
