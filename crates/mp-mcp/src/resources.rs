//! 只读资源（stub）。
use serde_json::Value;
/// 列表
#[must_use]
pub fn list() -> Vec<Value> {
    Vec::new()
}
/// 读取
#[must_use]
pub fn read(_uri: &str) -> Option<Value> {
    None
}
