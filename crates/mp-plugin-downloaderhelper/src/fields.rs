//! 活动种子组件可以展示的字段与取值的显示形式（原插件 `module.py` 的 `TorrentField` 与 `convertor.py`）。

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mp_downloader::pyfmt::{
    SizeInput, as_number, format_compact_size, format_duration, py_round, truthy,
};
use serde_json::{Value, json};

macro_rules! fields {
    ($($variant:ident = $key:literal, $title:literal, $source:literal;)*) => {
        /// 展示字段。
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[allow(missing_docs)] // 含义见 [`Field::title`]
        pub enum Field {
            $($variant,)*
        }

        impl Field {
            /// 全部字段，按选项次序。
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// 配置里的取值。
            #[must_use]
            pub const fn key(self) -> &'static str {
                match self {
                    $(Self::$variant => $key,)*
                }
            }

            /// 名称，也是表头。
            #[must_use]
            pub const fn title(self) -> &'static str {
                match self {
                    $(Self::$variant => $title,)*
                }
            }

            /// qBittorrent 任务里的字段名；计算出来的为空。
            const fn source(self) -> &'static str {
                match self {
                    $(Self::$variant => $source,)*
                }
            }

            /// 按配置里的取值查找。
            #[must_use]
            pub fn from_key(key: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|field| field.key() == key)
            }
        }
    };
}

fields! {
    Name = "NAME", "名称", "name";
    SelectSize = "SELECT_SIZE", "选定大小", "size";
    TotalSize = "TOTAL_SIZE", "总大小", "total_size";
    Progress = "PROGRESS", "已完成", "progress";
    State = "STATE", "状态", "state";
    DownloadSpeed = "DOWNLOAD_SPEED", "下载速度", "dlspeed";
    UploadSpeed = "UPLOAD_SPEED", "上传速度", "upspeed";
    RemainingTime = "REMAINING_TIME", "剩余时间", "";
    Ratio = "RATIO", "比率", "ratio";
    Category = "CATEGORY", "分类", "category";
    Tags = "TAGS", "标签", "tags";
    AddTime = "ADD_TIME", "添加时间", "added_on";
    CompleteTime = "COMPLETE_TIME", "完成时间", "completion_on";
    DownloadLimit = "DOWNLOAD_LIMIT", "下载限制", "dl_limit";
    UploadLimit = "UPLOAD_LIMIT", "上传限制", "up_limit";
    Downloaded = "DOWNLOADED", "已下载", "downloaded";
    Uploaded = "UPLOADED", "已上传", "uploaded";
    DownloadedSession = "DOWNLOADED_SESSION", "本次会话下载", "downloaded_session";
    UploadedSession = "UPLOADED_SESSION", "本次会话上传", "uploaded_session";
    Remaining = "REMAINING", "剩余", "";
    SavePath = "SAVE_PATH", "保存路径", "save_path";
    Completed = "COMPLETED", "完成", "completed";
    RatioLimit = "RATIO_LIMIT", "比率限制", "ratio_limit";
}

/// 容量的显示形式（Python `StringUtils.str_filesize`）；没有值时为空串。
#[must_use]
pub fn size(value: Option<&Value>) -> String {
    format_compact_size(&SizeInput::from_value(value))
}

fn speed(value: &Value) -> Value {
    let text = size(Some(value));
    let text = if text.is_empty() { "0B" } else { &text };
    json!(format!("{text}/s"))
}

/// 保留两位小数；整数保持整数。
fn ratio(value: &Value) -> Value {
    match value {
        Value::Number(number) if number.is_f64() => {
            json!(py_round(number.as_f64().unwrap_or_default(), 2))
        }
        Value::Number(_) => value.clone(),
        _ => Value::Null,
    }
}

/// 没有上限时显示 `∞`。
fn limit(value: &Value, show: fn(&Value) -> Value) -> Value {
    match as_number(value) {
        None => Value::Null,
        Some(number) if number <= 0.0 => json!("∞"),
        Some(_) => show(value),
    }
}

#[allow(clippy::cast_possible_truncation)] // 时间戳在范围内，超出时夹住，转换失败为空
fn time(value: &Value, tz: &TimeZone) -> Value {
    let seconds = as_number(value).unwrap_or_default();
    if seconds <= 0.0 {
        return Value::Null;
    }
    let Ok(at) = Timestamp::from_second(seconds as i64) else {
        return value.clone();
    };
    let at = at.to_zoned_datetime(tz.clone());
    json!(at.strftime("%Y/%m/%d %H:%M:%S").to_string())
}

fn state(value: &Value) -> Value {
    let shown = match value.as_str() {
        Some("uploading") => "做种",
        Some("downloading") => "下载中",
        Some("pausedDL") => "暂停",
        Some("stalledDL") => "等待",
        Some("checkingDL") => "校验",
        Some("queuedDL") => "排队",
        Some("stoppedDL") => "已停止",
        _ => return value.clone(),
    };
    json!(shown)
}

/// 还有多少没下载；整数保持整数。
fn remaining(torrent: &Value) -> Option<Value> {
    let (wanted, done) = (torrent.get("size")?, torrent.get("completed")?);
    match (wanted.as_i64(), done.as_i64()) {
        (Some(wanted), Some(done)) => Some(json!(wanted.saturating_sub(done))),
        _ => Some(json!(as_number(wanted)? - as_number(done)?)),
    }
}

/// 按当前速度还要多久；不在下载时为 `0`。
fn remaining_time(torrent: &Value) -> Option<Value> {
    if torrent.get("state")? != "downloading" {
        return Some(json!("0"));
    }
    let speed = as_number(torrent.get("dlspeed")?)?;
    let left = as_number(&remaining(torrent)?)?;
    Some(json!(if speed <= 0.0 || left < 0.0 {
        "∞".to_owned()
    } else if left == 0.0 {
        "0".to_owned()
    } else {
        format_duration(left / speed)
    }))
}

impl Field {
    /// 一个任务在这个字段上显示什么；取不到时为 `null`。
    #[must_use]
    pub fn show(self, torrent: &Value, tz: &TimeZone) -> Value {
        match self {
            Self::RemainingTime => return remaining_time(torrent).unwrap_or_default(),
            Self::Remaining => {
                return remaining(torrent).map_or(Value::Null, |left| json!(size(Some(&left))));
            }
            _ => {}
        }
        let Some(value) = torrent.get(self.source()).filter(|value| !value.is_null()) else {
            return Value::Null;
        };
        match self {
            Self::Name
            | Self::Category
            | Self::SavePath
            | Self::RemainingTime
            | Self::Remaining => value.clone(),
            Self::Progress => as_number(value).map_or(Value::Null, |done| {
                json!(format!("{:.0}%", py_round(done * 100.0, 0)))
            }),
            Self::State => state(value),
            Self::DownloadSpeed | Self::UploadSpeed => speed(value),
            Self::Ratio => ratio(value),
            Self::Tags if truthy(value) => value.clone(),
            Self::Tags => Value::Null,
            Self::AddTime | Self::CompleteTime => time(value, tz),
            Self::DownloadLimit | Self::UploadLimit => limit(value, speed),
            Self::RatioLimit => limit(value, ratio),
            _ => json!(size(Some(value))),
        }
    }
}
