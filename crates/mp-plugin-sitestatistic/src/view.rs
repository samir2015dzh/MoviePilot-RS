//! 表单、数据页与仪表盘的组件树，和原插件同形；站点名称等只作为文字放进 `text` 与图表的 `labels`。

use mp_plugin::Form;
use serde_json::{Map, Value, json};

use crate::amount::{bonus, chart_total, count, gigabytes, mark, size, sum, traffic};
use crate::snapshot::{Flow, Site, Snapshot};

pub const PRECISION_NOTE: &str = "≈ 表示两期读数疑似经过 PB 舍入，显示步长约 1.02T；\
     两期差值的误差可达一个步长，读数未变不代表没有流量，无法据此还原真实单日增量。";

const HEADERS: [&str; 10] = [
    "站点",
    "数据日期",
    "用户名",
    "用户等级",
    "上传量",
    "下载量",
    "分享率",
    "魔力值",
    "做种数",
    "做种体积",
];

/// 设置页的表单与默认值。
pub fn form() -> Form {
    let column = |md: i64, control: Value| json!({"component": "VCol", "props": {"cols": 12, "md": md}, "content": [control]});
    let switch = |model: &str, label: &str| {
        let props = json!({"model": model, "label": label});
        column(4, json!({"component": "VSwitch", "props": props}))
    };
    let select = |model: &str, label: &str, items: [(&str, &str); 3]| {
        let items = items.map(|(title, value)| json!({"title": title, "value": value}));
        let props = json!({"model": model, "label": label, "items": items});
        column(6, json!({"component": "VSelect", "props": props}))
    };
    let shown = [
        ("今日数据", "today"),
        ("汇总数据", "total"),
        ("所有数据", "all"),
    ];
    let sent = [
        ("不发送", ""),
        ("今日增量数据", "inc"),
        ("累计全量数据", "all"),
    ];
    Form {
        conf: vec![json!({"component": "VForm", "content": [
            {"component": "VRow", "content": [
                switch("enabled", "启用插件"),
                switch("onlyonce", "立即运行一次"),
            ]},
            {"component": "VRow", "content": [
                select("dashboard_type", "仪表板组件", shown),
                select("notify_type", "数据刷新时发送通知", sent),
            ]},
        ]})],
        model: Map::from_iter([
            ("enabled".to_owned(), json!(false)),
            ("onlyonce".to_owned(), json!(false)),
            ("dashboard_type".to_owned(), json!("today")),
        ]),
    }
}

/// 一个汇总数字的卡片。
fn card(icon: &str, label: &str, text: &str) -> Value {
    let avatar = json!({
        "component": "VAvatar",
        "props": {"rounded": true, "variant": "text", "class": "me-3"},
        "content": [{"component": "VImg", "props": {"src": format!("/plugin_icon/{icon}.png")}}],
    });
    let number = json!({"component": "div", "content": [
        {"component": "span", "props": {"class": "text-caption"}, "text": label},
        {"component": "div", "props": {"class": "d-flex align-center flex-wrap"}, "content": [
            {"component": "span", "props": {"class": "text-h6"}, "text": text},
        ]},
    ]});
    json!({
        "component": "VCol",
        "props": {"cols": 6, "md": 3},
        "content": [{
            "component": "VCard",
            "props": {"variant": "tonal"},
            "content": [{
                "component": "VCardText",
                "props": {"class": "d-flex align-center"},
                "content": [avatar, number],
            }],
        }],
    })
}

/// 四张汇总卡片。
fn totals(sites: &[Site]) -> Vec<Value> {
    // 与原插件相同，没有读数和读数为 0 的不参与求和：全都没有时显示整数 0。
    let total = |value: fn(&Site) -> Option<f64>| {
        sum(sites.iter().filter_map(value).filter(|value| *value != 0.0))
    };
    let flow = |flow: Flow, total: Option<f64>| {
        let approximate = sites.iter().any(|site| site.approximate(flow));
        traffic(total.or(Some(0.0)), approximate, false)
    };
    let upload = flow(Flow::Upload, total(|site| site.row.upload));
    let download = flow(Flow::Download, total(|site| site.row.download));
    let seeding = count(total(|site| site.row.seeding));
    let volume = size(total(|site| site.row.seeding_size).or(Some(0.0)));
    vec![
        card("upload", "总上传量", &upload),
        card("download", "总下载量", &download),
        card("seed", "总做种数", &seeding),
        card("database", "总做种体积", &volume),
    ]
}

