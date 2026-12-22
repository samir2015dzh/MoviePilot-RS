//! 契约读取、设置构造与临时目录。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use mp_config::{Environment, PyValue, SettingValues, Settings};
use serde_json::{Map, Value};

/// 读取契约；`{release}` 换成本机的内核版本（默认浏览器标识里有它）。
pub fn contract(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/diagnosis")
        .join(name);
    let release = rustix::system::uname();
    let release = release.release().to_str().unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&text.replace("{release}", release)).unwrap()
}

/// 以默认值为底设置若干字段，不读写文件。
pub fn settings(env: Environment, layers: &[&Map<String, Value>]) -> Settings {
    let mut values = SettingValues::defaults(&env);
    for (name, value) in layers.iter().flat_map(|layer| layer.iter()) {
        values.set(name, &PyValue::from_json(value)).unwrap();
    }
    Settings::from_values(env, values)
}

pub fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// 测试结束即删除的目录。
pub struct Sandbox(pub PathBuf);

impl Sandbox {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mp93-{}-{number}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn write(&self, path: &str, content: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
