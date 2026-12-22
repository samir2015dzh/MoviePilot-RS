//! 日志检查：最近 24 小时的错误线索（Python `_check_logs`）。
//!
//! 这里返回的内容只经过基本遮盖，输出前还要用 [`super::mask::Secrets`] 再处理一遍。每个文件只读末尾 256 KiB、最多
//! 120 行；不跟随符号链接，也不读普通文件以外的内容。

use std::collections::BTreeSet;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use jiff::ToSpan as _;
use jiff::civil::DateTime;
use mp_config::py_strip;
use mp_log::{LogDirectory, LogPath, MAIN_LOG_FILE};
use regex::{NoExpand, Regex};
use serde_json::json;

use super::mask::mask_text;
use super::report::Finding;

const LOOKBACK_HOURS: i64 = 24;
const MAX_LINES: usize = 120;
const MAX_BYTES: u64 = 256 * 1024;
/// 每个文件每类最多保留的错误行，也是详情里最多列出的条数。
const MAX_MATCHES: usize = 12;
const MAX_PLUGIN_LOGS: usize = 20;
/// 遍历插件日志目录时最多查看的条目。
const MAX_ENTRIES: usize = 10_000;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("固定正则")
}

static TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\d{4}-\d{2}-\d{2}\s\d{2}:\d{2}:\d{2}"));

fn is_error(line: &str) -> bool {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"(?i)\btraceback\b|\b(?:error|critical|exception)\b|加载插件.+出错|数据库更新失败")
    });
    ERROR.is_match(line)
}

fn is_plugin_error(line: &str) -> bool {
    static PLUGIN: LazyLock<Regex> =
        LazyLock::new(|| regex(r"(?i:(?:^|\s-\s)plugin\.py\s+-\s)|插件.+(?:出错|失败|异常|错误)"));
    PLUGIN.is_match(line)
}

/// 日志行开头的本地时间。
fn timestamp(line: &str) -> Option<DateTime> {
    let head: String = line.chars().take(96).collect();
    let found = TIMESTAMP.find(&head)?;
    // 日期与时间之间可以是任意一个空白字符。
    let digits: String = found
        .as_str()
        .chars()
        .map(|c| if c.is_whitespace() { 'T' } else { c })
        .collect();
    // 闰秒写法在 Python 里是非法日期。
    (!digits.ends_with("60")).then(|| digits.parse().ok())?
}

/// 时间窗内的记录及其续行；没有任何时间时原样返回。
#[must_use]
pub fn recent_lines(lines: Vec<String>, now: DateTime) -> Vec<String> {
    let times: Vec<Option<DateTime>> = lines.iter().map(|line| timestamp(line)).collect();
    if times.iter().all(Option::is_none) {
        return lines;
    }
    let cutoff = now
        .checked_sub(LOOKBACK_HOURS.hours())
        .unwrap_or(DateTime::MIN);
    let mut include = false;
    let mut recent = Vec::new();
    for (line, time) in lines.into_iter().zip(times) {
        if let Some(time) = time {
            include = time >= cutoff;
        }
        if include {
            recent.push(line);
        }
    }
    recent
}

fn last(mut items: Vec<String>) -> Vec<String> {
    items.drain(..items.len().saturating_sub(MAX_MATCHES));
    items
}

/// 主日志与启动日志里的错误行：核心与插件各一组。插件记录的续行（堆栈）也算插件的。
#[must_use]
pub fn partition(lines: &[String], plugins: &BTreeSet<String>) -> [Vec<String>; 2] {
    static RECORD: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"【(?:DEBUG|INFO|WARNING|ERROR|CRITICAL)】|(?:DEBUG|INFO|WARNING|ERROR|CRITICAL):")
    });
    static LOGGER: LazyLock<Regex> = LazyLock::new(|| regex(r"\[([^\]]+)\]"));
    let (mut core, mut plugin) = (Vec::new(), Vec::new());
    let mut within_plugin = false;
    for line in lines {
        if RECORD.is_match(line) {
            let logger = LOGGER.captures(line).map(|found| found[1].to_owned());
            let logger = logger.map(|name| py_strip(&name).to_lowercase());
            within_plugin =
                logger.is_some_and(|name| plugins.contains(&name)) || is_plugin_error(line);
        }
        if !is_error(line) {
            continue;
        }
        if within_plugin || is_plugin_error(line) {
            plugin.push(line.clone());
        } else {
            core.push(line.clone());
        }
    }
    [last(core), last(plugin)]
}

/// 同一错误在主日志、启动日志与插件日志里的共同部分。
fn fingerprint(line: &str) -> String {
    static LEVEL: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"(?i)^(?:【(?:ERROR|CRITICAL|WARNING)】|(?:ERROR|CRITICAL|WARNING):)\s*")
    });
    let text = TIMESTAMP.replace_all(py_strip(line), NoExpand("<time>"));
    let text = text
        .rsplit_once(" - ")
        .map_or(&*text, |(_, message)| message);
    let text = LEVEL.replace(text, "");
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// 一条错误线索：所在文件与内容。
pub type Entry = (PathBuf, String);

/// 合并重复的错误，返回详情行与来源文件。
#[must_use]
pub fn aggregate(entries: &[Entry]) -> (Vec<String>, Vec<String>) {
    let mut unique: Vec<(String, &str, Vec<String>)> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for (path, line) in entries {
        let shown = path.display().to_string();
        if !files.contains(&shown) {
            files.push(shown);
        }
        let key = fingerprint(line);
        let at = unique
            .iter()
            .position(|(known, ..)| *known == key)
            .unwrap_or_else(|| {
                unique.push((key, line, Vec::new()));
                unique.len() - 1
            });
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let sources = &mut unique[at].2;
        if !sources.iter().any(|source| *source == name) {
            sources.push(name.into_owned());
        }
    }
    let skip = unique.len().saturating_sub(MAX_MATCHES);
    let details = unique[skip..]
        .iter()
        .map(|(_, line, sources)| format!("[{}] {line}", sources.join(", ")))
        .collect();
    (details, files)
}

