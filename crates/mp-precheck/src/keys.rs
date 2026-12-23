//! `SECRET_KEY` 是否固定，以及遗留的 `.credential_key`。只说有没有，不显示值，也不读 `.credential_key` 的内容。

use mp_config::{Environment, Settings};

use crate::report::Item;

pub const ITEM: (&str, &str) = ("keys", "登录密钥");

pub fn check(env: &Environment, settings: &Settings) -> Item {
    let mut item = Item::new(ITEM.0, ITEM.1);
    let value = settings.get("SECRET_KEY").map(|value| value.py_str());
    let generated = settings.default_value("SECRET_KEY").map(|v| v.py_str());
    let how = "在 app.env 里给 SECRET_KEY 写一个固定值（32 位以上的随机字符，可以用 openssl rand -hex 32 生成），\
               重启 Python 版后再检查";
    match value {
        Some(value) if value.trim().is_empty() => {
            item.action("SECRET_KEY 写成了空值，登录凭据等于没有保护", how);
        }
        Some(value) if Some(&value) != generated.as_ref() => {
            item.info("SECRET_KEY 已经固定");
        }
        Some(_) => item.action(
            "SECRET_KEY 没有固定，每次启动都会换一个随机值，已有的登录和已发出的签名链接都会失效",
            how,
        ),
        None => item.unknown("没能读到 SECRET_KEY 的设置", ""),
    }
    item.info("不管是否固定，第一次换到 Rust 版后所有用户都要重新登录一次");
    let leftover = env.config_dir().join(".credential_key");
    match leftover.try_exists() {
        Ok(true) => item.action(
            "配置目录里还有旧版留下的 .credential_key，新版已经不用它",
            "确认不会再退回到很早以前的版本后，手动删除这个文件",
        ),
        Ok(false) => item.info("没有旧版遗留的 .credential_key"),
        Err(_) => item.unknown("没有权限查看配置目录，不知道有没有 .credential_key", ""),
    }
    item
}
