//! Emby Webhook 解析（`Emby.get_webhook_message`）。

use serde_json::{Map, Value};

use super::client::Emby;
use crate::identity::from_provider_ids;
use crate::model::WebhookEventInfo;
use crate::pyval::{
    PyErr, PyResult, empty_dict, get, get_or, lax_str, numeric, or_empty, py_len, py_str,
    take_chars, truthy, type_name,
};

/// 简介超过该长度时截断。
const OVERVIEW_MAX: usize = 100;

/// Python `json.loads`：解析失败时为 `None`。
///
/// `serde_json` 不接受 `NaN`/`Infinity`，这类报文按无法解析处理（Python 能解析）。
fn loads(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .inspect_err(|e| tracing::debug!("解析emby webhook报文出错：{e}"))
        .ok()
}

/// `"%s" % value`。
fn fmt(value: &Value) -> String {
    py_str(value)
}

impl Emby {
    /// `get_webhook_message`：解析 Emby Webhook，补全媒体身份与背景图。
    ///
    /// `form` 的 `data` 字段为事件 JSON；没有时以 `args` 作为事件内容。输入为空、JSON 无法解析、缺少
    /// `Event` 或为音频条目时为 `Ok(None)`。
    ///
    /// # Errors
    ///
    /// 事件结构异常时与 Python 一样抛出（`AttributeError`、`TypeError`、`ValidationError`）。
    #[allow(clippy::too_many_lines)]
    pub async fn get_webhook_message(
        &self,
        form: Option<&Value>,
        args: &Map<String, Value>,
    ) -> PyResult<Option<WebhookEventInfo>> {
        let form = form.filter(|f| truthy(f));
        if form.is_none() && args.is_empty() {
            return Ok(None);
        }
        let data = match form {
            Some(form) => match get(form, "data") {
                Ok(data) => data,
                Err(e) => {
                    tracing::debug!("解析emby webhook报文出错：{}", e.message);
                    return Ok(None);
                }
            },
            None => &Value::Null,
        };
        let message = if truthy(data) {
            let Value::String(text) = data else {
                tracing::debug!(
                    "解析emby webhook报文出错：the JSON object must be str, bytes or bytearray, not {}",
                    type_name(data)
                );
                return Ok(None);
            };
            loads(text)
        } else {
            Some(Value::Object(args.clone()))
        };
        let Some(message) = message else {
            return Ok(None);
        };
        let event_type = get(&message, "Event")?;
        if !truthy(event_type) {
            return Ok(None);
        }
        tracing::debug!("接收到emby webhook：{}", py_str(&message));
        if get(or_empty(get(&message, "Item")?), "Type")?.as_str() == Some("Audio") {
            return Ok(None);
        }
        let event = lax_str(event_type)?.unwrap_or_default();
        let mut info = WebhookEventInfo::new(event, "emby");
        let item_value = get(&message, "Item")?;
        if truthy(item_value) {
            let item = item_value;
            let item_type = get(item, "Type")?;
            info.media_type = item_type.clone();
            if matches!(item_type.as_str(), Some("Episode" | "Series" | "Season")) {
                info.item_type = Value::String("TV".to_owned());
                let series_name = get(item, "SeriesName")?;
                let season = get(item, "ParentIndexNumber")?;
                let episode = get(item, "IndexNumber")?;
                info.item_name = if truthy(series_name) && truthy(season) && truthy(episode) {
                    Value::String(format!(
                        "{} S{}E{} {}",
                        fmt(series_name),
                        py_str(season),
                        py_str(episode),
                        fmt(get(item, "Name")?)
                    ))
                } else if truthy(series_name) {
                    Value::String(format!("{} {}", fmt(series_name), fmt(get(item, "Name")?)))
                } else {
                    get(item, "Name")?.clone()
                };
                info.item_id = get(item, "SeriesId")?.clone();
                info.season_id = season.clone();
                info.episode_id = episode.clone();
            } else {
                info.item_type = Value::String("MOV".to_owned());
                info.item_name = Value::String(format!(
                    "{} ({})",
                    fmt(get(item, "Name")?),
                    py_str(get(item, "ProductionYear")?)
                ));
                info.item_id = get(item, "Id")?.clone();
            }
            info.item_path = get(item, "Path")?.clone();
            if matches!(item_type, Value::Array(_) | Value::Object(_)) {
                return Err(PyErr::type_error(format!(
                    "unhashable type: '{}'",
                    type_name(item_type)
                )));
            }
            (info.media_source, info.media_id) =
                if matches!(item_type.as_str(), Some("Episode" | "Season")) {
                    self.series_identity(&info.item_id).await
                } else {
                    from_provider_ids(get(item, "ProviderIds")?)
                };
            let overview = get(item, "Overview")?;
            info.overview = if truthy(overview) && py_len(overview)? > OVERVIEW_MAX {
                Value::String(format!(
                    "{}...",
                    take_chars(&py_str(overview), OVERVIEW_MAX)
                ))
            } else {
                overview.clone()
            };
            info.percentage = get(
                get_or(&message, "TranscodingInfo", empty_dict())?,
                "CompletionPercentage",
            )?
            .clone();
            if !truthy(&info.percentage) {
                let position = get(
                    get_or(&message, "PlaybackInfo", empty_dict())?,
                    "PositionTicks",
                )?;
                let runtime = get(item, "RunTimeTicks")?;
                if truthy(position) && truthy(runtime) {
                    info.percentage = Value::from(percentage(position, runtime)?);
                }
            }
        }
        let session = get(&message, "Session")?;
        if truthy(session) {
            info.ip = get(session, "RemoteEndPoint")?.clone();
            info.device_name = get(session, "DeviceName")?.clone();
            info.client = get(session, "Client")?.clone();
        }
        let user = get(&message, "User")?;
        if truthy(user) {
            info.user_name = get(user, "Name")?.clone();
        }
        let virtual_flag = get(&message, "item_isvirtual")?;
        if truthy(virtual_flag) {
            info.item_isvirtual = virtual_flag.clone();
            info.item_type = get(&message, "item_type")?.clone();
            info.item_name = get(&message, "item_name")?.clone();
            info.item_path = get(&message, "item_path")?.clone();
            let mut ids = Map::new();
            ids.insert("tmdb_id".to_owned(), get(&message, "tmdb_id")?.clone());
            (info.media_source, info.media_id) = from_provider_ids(&Value::Object(ids));
            info.season_id = get(&message, "season_id")?.clone();
            info.episode_id = get(&message, "episode_id")?.clone();
        }
        if truthy(&info.item_id) {
            info.image_url = self
                .get_remote_image_by_id(&py_str(&info.item_id), "Backdrop")
                .await;
        }
        info.json_object = message;
        Ok(Some(info))
    }
}

/// `PositionTicks / RunTimeTicks * 100`。
fn percentage(position: &Value, runtime: &Value) -> PyResult<f64> {
    match (numeric(position), numeric(runtime)) {
        (Some(p), Some(r)) => Ok(p / r * 100.0),
        _ => Err(PyErr::type_error(format!(
            "unsupported operand type(s) for /: '{}' and '{}'",
            type_name(position),
            type_name(runtime)
        ))),
    }
}