/// 日志末尾的若干行，已遮盖凭据；文件不存在、不是普通文件或经符号链接到达时为 `None`。
fn tail(directory: &LogDirectory, path: &LogPath) -> Option<Vec<String>> {
    let mut file = directory.open(path).ok()??;
    let start = file.metadata().ok()?.len().saturating_sub(MAX_BYTES);
    let mut raw = Vec::new();
    let read = file
        .seek(SeekFrom::Start(start))
        .and_then(|_| file.take(MAX_BYTES).read_to_end(&mut raw));
    if read.is_err() {
        return Some(Vec::new());
    }
    let text = String::from_utf8_lossy(&raw);
    let lines = mp_core::pystr::splitlines(&text);
    let skip = lines.len().saturating_sub(MAX_LINES);
    Some(lines[skip..].iter().map(|line| mask_text(line)).collect())
}

/// `plugins` 目录下全部 `*.log` 的相对路径，已排序；不进入符号链接目录。
fn plugin_logs(root: &Path) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = vec![vec!["plugins".to_owned()]];
    let mut seen = 0;
    while let Some(parent) = pending.pop() {
        let directory = root.join(parent.join("/"));
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let mut path = parent.clone();
            path.push(name);
            if path
                .last()
                .is_some_and(|name| name.strip_suffix(".log").is_some())
            {
                found.push(path.clone());
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            }
        }
    }
    found.sort();
    found
}

/// 扫描 `root` 下的日志。
#[must_use]
pub fn check(root: &Path, now: DateTime) -> Vec<Finding> {
    let directory = LogDirectory::new(root);
    let plugins = plugin_logs(root);
    let names: BTreeSet<String> = plugins
        .iter()
        .filter_map(|path| {
            Some(
                Path::new(path.last()?)
                    .file_stem()?
                    .to_str()?
                    .to_lowercase(),
            )
        })
        .collect();
    let main = [
        MAIN_LOG_FILE,
        "moviepilot.stdout.log",
        "moviepilot.frontend.stdout.log",
    ]
    .map(|name| vec![name.to_owned()]);
    let mut found = false;
    let (mut core, mut plugin): (Vec<Entry>, Vec<Entry>) = (Vec::new(), Vec::new());
    for segments in main.iter().chain(plugins.iter().take(MAX_PLUGIN_LOGS)) {
        let relative = segments.join("/");
        let Some(lines) = LogPath::parse(&relative).and_then(|path| tail(&directory, &path)) else {
            continue;
        };
        found = true;
        let lines = recent_lines(lines, now);
        let [core_lines, plugin_lines] = if segments.len() > 1 {
            [
                Vec::new(),
                last(lines.into_iter().filter(|line| is_error(line)).collect()),
            ]
        } else {
            partition(&lines, &names)
        };
        let path = root.join(relative);
        core.extend(core_lines.into_iter().map(|line| (path.clone(), line)));
        plugin.extend(plugin_lines.into_iter().map(|line| (path.clone(), line)));
    }
    if !found {
        return vec![Finding::warn(
            "logs.none",
            "未找到运行日志",
            format!("{} 下没有可读取的 MoviePilot 日志。", root.display()),
            "如果服务尚未启动过可忽略；否则请确认 CONFIG_DIR 和日志目录权限。",
        )];
    }
    findings(root, &core, &plugin)
}

fn findings(root: &Path, core: &[Entry], plugin: &[Entry]) -> Vec<Finding> {
    let mut out = Vec::new();
    let core_first = core.first().map(|(path, _)| path);
    for (entries, is_plugin) in [(core, false), (plugin, true)] {
        let Some((first, _)) = entries.first() else {
            continue;
        };
        let suffix = if is_plugin && Some(first) == core_first {
            "plugin_errors"
        } else {
            "recent_errors"
        };
        let (details, files) = aggregate(entries);
        let stem = first.file_stem().unwrap_or_default().to_string_lossy();
        let (title, recommendation) = if is_plugin {
            (
                "最近日志存在插件异常",
                "本版本不运行插件；这些通常是 Python 版留下的日志，可以忽略。",
            )
        } else {
            (
                "最近日志存在错误线索",
                "结合前后的启动日志定位异常；必要时执行 `moviepilot doctor --json` 交给 Agent 或 Issue 流程。",
            )
        };
        let mut finding = Finding::warn(
            &format!("logs.{stem}.{suffix}"),
            title,
            details.join("\n"),
            recommendation,
        )
        .context(json!({
            "log_file": first.display().to_string(),
            "log_files": files,
            "matches": entries.len(),
            "unique_matches": details.len(),
            "component": if is_plugin { "plugin" } else { "core" },
            "lookback_hours": LOOKBACK_HOURS,
        }));
        finding.affects_report = !is_plugin;
        out.push(finding);
    }
    if core.is_empty() {
        let root = root.display();
        out.push(Finding::ok(
            "logs.recent",
            "最近日志未发现明显错误关键词",
            format!(
                "已扫描 {root} 下最近 {LOOKBACK_HOURS} 小时的主日志、启动日志和插件日志；插件扩展告警不参与核心健康状态。"
            ),
            "如果问题仍存在，请结合具体操作时间扩大日志范围排查。",
        ));
    }
    out
}
