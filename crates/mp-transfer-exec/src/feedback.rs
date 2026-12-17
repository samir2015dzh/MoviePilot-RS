//! 整理链对外文案（Python `app/runtime/errors.py` 的 `public_error_message(context="transfer")` 与
//! `app/api/endpoints/transfer.py` 的 `_public_transfer_message`）。
//!
//! 人工复核接口返回步骤错误时使用；#48 的失败通知与 AI 接管复用这里的实现。

use mp_history::py::{collapse_whitespace, strip};

/// `public_error_message` 在 `transfer` 上下文中的兜底文案。
pub const TRANSFER_FALLBACK_MESSAGE: &str = "整理失败，请刷新后重试";

/// `public_error_message(error, context="transfer")`：按 Python 空白规则折叠，空串时用兜底文案。
#[must_use]
pub fn public_error_message(error: Option<&str>) -> String {
    let collapsed = error.map(collapse_whitespace).unwrap_or_default();
    if collapsed.is_empty() {
        TRANSFER_FALLBACK_MESSAGE.to_owned()
    } else {
        collapsed
    }
}

/// `_public_transfer_message`：空值或只含空白时为 `None`，否则为折叠空白后的文案。
#[must_use]
pub fn public_transfer_message(message: Option<&str>) -> Option<String> {
    message
        .filter(|text| !strip(text).is_empty())
        .map(|text| public_error_message(Some(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_whitespace_and_drops_blank_messages() {
        assert_eq!(public_transfer_message(None), None);
        assert_eq!(public_transfer_message(Some(" \u{3000}\n")), None);
        assert_eq!(
            public_transfer_message(Some(" 外部结果\n\t未知 ")).as_deref(),
            Some("外部结果 未知")
        );
        assert_eq!(
            public_error_message(Some("\u{1c}")),
            TRANSFER_FALLBACK_MESSAGE
        );
        assert_eq!(public_error_message(None), TRANSFER_FALLBACK_MESSAGE);
    }
}
