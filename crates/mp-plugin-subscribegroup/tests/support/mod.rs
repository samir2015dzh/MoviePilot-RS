//! 测试装置：一次性数据库、插件运行时与识别的替身。

#![allow(dead_code)]

#[path = "../../../mp-db/tests/support/mod.rs"]
pub mod database;
#[path = "../../../mp-plugin/tests/support/host.rs"]
pub mod host;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use database::TestDb;
use host::TestHost;
use mp_meta::MediaType;
use mp_plugin::PluginStore;
use mp_plugin::runtime::{PluginRuntime, RuntimeParts};
use mp_plugin_subscribegroup::host::Categories;
use mp_plugin_subscribegroup::{Deps, registration};
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

pub const ID: &str = "SubscribeGroup";
/// 插件会改的字段。
pub const FIELDS: [&str; 8] = [
    "include",
    "exclude",
    "sites",
    "filter_groups",
    "resolution",
    "quality",
    "effect",
    "save_path",
];
/// 足够让正常情况完成、又不会把卡死拖得太久的上限。
pub const LIMIT: Duration = Duration::from_mins(1);

/// 识别的替身：媒体标识对应的二级分类，空串表示识别到了但没有分类，没有这一项表示识别不到。
#[derive(Default)]
pub struct TestCategories {
    pub answers: Mutex<Value>,
    pub calls: Mutex<Vec<Value>>,
}

impl Categories for TestCategories {
    fn category<'a>(
        &'a self,
        kind: MediaType,
        media_source: &'a str,
        media_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        let call = json!([kind.as_str(), media_source, media_id]);
        self.calls.lock().expect("锁").push(call);
        let answer = self.answers.lock().expect("锁")[media_id].clone();
        Box::pin(async move {
            let category = answer.as_str().ok_or("没有识别到媒体信息")?;
            Ok((!category.is_empty()).then(|| category.to_owned()))
        })
    }
}

/// 场景的材料，与契约同形；缺的部分当作没有。
pub struct Setup<'a> {
    pub label: &'a str,
    pub sites: &'a Value,
    pub groups: &'a Value,
    pub scenario: &'a Value,
}

pub struct Harness {
    pub runtime: PluginRuntime,
    pub bus: EventBus,
    pub pool: PgPool,
    pub categories: Arc<TestCategories>,
    pub db: TestDb,
}

/// 按字段名写入一行。
pub async fn insert(pool: &PgPool, table: &str, record: &Value) {
    let fields = record.as_object().expect("记录");
    let names: Vec<&str> = fields.keys().map(String::as_str).collect();
    let names = names.join(", ");
    let sql = format!(
        "INSERT INTO {table} ({names}) SELECT {names} FROM json_populate_record(NULL::{table}, $1::json)"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(record.to_string())
        .execute(pool)
        .await
        .unwrap_or_else(|cause| panic!("写入 {table} 失败：{cause}"));
}

pub async fn set_system(pool: &PgPool, key: &str, value: &Value) {
    sqlx::query("DELETE FROM systemconfig WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .expect("系统配置");
    sqlx::query("INSERT INTO systemconfig (key, value) VALUES ($1, CAST($2 AS json))")
        .bind(key)
        .bind(value.to_string())
        .execute(pool)
        .await
        .expect("系统配置");
}

impl Harness {
    /// 建库、写入材料并加载插件。
    pub async fn new(setup: Setup<'_>) -> Self {
        let db = TestDb::create(setup.label).await;
        let pool = db.pool().await;
        mp_db::prepare_database(&pool).await.expect("建表");
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        for site in list(setup.sites) {
            insert(&pool, "site", &site).await;
        }
        for record in list(&setup.scenario["subscribes"]) {
            insert(&pool, "subscribe", &record).await;
        }
        for record in list(&setup.scenario["downloads"]) {
            insert(&pool, "downloadhistory", &record).await;
        }
        set_system(&pool, "UserFilterRuleGroups", setup.groups).await;
        for (key, value) in setup.scenario["system"].as_object().into_iter().flatten() {
            set_system(&pool, key, value).await;
        }
        let categories = Arc::new(TestCategories {
            answers: Mutex::new(setup.scenario["categories"].clone()),
            calls: Mutex::default(),
        });
        let store = PluginStore::new(pool.clone());
        store.enable_host(ID).await.expect("安装");
        if let Value::Object(config) = &setup.scenario["config"] {
            store.save_config(ID, ID, config).await.expect("配置");
        }
        for (key, value) in setup.scenario["data"].as_object().into_iter().flatten() {
            store.save_data(ID, key, value).await.expect("数据");
        }
        let bus = EventBus::new();
        bus.start();
        let runtime = PluginRuntime::new(RuntimeParts {
            registrations: vec![registration(Deps {
                pool: pool.clone(),
                categories: Arc::clone(&categories) as _,
            })],
            store,
            bus: bus.clone(),
            host: TestHost::new(2),
            log: None,
        });
        runtime.start().await;
        Self {
            runtime,
            bus,
            pool,
            categories,
            db,
        }
    }

    /// 投递事件并等处理完；处理失败时返回原因。
    pub async fn send(&self, event: EventType, data: &Value) -> Result<(), String> {
        let sent = self
            .bus
            .send_event_strict(event, Some(data.clone()), None, None);
        let sent = tokio::time::timeout(LIMIT, sent).await.expect("超时");
        sent.map(|_| ()).map_err(|cause| cause.to_string())
    }

    pub async fn configure(&self, config: &Value) {
        let config = config.as_object().expect("配置").clone();
        let saved = self.runtime.update_config(ID, config).await;
        saved.expect("保存配置");
    }

    pub async fn config(&self) -> Map<String, Value> {
        self.runtime.store().config(ID).await.expect("配置")
    }

    pub async fn data(&self, key: &str) -> Value {
        let data = self.runtime.store().all_data(ID).await.expect("数据");
        data.get(key).cloned().unwrap_or_else(|| json!([]))
    }

    /// 全部订阅里插件会改的字段。
    pub async fn subscribes(&self) -> Value {
        let sql = format!(
            "SELECT COALESCE(json_agg(s ORDER BY id), '[]')::text FROM (SELECT id, {} FROM subscribe) s",
            FIELDS.join(", ")
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_one(&self.pool);
        let text: String = row.await.expect("订阅").get(0);
        serde_json::from_str(&text).expect("订阅")
    }

    /// 编号为 `id` 的订阅的一个字段。
    pub async fn field(&self, id: i64, field: &str) -> Value {
        let rows = self.subscribes().await;
        let mut rows = rows.as_array().into_iter().flatten();
        let row = rows.find(|row| row["id"] == id).expect("订阅");
        row[field].clone()
    }

    /// 像用户在页面上那样改订阅。
    pub async fn edit(&self, id: i64, field: &str, value: Option<&str>) {
        let sql = format!("UPDATE subscribe SET {field} = $2 WHERE id = $1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(value)
            .execute(&self.pool)
            .await
            .expect("修改订阅");
    }

    pub async fn finish(self) {
        self.runtime.stop().await;
        self.bus.stop().await;
    }
}
