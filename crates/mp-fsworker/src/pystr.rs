//! Python `str` 的码点模型。
//!
//! Python 文件系统接口用 `surrogateescape` 在字节与 `str` 之间转换：不是合法 UTF-8 的字节
//! `0x80..=0xff` 变成单独的代理码点 `U+DC80..=U+DCFF`。协议里的路径与文件名可能带这类码点
//! （JSON 中写成转义的代理项），Rust `String` 无法表示，因此按码点序列处理。

/// 码点序列（可含单独的代理项）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct PyStr(pub Vec<u32>);

/// 反斜杠。
const BACKSLASH: char = '\\';

impl PyStr {
    /// 由 Rust 字符串构造。
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        Self(text.chars().map(u32::from).collect())
    }

    /// 由文件系统字节按 UTF-8 + `surrogateescape` 解码（Python `os.fsdecode`）。
    #[must_use]
    pub fn from_fs_bytes(bytes: &[u8]) -> Self {
        let mut out = Vec::with_capacity(bytes.len());
        let mut rest = bytes;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.extend(valid.chars().map(u32::from));
                    break;
                }
                Err(err) => {
                    let (valid, after) = rest.split_at(err.valid_up_to());
                    out.extend(
                        std::str::from_utf8(valid)
                            .unwrap_or_default()
                            .chars()
                            .map(u32::from),
                    );
                    let bad = err.error_len().unwrap_or(after.len());
                    out.extend(after[..bad].iter().map(|b| 0xdc00 + u32::from(*b)));
                    rest = &after[bad..];
                }
            }
        }
        Self(out)
    }

    /// 码点个数（Python `len`）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 能否无损转为 Rust 字符串（不含代理项）。
    #[must_use]
    pub fn to_string_lossy(&self) -> String {
        self.0
            .iter()
            .map(|cp| char::from_u32(*cp).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }

    /// 按 UTF-8 + `surrogateescape` 编码（Python `os.fsencode`）。
    ///
    /// # Errors
    ///
    /// 含不能转义的代理项时返回 Python `UnicodeEncodeError` 的文本。
    pub fn to_fs_bytes(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(self.0.len());
        let mut index = 0;
        while index < self.0.len() {
            let cp = self.0[index];
            if (0xd800..=0xdfff).contains(&cp) {
                // CPython 的 UTF-8 编码器先逐个还原开头可转义的代理项（U+DC80..U+DCFF），
                // 遇到第一个不可转义的代理项时，从它到这一串代理项末尾整体报错。
                let mut end = index;
                while end < self.0.len() && (0xd800..=0xdfff).contains(&self.0[end]) {
                    end += 1;
                }
                let escapable = |c: &u32| (0xdc80..=0xdcff).contains(c);
                let Some(offset) = self.0[index..end].iter().position(|c| !escapable(c)) else {
                    out.extend(
                        self.0[index..end]
                            .iter()
                            .map(|c| u8::try_from(c - 0xdc00).unwrap_or(0)),
                    );
                    index = end;
                    continue;
                };
                let start = index + offset;
                let cp = self.0[start];
                return Err(if end - start == 1 {
                    format!(
                        "'utf-8' codec can't encode character '{BACKSLASH}u{cp:04x}' in position {start}: surrogates not allowed"
                    )
                } else {
                    format!(
                        "'utf-8' codec can't encode characters in position {start}-{}: surrogates not allowed",
                        end - 1
                    )
                });
            }
            let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            index += 1;
        }
        Ok(out)
    }

    /// Python `str.strip()`。
    #[must_use]
    pub fn strip(&self) -> &[u32] {
        let start = self
            .0
            .iter()
            .position(|c| !py_isspace(*c))
            .unwrap_or(self.0.len());
        let end = self
            .0
            .iter()
            .rposition(|c| !py_isspace(*c))
            .map_or(start, |i| i + 1);
        &self.0[start..end.max(start)]
    }

    /// 是否等于给定 ASCII 文本。
    #[must_use]
    pub fn eq_str(&self, text: &str) -> bool {
        self.0.len() == text.chars().count()
            && self
                .0
                .iter()
                .zip(text.chars())
                .all(|(a, b)| *a == u32::from(b))
    }

    /// 是否包含码点。
    #[must_use]
    pub fn contains(&self, cp: u32) -> bool {
        self.0.contains(&cp)
    }

    /// 拼接。
    #[must_use]
    pub fn concat(&self, other: &[u32]) -> Self {
        let mut out = self.0.clone();
        out.extend_from_slice(other);
        Self(out)
    }
}

/// Python `str.isspace()` 判定的空白码点。
#[must_use]
pub fn py_isspace(cp: u32) -> bool {
    matches!(
        cp,
        0x09..=0x0d
            | 0x1c..=0x20
            | 0x85
            | 0xa0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
    )
}

/// Python `str.casefold()` 的近似：Unicode 小写映射（`ß` 等少数字符的完整折叠不处理）。
#[must_use]
pub fn casefold(code_points: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(code_points.len());
    for cp in code_points {
        match char::from_u32(*cp) {
            Some(ch) => out.extend(ch.to_lowercase().map(u32::from)),
            None => out.push(*cp),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surrogateescape_round_trip() {
        let bytes = b"a\xff\xe4\xb8\xadb\xe4\xb8";
        let decoded = PyStr::from_fs_bytes(bytes);
        assert_eq!(decoded.0, vec![0x61, 0xdcff, 0x4e2d, 0x62, 0xdce4, 0xdcb8]);
        assert_eq!(decoded.to_fs_bytes().unwrap(), bytes);
    }

    #[test]
    fn unencodable_surrogates() {
        let one = PyStr(vec![0x61, 0xd800]);
        assert_eq!(
            one.to_fs_bytes().unwrap_err(),
            format!(
                "'utf-8' codec can't encode character '{BACKSLASH}ud800' in position 1: surrogates not allowed"
            )
        );
        let run = PyStr(vec![0xdcff, 0xd800, 0x61]);
        assert_eq!(
            run.to_fs_bytes().unwrap_err(),
            format!(
                "'utf-8' codec can't encode character '{BACKSLASH}ud800' in position 1: surrogates not allowed"
            )
        );
        let run = PyStr(vec![0x61, 0xdcff, 0xdcfe, 0xd800, 0xd801, 0xdcff, 0x62]);
        assert_eq!(
            run.to_fs_bytes().unwrap_err(),
            "'utf-8' codec can't encode characters in position 3-5: surrogates not allowed"
        );
        let run = PyStr(vec![0xd800, 0xdcff, 0xdc80]);
        assert_eq!(
            run.to_fs_bytes().unwrap_err(),
            "'utf-8' codec can't encode characters in position 0-2: surrogates not allowed"
        );
    }

    #[test]
    fn strip_python_whitespace() {
        let s = PyStr(vec![0x1c, 0x20, 0x61, 0x3000]);
        assert_eq!(s.strip(), &[0x61]);
    }
}
