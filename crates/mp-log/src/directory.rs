//! 按文件名读取日志目录里的日志（Python `app/startup/composition/system.py` 的 `_FileLogAdapter` 与
//! `app/application/logquery.py`）。
//!
//! 文件名来自请求，先由 [`LogPath`] 按相对路径逐段核对，再从日志目录起逐级打开，每一级都不跟随符号链接，打开之后
//! 核对是普通文件。日志目录本身可以是符号链接。任何一步都不把整个文件读进内存：全文倒序与归档按块读取，末尾查询与
//! 实时跟随有固定上限。
//!
//! 与 Python 的差异：含 `..` 或以 `/` 开头的文件名一律拒绝，即使最终仍落在日志目录内；日志目录内的符号链接也
//! 一律拒绝。
//!
//! 全部方法都会阻塞，异步代码应在阻塞线程中调用。

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;

use mp_config::{is_py_space, py_strip};
use mp_core::pystr::splitlines;
use rustix::fs::OFlags;

use crate::MAIN_LOG_FILE;
use crate::reader::{COLLECT_LIMIT, LogCursor, LogReadError, backups, follow, open, open_file};

/// 末尾查询扫描的字节数上限（Python `MAX_LOG_SCAN_BYTES`）。
const SCAN_BYTES: u64 = 1024 * 1024;
/// 末尾查询返回的字符数上限（Python `MAX_LOG_RESULT_CHARS`）。
const RESULT_CHARS: usize = 48 * 1024;
/// 倒序全文每次读取的字节数。
const BLOCK_BYTES: usize = 64 * 1024;
/// 插件日志所在的子目录。
const PLUGIN_DIRECTORY: &str = "plugins";

/// 日志目录内一个 `.log` 文件的相对路径，已核对不会离开日志目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPath(Vec<String>);

impl LogPath {
    /// 解析请求里的文件名；绝对路径、含 `..` 或空字符、后缀不是 `.log` 的都不接受。
    #[must_use]
    pub fn parse(logfile: &str) -> Option<Self> {
        if logfile.starts_with('/') || logfile.contains('\0') {
            return None;
        }
        let segments: Vec<String> = logfile
            .split('/')
            .filter(|segment| !matches!(*segment, "" | "."))
            .map(str::to_owned)
            .collect();
        if segments.iter().any(|segment| segment == "..") {
            return None;
        }
        // 与 `pathlib` 相同，开头的点不算后缀。
        let (_, suffix) = segments.last()?.trim_start_matches('.').rsplit_once('.')?;
        suffix.eq_ignore_ascii_case("log").then_some(Self(segments))
    }

    /// 文件名，不含目录。
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }
}

/// 归档里的一个日志，已打开，内容由调用方按块读取。
#[derive(Debug)]
pub struct OpenLog {
    /// 文件名，不含目录
    pub name: String,
    /// 已打开的文件
    pub file: File,
    /// 打开时的字节数；之后追加的内容不属于本次归档
    pub size: u64,
}

/// 日志目录。
#[derive(Debug, Clone)]
pub struct LogDirectory {
    root: PathBuf,
}

