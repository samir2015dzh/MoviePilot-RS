//! 任务标识与租约令牌（Python `uuid4().hex`）。
//!
//! 生产用系统随机源生成版本 4 UUID 的十六进制文本；契约回放与测试注入可预测的序列，
//! 抽取次数与 Python 相同（准入在参数校验后抽取一次，claim 无论成败都抽取一次）。

use std::collections::VecDeque;
use std::fmt::Debug;
use std::sync::Mutex;

/// 令牌来源。
pub trait TokenSource: Send + Sync + Debug {
    /// 下一个 32 位小写十六进制标识。
    fn next_hex(&self) -> String;
}

/// 系统随机源生成的 `uuid4().hex`。
#[derive(Debug, Default, Clone, Copy)]
pub struct RandomTokens;

impl TokenSource for RandomTokens {
    /// # Panics
    ///
    /// 系统随机源不可用时 panic（与进程内其他随机标识一致）。
    fn next_hex(&self) -> String {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).expect("系统随机源不可用");
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        hex(&bytes)
    }
}

/// 按序生成 `UUID(int=n).hex`（第 n 次抽取为 n），可预先插入指定值；用于契约回放与测试。
#[derive(Debug, Default)]
pub struct SequentialTokens {
    state: Mutex<(u128, VecDeque<String>)>,
}

impl SequentialTokens {
    /// 从 1 开始计数的序列。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 让下一次抽取返回 `value`（不计入计数）。
    pub fn push_forced(&self, value: impl Into<String>) {
        self.lock().1.push_back(value.into());
    }

    /// 已按序生成的数量（不含插入值）。
    #[must_use]
    pub fn count(&self) -> u128 {
        self.lock().0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (u128, VecDeque<String>)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl TokenSource for SequentialTokens {
    fn next_hex(&self) -> String {
        let mut state = self.lock();
        if let Some(forced) = state.1.pop_front() {
            return forced;
        }
        state.0 += 1;
        format!("{:032x}", state.0)
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_tokens_are_uuid4_hex() {
        let token = RandomTokens.next_hex();
        assert_eq!(token.len(), 32);
        assert_eq!(&token[12..13], "4");
        assert!(matches!(&token[16..17], "8" | "9" | "a" | "b"));
        assert_ne!(token, RandomTokens.next_hex());
    }

    #[test]
    fn sequential_tokens_match_python_uuid_int() {
        let tokens = SequentialTokens::new();
        assert_eq!(tokens.next_hex(), "00000000000000000000000000000001");
        tokens.push_forced("ff");
        assert_eq!(tokens.next_hex(), "ff");
        assert_eq!(tokens.next_hex(), "00000000000000000000000000000002");
        assert_eq!(tokens.count(), 2);
    }
}
