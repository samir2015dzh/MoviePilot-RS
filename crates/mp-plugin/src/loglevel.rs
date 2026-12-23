//! 按实例查询、设置与清除日志等级覆盖（Python `PluginLogLevelControl`）。

use jiff::Timestamp;
use serde_json::{Value, json};

use crate::runtime::PluginRuntime;
use crate::store::{InstanceRow, iso};

/// 日志等级操作失败。
#[derive(Debug, thiserror::Error)]
pub enum LogLevelError {
    /// 插件或实例不存在。
    #[error("{0}")]
    NotFound(String),
    /// 等级不支持。
    #[error("{0}")]
    Invalid(String),
    /// 读写数据库失败。
    #[error("{0}")]
    Store(#[from] sqlx::Error),
}

/// 失效时间的应答写法：UTC，以 `Z` 结尾。
fn response_time(at: Timestamp) -> String {
    iso(at).replace("+00:00", "Z")
}

impl PluginRuntime {
    /// 插件的分身；插件不存在时报错，分身的标识也算不存在。
    async fn clones(&self, id: &str) -> Result<Vec<InstanceRow>, LogLevelError> {
        let rows = self.store().instances().await?;
        let known = self.manifest(id).is_some()
            || rows.iter().any(|row| row.source_id == id)
            || self
                .store()
                .installed()
                .await?
                .iter()
                .any(|item| item == id);
        if !known {
            return Err(LogLevelError::NotFound(format!("插件 {id} 不存在")));
        }
        Ok(rows
            .into_iter()
            .filter(|row| row.source_id == id && row.is_clone())
            .collect())
    }

    async fn check_instance(&self, id: &str, instance_id: &str) -> Result<(), LogLevelError> {
        let clones = self.clones(id).await?;
        if instance_id == id || clones.iter().any(|row| row.instance_id == instance_id) {
            return Ok(());
        }
        Err(LogLevelError::NotFound(format!(
            "插件实例 {instance_id} 不存在"
        )))
    }

    /// 插件本体与全部分身的日志等级，本体在首位。
    pub async fn log_levels(&self, id: &str) -> Result<Value, LogLevelError> {
        let clones = self.clones(id).await?;
        let describe = |instance_id: &str| {
            let log = self.log();
            let set = log.and_then(|log| log.plugin_instance_log_level_override(instance_id));
            json!({
                "instance_id": instance_id,
                "configured_level": set.map(|(level, _)| level),
                "expires_at": set.and_then(|(_, at)| at).map(response_time),
                "effective_level": log.map_or_else(
                    || "INFO".to_owned(),
                    |log| log.effective_plugin_instance_log_level(instance_id),
                ),
            })
        };
        let instances: Vec<Value> = std::iter::once(id)
            .chain(clones.iter().map(|row| row.instance_id.as_str()))
            .map(describe)
            .collect();
        Ok(json!({"plugin_id": id, "instances": instances}))
    }

    /// 设置一个实例的日志等级，立即生效并保存。
    pub async fn set_log_level(
        &self,
        id: &str,
        instance_id: &str,
        level: &str,
        expires_at: Option<Timestamp>,
    ) -> Result<(), LogLevelError> {
        self.check_instance(id, instance_id).await?;
        let invalid = |cause: mp_log::LevelError| LogLevelError::Invalid(cause.to_string());
        let (_, name) = mp_log::parse_plugin_level(level).map_err(invalid)?;
        if let Some(log) = self.log() {
            log.set_plugin_instance_log_level(instance_id, name, expires_at)
                .map_err(invalid)?;
        }
        self.store()
            .save_log_level(instance_id, Some((name, expires_at)))
            .await?;
        Ok(())
    }

    /// 清除一个实例的日志等级覆盖，恢复全局等级；没有设置过时同样成功。
    pub async fn clear_log_level(&self, id: &str, instance_id: &str) -> Result<(), LogLevelError> {
        self.check_instance(id, instance_id).await?;
        if let Some(log) = self.log() {
            log.clear_plugin_instance_log_level(instance_id);
        }
        self.store().save_log_level(instance_id, None).await?;
        Ok(())
    }
}