impl LogDirectory {
    /// 指定日志目录。
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 打开日志目录下的子目录；任何一级不存在时为 `None`。
    fn directory(&self, segments: &[String]) -> Result<Option<OwnedFd>, LogReadError> {
        let mut current = match File::open(&self.root) {
            Ok(root) => OwnedFd::from(root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        for segment in segments {
            match open(&current, segment, OFlags::DIRECTORY)? {
                Some(next) => current = next,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    /// 打开一个日志；不存在时为 `None`。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn open(&self, path: &LogPath) -> Result<Option<File>, LogReadError> {
        let Some((name, directories)) = path.0.split_last() else {
            return Ok(None);
        };
        match self.directory(directories)? {
            Some(directory) => open_file(&directory, name),
            None => Ok(None),
        }
    }

    /// 读取尚未返回过的完整行，规则同 [`crate::ScopedLogReader::follow`]。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn follow(
        &self,
        path: &LogPath,
        cursor: &mut LogCursor,
    ) -> Result<Vec<String>, LogReadError> {
        follow(self.open(path)?, cursor)
    }

    /// 查询日志末尾的记录；日志不存在时为 `None`。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn tail(&self, path: &LogPath, query: &TailQuery) -> Result<Option<LogTail>, LogReadError> {
        let Some(mut file) = self.open(path)? else {
            return Ok(None);
        };
        let start = file.metadata()?.len().saturating_sub(SCAN_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        file.take(SCAN_BYTES).read_to_end(&mut raw)?;
        Ok(Some(query.select(&raw, start > 0)))
    }

    /// 主程序（`moviepilot`）或一个插件的当前日志与滚动备份，备份按修改时间从新到旧，合计最多十个；名称不合法或没有
    /// 日志时为空。其中任何一个是符号链接时整体拒绝。
    ///
    /// # Errors
    ///
    /// 见 [`LogReadError`]。
    pub fn collect(&self, name: &str) -> Result<Vec<OpenLog>, LogReadError> {
        let name = archive_name(name);
        let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if name.is_empty() || !name.bytes().all(valid) {
            return Ok(Vec::new());
        }
        let current = format!("{name}.log");
        let directory = if current == MAIN_LOG_FILE {
            self.directory(&[])?
        } else {
            self.directory(&[PLUGIN_DIRECTORY.to_owned()])?
        };
        let Some(directory) = directory else {
            return Ok(Vec::new());
        };
        let rotated = backups(&directory, &current)?;
        let mut files = Vec::new();
        for name in std::iter::once(current).chain(rotated) {
            if files.len() == COLLECT_LIMIT {
                break;
            }
            // 列出之后又被滚动或清理掉的文件直接跳过。
            if let Some(file) = open_file(&directory, &name)? {
                let size = file.metadata()?.len();
                files.push(OpenLog { name, file, size });
            }
        }
        Ok(files)
    }
}

/// 归档名称的规范写法（Python `name.strip().lower()`）。
#[must_use]
pub fn archive_name(name: &str) -> String {
    py_strip(name).to_lowercase()
}

/// 把日志按行倒序输出（Python `"\n".join(text.split("\n")[::-1])`），从文件末尾起按块读取。
///
/// 行尾 `\r\n`、`\r` 与 `\n` 都算换行，无效的 UTF-8 换成替换字符。只输出打开时已有的内容。
#[derive(Debug)]
pub struct ReversedLines {
    file: File,
    block: usize,
    /// 尚未输出的部分到这里为止（不含），为空表示已全部读完
    end: Option<u64>,
    /// 是否已输出过一行
    started: bool,
    /// 正在分段输出的长行里剩下的范围
    line: Range<u64>,
}

impl ReversedLines {
    /// 从已打开的日志开始。
    ///
    /// # Errors
    ///
    /// 读取文件大小失败。
    pub fn new(file: File) -> io::Result<Self> {
        let end = file.metadata()?.len();
        Ok(Self {
            file,
            block: BLOCK_BYTES,
            end: Some(end),
            started: false,
            line: 0..0,
        })
    }

    fn read(&self, range: &Range<u64>) -> io::Result<Vec<u8>> {
        let length = usize::try_from(range.end - range.start).map_err(io::Error::other)?;
        let mut data = vec![0; length];
        self.file.read_exact_at(&mut data, range.start)?;
        Ok(data)
    }

    /// `end` 之前的一块。
    fn window(&self, end: u64) -> Range<u64> {
        end.saturating_sub(self.block as u64)..end
    }

    /// 两行之间的换行符。
    fn separator(&mut self) -> &'static str {
        if std::mem::replace(&mut self.started, true) {
            "\n"
        } else {
            ""
        }
    }

    /// 输出长行的下一段，不从字符中间断开。
    fn next_piece(&mut self) -> io::Result<String> {
        let end = self.line.end.min(self.line.start + self.block as u64);
        let mut data = self.read(&(self.line.start..end))?;
        if end < self.line.end {
            data.truncate(whole_characters(&data));
        }
        self.line.start += data.len() as u64;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    /// 输出末尾一块里的完整行；这一块里没有完整行时找出整行的范围，留给 [`Self::next_piece`]。
    fn next_block(&mut self, end: u64) -> io::Result<String> {
        let window = self.window(end);
        let data = self.read(&window)?;
        let mut out = String::new();
        let mut rest = data.len();
        while let Some(at) = data[..rest]
            .iter()
            .rposition(|b| matches!(b, b'\n' | b'\r'))
        {
            if at == 0 && data[0] == b'\n' && window.start > 0 {
                // 前一个字节可能是同属一个换行的回车，留到下一块判断。
                break;
            }
            out.push_str(self.separator());
            out.push_str(&String::from_utf8_lossy(&data[at + 1..rest]));
            let paired = data[at] == b'\n' && at > 0 && data[at - 1] == b'\r';
            rest = if paired { at - 1 } else { at };
        }
        if window.start == 0 {
            out.push_str(self.separator());
            out.push_str(&String::from_utf8_lossy(&data[..rest]));
            self.end = None;
        } else if rest < data.len() {
            self.end = Some(window.start + rest as u64);
        } else {
            out.push_str(self.separator());
            self.locate_line(end)?;
        }
        Ok(out)
    }

    /// 找出到 `end` 为止的这一行从哪里开始。
    fn locate_line(&mut self, end: u64) -> io::Result<()> {
        let mut before = end;
        while before > 0 {
            let window = self.window(before);
            let data = self.read(&window)?;
            if let Some(at) = data.iter().rposition(|b| matches!(b, b'\n' | b'\r')) {
                let position = window.start + at as u64;
                let paired = data[at] == b'\n'
                    && position > 0
                    && self.read(&(position - 1..position))? == *b"\r";
                self.line = position + 1..end;
                self.end = Some(if paired { position - 1 } else { position });
                return Ok(());
            }
            before = window.start;
        }
        self.line = 0..end;
        self.end = None;
        Ok(())
    }
}

impl Iterator for ReversedLines {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.line.is_empty() {
            return Some(self.next_piece());
        }
        let end = self.end?;
        Some(self.next_block(end))
    }
}

/// 去掉末尾不完整的 UTF-8 字符后的长度。
fn whole_characters(data: &[u8]) -> usize {
    let recent = data.iter().enumerate().rev().take(3);
    for (at, byte) in recent {
        let width = match byte {
            0x80..=0xbf => continue,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xff => 4,
            _ => 1,
        };
        return if data.len() - at < width {
            at
        } else {
            data.len()
        };
    }
    data.len()
}

/// 日志末尾查询的条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailQuery {
    /// 最多返回的记录数
    pub tail: usize,
    /// 保留的级别，见 [`Self::levels`]；为空时不筛选
    pub levels: Vec<String>,
    /// 小写的关键字，见 [`Self::keyword`]；为空时不筛选
    pub keyword: Option<String>,
}

/// 日志末尾查询的结果（Python `LogTailData` 中由读取得到的部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogTail {
    /// 参与查询的字节数
    pub scanned_bytes: usize,
    /// 是否只扫描了文件的末尾
    pub scan_truncated: bool,
    /// 符合条件的记录数
    pub matched_records: usize,
    /// 返回的记录数
    pub returned_records: usize,
    /// 是否因长度上限少返回了记录
    pub result_truncated: bool,
    /// 记录全文
    pub content: String,
}