/// 增量的饼图。
fn chart(snapshot: &Snapshot, flow: Flow) -> Value {
    let increments = snapshot
        .sites
        .iter()
        .filter_map(|site| Some((site, site.increment(flow)?)));
    let (labels, series): (Vec<_>, Vec<_>) = increments
        .map(|(site, bytes)| {
            let label = format!("{}{}", mark(site.approximate(flow)), site.name());
            (label, gigabytes(bytes))
        })
        .unzip();
    let approximate = snapshot.sites.iter().any(|site| site.approximate(flow));
    let title = format!(
        "{}增量（{}）共 {}{} GB",
        flow.label(),
        snapshot.day,
        mark(approximate),
        chart_total(&series)
    );
    json!({
        "component": "VCol",
        "props": {"cols": 12, "md": 6},
        "content": [{
            "component": "VApexChart",
            "props": {
                "height": 300,
                "options": {
                    "chart": {"type": "pie"},
                    "labels": labels,
                    "title": {"text": title},
                    "legend": {"show": true},
                    "plotOptions": {"pie": {"expandOnClick": false}},
                    "noData": {"text": "暂无数据"},
                },
                "series": series,
            },
        }],
    })
}

/// 近似值的说明，逐个列出涉及的站点；没有近似值时不显示。
fn precision(sites: &[Site]) -> Option<Value> {
    let mut lines = vec![json!({"component": "div", "text": PRECISION_NOTE})];
    for site in sites {
        for flow in Flow::BOTH {
            let Some(previous) = site.previous.as_ref().filter(|_| site.approximate(flow)) else {
                continue;
            };
            let text = format!(
                "{} {}（{} → {}）：{}",
                site.name(),
                flow.label(),
                previous.updated_day.as_deref().unwrap_or_default(),
                site.day(),
                traffic(Some(flow.of(&site.row) - flow.of(previous)), true, true)
            );
            lines.push(json!({"component": "div", "text": text}));
        }
    }
    (lines.len() > 1).then(|| {
        json!({
            "component": "VCol",
            "props": {"cols": 12},
            "content": [{
                "component": "VAlert",
                "props": {"type": "info", "variant": "tonal", "class": "text-break"},
                "content": lines,
            }],
        })
    })
}

/// 统计内容：`total` 只有汇总卡片，`today` 只有增量图，`all` 两样都有。
fn elements(snapshot: &Snapshot, kind: &str) -> Vec<Value> {
    let mut elements: Vec<Value> = precision(&snapshot.sites).into_iter().collect();
    if matches!(kind, "total" | "all") {
        elements.extend(totals(&snapshot.sites));
    }
    if matches!(kind, "today" | "all") {
        elements.extend(Flow::BOTH.map(|flow| chart(snapshot, flow)));
    }
    elements
}

/// 仪表盘。
pub fn dashboard(snapshot: &Snapshot, kind: &str) -> Vec<Value> {
    vec![json!({"component": "VRow", "content": elements(snapshot, kind)})]
}

/// 明细表的一行。
fn row(site: &Site) -> Value {
    let row = &site.row;
    let flow = |flow: Flow| json!(traffic(flow.raw(row), site.approximate(flow), false));
    let cells = [
        (
            json!(site.name()),
            "whitespace-nowrap break-keep text-high-emphasis",
        ),
        (json!(row.updated_day), ""),
        (json!(row.username), ""),
        (json!(row.user_level), ""),
        (flow(Flow::Upload), "text-success"),
        (flow(Flow::Download), "text-error"),
        (json!(row.ratio), ""),
        (json!(bonus(row.bonus)), ""),
        (json!(row.seeding), ""),
        (json!(size(row.seeding_size)), ""),
    ];
    let cells = cells.map(|(text, class)| {
        let mut cell = json!({"component": "td", "text": text});
        if !class.is_empty() {
            cell["props"] = json!({"class": class});
        }
        cell
    });
    json!({"component": "tr", "props": {"class": "text-sm"}, "content": cells})
}

/// 数据页：统计内容加各站点明细。
pub fn page(snapshot: &Snapshot) -> Vec<Value> {
    if snapshot.sites.is_empty() {
        let props = json!({"class": "text-center"});
        return vec![json!({"component": "div", "text": "暂无数据", "props": props})];
    }
    let headers = HEADERS.map(
        |text| json!({"component": "th", "props": {"class": "text-start ps-4"}, "text": text}),
    );
    let rows: Vec<Value> = snapshot.sites.iter().map(row).collect();
    let mut content = elements(snapshot, "all");
    content.push(json!({
        "component": "VCol",
        "props": {"cols": 12},
        "content": [{
            "component": "VTable",
            "props": {"hover": true},
            "content": [
                {"component": "thead", "content": headers},
                {"component": "tbody", "content": rows},
            ],
        }],
    }));
    vec![json!({"component": "VRow", "content": content})]
}
