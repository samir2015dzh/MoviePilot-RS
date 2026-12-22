//! `/restart` 的完成通知（Python `SystemChain.restart`、`restart_finish`）：重启前记下要通知的人，下次启动时发送一次。
//!
//! 记录的位置与格式同 Python：`TEMP_PATH/DEFAULT/__system_restart__`，内容是 `{channel, userid, source}` 的 pickle，
//! 从 Python 版重启到 Rust 版（或相反）也能收到通知。读取时只认字典、文本、整数与 `None`，不会执行 pickle 里的代码。
//!
//! 与 Python 不同：先删除记录再发送，中途退出只会少一条通知，不会每次启动都重发；没有受理重启时不留下记录。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use mp_interaction::commands::RestartNotice;
use serde_json::{Map, Value};

/// 记录的大小上限；正常内容不到 1 KiB。
const MAX_BYTES: u64 = 64 * 1024;

/// 记录的位置。
pub(crate) fn path(temp: &Path) -> PathBuf {
    temp.join("DEFAULT").join("__system_restart__")
}

/// 写入记录，覆盖上一次留下的。
pub(crate) fn save(path: &Path, notice: &RestartNotice) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let temp = folder.join(format!(".restart-{}", mp_runtime::event::uuid4()));
    let written = std::fs::File::create_new(&temp)
        .and_then(|mut file| {
            file.write_all(&encode(notice))?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// 删除记录；没有记录时什么也不做。
pub(crate) fn clear(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// 取出并删除记录；读不懂的内容也删除，删除不了时不返回，以免每次启动都通知。
pub(crate) fn take(path: &Path) -> Option<RestartNotice> {
    let mut content = Vec::new();
    match std::fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        opened => {
            if let Err(error) =
                opened.and_then(|file| file.take(MAX_BYTES).read_to_end(&mut content))
            {
                tracing::error!("读取重启记录失败：{error}");
            }
        }
    }
    if let Err(error) = clear(path) {
        tracing::error!("删除重启记录失败，不发送重启完成的通知：{error}");
        return None;
    }
    let notice = decode(&content).and_then(notice);
    if notice.is_none() {
        tracing::warn!("重启记录的内容无法识别，不发送重启完成的通知");
    }
    notice
}

/// 内容不是字典时按 JSON 文本再解析一次（同 Python）。
fn notice(value: Value) -> Option<RestartNotice> {
    let mut fields = match value {
        Value::Object(fields) => fields,
        Value::String(text) => serde_json::from_str(&text).ok()?,
        _ => return None,
    };
    let Some(Value::String(channel)) = fields.remove("channel") else {
        return None;
    };
    Some(RestartNotice {
        channel,
        source: fields
            .remove("source")
            .and_then(|source| source.as_str().map(str::to_owned)),
        userid: fields.remove("userid").unwrap_or(Value::Null),
    })
}

/// `pickle.dumps`（协议 5），逐字节同 Python。
fn encode(notice: &RestartNotice) -> Vec<u8> {
    let mut body = b"}\x94(".to_vec();
    text(&mut body, "channel");
    text(&mut body, &notice.channel);
    text(&mut body, "userid");
    match &notice.userid {
        Value::String(userid) => text(&mut body, userid),
        Value::Number(number) => integer(&mut body, number.as_i64().unwrap_or_default()),
        _ => body.push(b'N'),
    }
    text(&mut body, "source");
    match &notice.source {
        Some(source) => text(&mut body, source),
        None => body.push(b'N'),
    }
    body.extend(b"u.");
    let mut content = b"\x80\x05\x95".to_vec();
    content.extend((body.len() as u64).to_le_bytes());
    content.extend(body);
    content
}

fn text(body: &mut Vec<u8>, text: &str) {
    if let Ok(length) = u8::try_from(text.len()) {
        body.extend([0x8c, length]);
    } else {
        body.push(b'X');
        body.extend(u32::try_from(text.len()).unwrap_or(u32::MAX).to_le_bytes());
    }
    body.extend(text.as_bytes());
    body.push(0x94);
}

fn integer(body: &mut Vec<u8>, number: i64) {
    if let Ok(small) = u8::try_from(number) {
        body.extend([b'K', small]);
    } else if let Ok(small) = u16::try_from(number) {
        body.push(b'M');
        body.extend(small.to_le_bytes());
    } else if let Ok(small) = i32::try_from(number) {
        body.push(b'J');
        body.extend(small.to_le_bytes());
    } else {
        // 去掉不影响符号的高位字节。
        let mut bytes = number.to_le_bytes().to_vec();
        let sign = if number < 0 { 0xff } else { 0 };
        while let [.., before, last] = bytes[..]
            && last == sign
            && (before ^ sign) & 0x80 == 0
        {
            bytes.pop();
        }
        body.push(0x8a);
        body.extend(u8::try_from(bytes.len()));
        body.extend(bytes);
    }
}

/// 只含字典、文本、整数与 `None` 的 pickle；出现其他指令时为 `None`。
fn decode(content: &[u8]) -> Option<Value> {
    let mut input = content;
    let mut stack: Vec<Value> = Vec::new();
    let mut marks: Vec<usize> = Vec::new();
    let mut memo: HashMap<u32, Value> = HashMap::new();
    loop {
        match input.split_off_first()? {
            0x80 => _ = input.split_off_first()?,
            0x95 => _ = input.split_off(..8)?,
            0x94 => _ = memo.insert(u32::try_from(memo.len()).ok()?, stack.last()?.clone()),
            b'q' => {
                let index = u32::from(*input.split_off_first()?);
                memo.insert(index, stack.last()?.clone());
            }
            b'h' => {
                let index = u32::from(*input.split_off_first()?);
                stack.push(memo.get(&index)?.clone());
            }
            b'}' => stack.push(Value::Object(Map::new())),
            b'(' => marks.push(stack.len()),
            b'N' => stack.push(Value::Null),
            b'K' => stack.push((*input.split_off_first()?).into()),
            b'M' => {
                let bytes = input.split_off(..2)?;
                stack.push(u16::from_le_bytes(bytes.try_into().ok()?).into());
            }
            b'J' => {
                let bytes = input.split_off(..4)?;
                stack.push(i32::from_le_bytes(bytes.try_into().ok()?).into());
            }
            0x8a => {
                let length = usize::from(*input.split_off_first()?);
                let bytes = input.split_off(..length)?;
                let negative = bytes.last().is_some_and(|last| last & 0x80 != 0);
                let mut number = [if negative { 0xff } else { 0 }; 8];
                number.get_mut(..length)?.copy_from_slice(bytes);
                stack.push(i64::from_le_bytes(number).into());
            }
            kind @ (0x8c | b'X') => {
                let length = if *kind == b'X' {
                    let bytes = input.split_off(..4)?;
                    usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()?
                } else {
                    usize::from(*input.split_off_first()?)
                };
                let bytes = input.split_off(..length)?;
                stack.push(std::str::from_utf8(bytes).ok()?.into());
            }
            kind @ (b's' | b'u') => {
                let start = if *kind == b'u' {
                    marks.pop()?
                } else {
                    stack.len().checked_sub(2)?
                };
                if start > stack.len() {
                    return None;
                }
                let mut items = stack.split_off(start).into_iter();
                let fields = stack.last_mut()?.as_object_mut()?;
                while let Some(key) = items.next() {
                    fields.insert(key.as_str()?.to_owned(), items.next()?);
                }
            }
            b'.' => return stack.pop(),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// 用完即删的临时目录。
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let name = format!("mp-restart-{}", mp_runtime::event::uuid4());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bytes(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    /// 记录的位置、内容与完成通知同 Python，只通知一次。
    #[test]
    fn markers_match_python() {
        let contract = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/interaction/titles.json"
        );
        let contract: Value =
            serde_json::from_str(&std::fs::read_to_string(contract).unwrap()).unwrap();
        let restart = &contract["restart"];
        let temp = Temp::new();
        let path = path(&temp.0);
        assert_eq!(path, temp.0.join(restart["path"].as_str().unwrap()));
        let markers = restart["markers"].as_array().unwrap();
        assert!(!markers.is_empty());
        for case in markers {
            let expected = notice(case["marker"].clone()).unwrap();
            save(&path, &expected).unwrap();
            let file = bytes(case["file"].as_str().unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), file, "{case}");
            let found = take(&path).unwrap();
            assert_eq!(found, expected);
            assert_eq!(take(&path), None);

            let message = found.finished(&("甲".into(), "乙".into()));
            let post = &case["posts"][0][0];
            assert_eq!(json!(message.channel), post["channel"]);
            assert_eq!(json!(message.source), post["source"]);
            assert_eq!(message.userid, post["userid"]);
            assert!(!message.save_history && post["save_history"].is_null());
            let title = "系统已重启完成！\n";
            assert!(message.title.unwrap().starts_with(title));
            assert!(post["title"].as_str().unwrap().starts_with(title));
            assert_eq!(case["posts"][1], json!([]));
        }
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            0
        );
    }

    /// 读不懂的内容不通知，也不会留到下一次启动。
    #[test]
    fn unknown_content_is_dropped() {
        let temp = Temp::new();
        let path = path(&temp.0);
        assert_eq!(take(&path), None);
        clear(&path).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for content in [
            &b""[..],
            b"\x80\x05}\x94.",
            b"\x80\x05(u.",
            b"\x80\x05N(0u.",
            b"\x80\x05\x8c\xffab.",
            // `os.system("true")`
            b"cos\nsystem\n(S'true'\ntR.",
            b"\x80\x05K\x01.",
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(take(&path), None, "{content:?}");
            assert!(!path.exists());
        }
        // 旧协议与 JSON 文本。
        std::fs::write(
            &path,
            b"\x80\x02}q\x00(X\x07\x00\x00\x00channelq\x01h\x01X\x06\x00\x00\x00useridK\x07u.",
        )
        .unwrap();
        let found = take(&path).unwrap();
        assert_eq!(
            (found.channel.as_str(), found.userid),
            ("channel", json!(7))
        );
        std::fs::write(&path, b"\x80\x05\x8c\x12{\"channel\": \"Web\"}.").unwrap();
        assert_eq!(take(&path).unwrap().channel, "Web");
    }
}