impl TailQuery {
    /// 解析级别条件：以逗号、斜杠或空白分隔，兼容常见简写，去重。
    #[must_use]
    pub fn levels(level: Option<&str>) -> Vec<String> {
        let mut levels = Vec::new();
        let upper = level.unwrap_or_default().to_uppercase();
        for item in upper.split(|c: char| matches!(c, ',' | '/') || is_py_space(c)) {
            let item = match item {
                "" => continue,
                "WARN" => "WARNING",
                "FATAL" | "CRIT" => "CRITICAL",
                other => other,
            };
            if !levels.iter().any(|known| known == item) {
                levels.push(item.to_owned());
            }
        }
        levels
    }

    /// 解析关键字：去掉首尾空白并转为小写，没有内容时为 `None`。
    #[must_use]
    pub fn keyword(keyword: Option<&str>) -> Option<String> {
        let keyword = py_strip(keyword.unwrap_or_default());
        (!keyword.is_empty()).then(|| keyword.to_lowercase())
    }

    fn accepts(&self, record: &Record<'_>) -> bool {
        let level = self.levels.is_empty()
            || record
                .level
                .is_some_and(|level| self.levels.iter().any(|known| known == level));
        level
            && self
                .keyword
                .as_ref()
                .is_none_or(|keyword| record.text().to_lowercase().contains(keyword))
    }

