//! 刷新后的通知正文（原插件 `send_msg`）。

use crate::amount::{sum, traffic};
use crate::snapshot::{Flow, Site};
use crate::view::PRECISION_NOTE;

const LINE: &str = "————————————";

/// 通知正文与汇总的上传、下载。
pub struct Notice {
    pub text: String,
    pub upload: f64,
    pub download: f64,
}

/// 一个站点的上传、下载；`None` 表示不列出。
fn amounts(site: &Site, increment: bool) -> Option<[f64; 2]> {
    let now = Flow::BOTH.map(|flow| flow.of(&site.row));
    if !increment {
        return Some(now);
    }
    // 上一次的上传、下载都是 0，说明那次没有读到，相减得到的是累计值。
    let before = Flow::BOTH.map(|flow| site.previous.as_ref().map_or(0.0, |row| flow.of(row)));
    let known = before.iter().any(|value| value.abs() > 0.0);
    known.then(|| [0, 1].map(|index| f64::max(0.0, now[index] - before[index])))
}

/// 生成正文；没有可说的站点时为 `None`。`increment` 时写增量，否则写累计值；`today` 之外的读数标出日期。
pub fn compose(sites: &[Site], increment: bool, today: &str) -> Option<Notice> {
    let mut listed: Vec<(&Site, [f64; 2])> = sites
        .iter()
        .filter_map(|site| Some((site, amounts(site, increment)?)))
        .filter(|(site, amounts)| {
            amounts.iter().any(|value| *value > 0.0)
                || Flow::BOTH.iter().any(|flow| site.approximate(*flow))
        })
        .collect();
    if listed.is_empty() {
        return None;
    }
    let approximate = Flow::BOTH.map(|flow| listed.iter().any(|(site, _)| site.approximate(flow)));
    let [upload, download] =
        [0, 1].map(|index| sum(listed.iter().map(|(_, amounts)| amounts[index])).unwrap_or(0.0));
    // 按上传量从大到小，相同时原插件把后面的排在前面。
    listed.reverse();
    listed.sort_by(|(_, a), (_, b)| b[0].total_cmp(&a[0]));

    let traffic = |bytes, approximate| traffic(Some(bytes), approximate, increment);
    let mut parts = vec![format!(
        "【汇总】\n总上传：{}\n总下载：{}\n{LINE}",
        traffic(upload, approximate[0]),
        traffic(download, approximate[1])
    )];
    for (site, [upload, download]) in listed {
        let day = match site.day() {
            day if day == today => String::new(),
            day => format!("（{day}）"),
        };
        parts.push(format!(
            "【{}】{day}\n上传量：{}\n下载量：{}\n{LINE}",
            site.name(),
            traffic(upload, site.approximate(Flow::Upload)),
            traffic(download, site.approximate(Flow::Download))
        ));
    }
    if approximate.contains(&true) {
        parts.push(PRECISION_NOTE.to_owned());
    }
    Some(Notice {
        text: parts.join("\n"),
        upload,
        download,
    })
}