    /// 从扫描到的内容里选出记录；`truncated` 表示不是从文件开头读起，首行多半不完整。
    fn select(&self, mut raw: &[u8], truncated: bool) -> LogTail {
        if truncated {
            let first = raw.iter().position(|b| *b == b'\n');
            raw = first.map_or(&[][..], |at| &raw[at + 1..]);
        }
        let text = String::from_utf8_lossy(raw);
        let mut records = split_records(&text);
        records.retain(|record| self.accepts(record));
        let matched = records.len();
        let candidates = &records[matched.saturating_sub(self.tail)..];
        let mut selected = VecDeque::new();
        let mut total = 0;
        for record in candidates.iter().rev() {
            let text = record.text();
            let cost = text.chars().count() + usize::from(!selected.is_empty());
            if total + cost > RESULT_CHARS {
                break;
            }
            selected.push_front(text);
            total += cost;
        }
        let mut result_truncated = selected.len() < candidates.len();
        if let (Some(record), true) = (candidates.last(), selected.is_empty()) {
            // 单条记录本身超限时只保留尾部。
            let text = record.text();
            let skipped = text.chars().count().saturating_sub(RESULT_CHARS);
            selected.push_front(text.chars().skip(skipped).collect());
            result_truncated = true;
        }
        LogTail {
            scanned_bytes: raw.len(),
            scan_truncated: truncated,
            matched_records: matched,
            returned_records: selected.len(),
            result_truncated,
            content: Vec::from(selected).join("\n"),
        }
    }
}

/// 一条日志记录：以 `【级别】` 开头的一行，加上后面不带级别的行。
struct Record<'a> {
    level: Option<&'a str>,
    lines: Vec<&'a str>,
}

impl Record<'_> {
    fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// 行首的 `【级别】`。
fn record_level(line: &str) -> Option<&str> {
    let (level, _) = line.strip_prefix('【')?.split_once('】')?;
    (!level.is_empty() && level.bytes().all(|b| b.is_ascii_uppercase())).then_some(level)
}

fn split_records(text: &str) -> Vec<Record<'_>> {
    let mut records: Vec<Record<'_>> = Vec::new();
    for line in splitlines(text) {
        let level = record_level(line);
        match records.last_mut() {
            Some(record) if level.is_none() => record.lines.push(line),
            _ => records.push(Record {
                level,
                lines: vec![line],
            }),
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    struct Root(PathBuf);

    impl Root {
        fn new(tag: &str) -> Self {
            let name = format!("mp-log-directory-{tag}-{}", std::process::id());
            let root = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("logs/plugins")).unwrap();
            Self(root)
        }

        fn logs(&self) -> LogDirectory {
            LogDirectory::new(self.0.join("logs"))
        }

        fn write(&self, path: &str, content: impl AsRef<[u8]>) {
            fs::write(self.0.join("logs").join(path), content).unwrap();
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn path(text: &str) -> LogPath {
        LogPath::parse(text).unwrap()
    }

    fn refused<T: std::fmt::Debug>(result: &Result<T, LogReadError>) {
        assert!(matches!(result, Err(LogReadError::Refused)), "{result:?}");
    }

    #[test]
    fn only_relative_log_files_are_accepted() {
        for text in [
            "",
            ".",
            "/",
            "/etc/passwd",
            "/logs/moviepilot.log",
            "..",
            "../secret.log",
            "plugins/../moviepilot.log",
            "plugins/../../secret.log",
            "a/..",
            "moviepilot.log/..",
            "moviepilot",
            "moviepilot.log.1",
            "moviepilot.txt",
            ".log",
            "..log",
            "plugins/.log",
            "moviepilot.log\0",
            "a\0/moviepilot.log",
        ] {
            assert_eq!(LogPath::parse(text), None, "{text:?}");
        }
        for (text, segments) in [
            ("moviepilot.log", &["moviepilot.log"][..]),
            ("./moviepilot.log", &["moviepilot.log"]),
            ("plugins//demo.LOG/", &["plugins", "demo.LOG"]),
            ("..a/...b.log", &["..a", "...b.log"]),
            ("..\\secret.log", &["..\\secret.log"]),
            ("%2e%2e.log", &["%2e%2e.log"]),
        ] {
            assert_eq!(path(text).0, segments, "{text}");
        }
    }

    #[test]
    fn links_and_special_files_are_refused_at_every_level() {
        let root = Root::new("links");
        let logs = root.logs();
        fs::create_dir(root.0.join("outside")).unwrap();
        fs::write(root.0.join("outside/demo.log"), "机密\n").unwrap();
        root.write("moviepilot.log", "正常\n");
        for (name, target) in [
            ("out.log", "../outside/demo.log"),
            ("in.log", "moviepilot.log"),
            ("linked", "../outside"),
            ("broken.log", "missing.log"),
        ] {
            symlink(target, root.0.join("logs").join(name)).unwrap();
        }
        fs::create_dir(root.0.join("logs/dir.log")).unwrap();
        for name in [
            "out.log",
            "in.log",
            "linked/demo.log",
            "broken.log",
            "dir.log",
            "moviepilot.log/x.log",
        ] {
            let path = path(name);
            refused(&logs.open(&path));
            refused(&logs.follow(&path, &mut LogCursor::from_tail(1)));
        }
        refused(&logs.open(&path(&format!("{}.log", "长".repeat(200)))));
        assert!(logs.open(&path("missing.log")).unwrap().is_none());
        assert!(logs.open(&path("missing/a.log")).unwrap().is_none());
        // 日志目录本身可以是符号链接。
        symlink("logs", root.0.join("alias")).unwrap();
        let alias = LogDirectory::new(root.0.join("alias"));
        assert!(alias.open(&path("moviepilot.log")).unwrap().is_some());
        let nowhere = LogDirectory::new(root.0.join("nowhere"));
        assert!(nowhere.open(&path("moviepilot.log")).unwrap().is_none());
    }

    #[test]
    fn collects_the_program_or_one_plugin() {
        let root = Root::new("collect");
        let logs = root.logs();
        for name in ["", "missing", "../moviepilot", "a.b", "插件", "a/b", "a b"] {
            assert!(logs.collect(name).unwrap().is_empty(), "{name}");
        }
        let base = std::time::SystemTime::UNIX_EPOCH;
        for index in 0..12_u64 {
            let name = if index == 0 {
                "moviepilot.log".to_owned()
            } else {
                format!("moviepilot.log.{index}")
            };
            root.write(&name, index.to_string());
            File::options()
                .write(true)
                .open(root.0.join("logs").join(&name))
                .unwrap()
                .set_modified(base + std::time::Duration::from_secs(1000 - index))
                .unwrap();
        }
        root.write("moviepilot.logs", "other");
        root.write("plugins/demo.log.1", "备份");
        root.write("plugins/demo2.log", "别的插件");
        let names = |name: &str| -> Vec<String> {
            let files = logs.collect(name).unwrap();
            files.into_iter().map(|file| file.name).collect()
        };
        let main = names(" MoviePilot ");
        assert_eq!(main.len(), 10);
        assert_eq!(main[0], "moviepilot.log");
        assert_eq!(main[9], "moviepilot.log.9");
        // 没有当前日志时只有备份。
        assert_eq!(names("Demo"), ["demo.log.1"]);
        symlink("../moviepilot.log", root.0.join("logs/plugins/demo.log")).unwrap();
        refused(&logs.collect("demo"));
    }

    /// Python 的写法，整个文件读进内存。
    fn reversed(content: &[u8]) -> String {
        let text = String::from_utf8_lossy(content);
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        text.split('\n').rev().collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn reversed_lines_match_reading_everything() {
        let root = Root::new("reversed");
        let mut contents: Vec<Vec<u8>> = [
            "",
            "\n",
            "a",
            "a\n",
            "\na",
            "\n\n\n",
            "\r\n",
            "\r",
            "a\r\nb\rc\n\rd",
            "\r\r\n\n",
            "一二三四五六七八九十\n长\u{1f600}行\r\n",
        ]
        .into_iter()
        .map(|text| text.as_bytes().to_vec())
        .collect();
        contents
            .push(b"\xe4\xb8\n\xff\xfe\xe4\xb8\xad\xf0\x9f\x98\r\x80\x80\x80\x80\x80\n".to_vec());
        // 伪随机组合换行、多字节字符与残缺字节。
        let pieces: [&[u8]; 8] = [
            b"\n",
            b"\r",
            b"\r\n",
            b"ab",
            "中".as_bytes(),
            b"\xe4\xb8",
            b"\x80",
            "\u{1f600}".as_bytes(),
        ];
        let mut seed = 7_u32;
        for _ in 0..200 {
            let mut content = Vec::new();
            for _ in 0..seed % 40 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345) >> 1;
                content.extend_from_slice(pieces[seed as usize / 7 % pieces.len()]);
            }
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345) >> 1;
            contents.push(content);
        }
        for content in contents {
            root.write("a.log", &content);
            let want = reversed(&content);
            for block in [4, 5, 7, 16, BLOCK_BYTES] {
                let file = root.logs().open(&path("a.log")).unwrap().unwrap();
                let mut lines = ReversedLines::new(file).unwrap();
                lines.block = block;
                let mut got = String::new();
                for piece in lines {
                    let piece = piece.unwrap();
                    assert!(piece.len() <= block * 3 + 1, "每段都有上限");
                    got.push_str(&piece);
                }
                assert_eq!(got, want, "{content:?} 每块 {block}");
            }
        }
    }

    #[test]
    fn tail_scan_and_result_are_bounded() {
        let root = Root::new("tail");
        let logs = root.logs();
        let query = |tail| TailQuery {
            tail,
            levels: Vec::new(),
            keyword: None,
        };
        let line = format!("【INFO】{}\n", "长".repeat(100));
        root.write("a.log", line.repeat(8000));
        let tail = logs.tail(&path("a.log"), &query(1000)).unwrap().unwrap();
        assert!(tail.scan_truncated && tail.result_truncated);
        assert!(tail.scanned_bytes <= 1024 * 1024);
        assert!(tail.content.chars().count() <= RESULT_CHARS);
        assert!(tail.content.starts_with("【INFO】"));
        // 单条记录就超过上限时只有末尾。
        root.write("a.log", format!("【ERROR】{}尾", "长".repeat(RESULT_CHARS)));
        let tail = logs.tail(&path("a.log"), &query(1)).unwrap().unwrap();
        assert!(tail.result_truncated);
        assert_eq!(tail.returned_records, 1);
        assert_eq!(tail.content.chars().count(), RESULT_CHARS);
        assert!(tail.content.ends_with('尾'));
    }
}
