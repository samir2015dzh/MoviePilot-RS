//! 数据页：今日概要，以及签到、登录两张按站点与日期排列的状态表。

use indexmap::IndexMap;
use jiff::civil::Date;
use serde_json::{Map, Value, json};

use super::config::{contains, key};
use super::history::{self, Action, Today};

/// 状态表里显示最近几天。
const SHOWN: usize = 7;

const STYLE: &str = "\
.autosignin-page{display:flex;flex-direction:column;gap:12px}\
.autosignin-summary{display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:8px}\
.autosignin-stat{min-width:0;padding:10px 12px}\
.autosignin-stat__head{display:flex;align-items:center;gap:6px;font-size:.75rem;opacity:.75}\
.autosignin-stat__value{margin-top:8px;font-size:1.25rem;font-weight:700;line-height:1}\
.autosignin-stat__meta{margin-top:4px;font-size:.72rem;opacity:.6}\
.autosignin-section-head{display:flex;align-items:center;gap:8px;margin-bottom:6px}\
.autosignin-section-title{font-weight:700}\
.autosignin-table-wrap{overflow-x:auto;border:1px solid rgba(var(--v-theme-on-surface),.1);border-radius:8px}\
.autosignin-table{min-width:600px;background:transparent}\
.autosignin-site-name{max-width:160px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-weight:600}\
.autosignin-site-meta{font-size:.68rem;opacity:.6}\
.autosignin-status-cell{width:180px}\
.autosignin-dot-cell{width:40px;text-align:center}\
.autosignin-dot{width:22px;height:22px;display:inline-flex;align-items:center;justify-content:center;\
border-radius:50%;background:rgba(var(--v-theme-on-surface),.12)}\
.autosignin-dot--success{color:rgb(var(--v-theme-success));background:rgba(var(--v-theme-success),.2)}\
.autosignin-dot--warning{color:rgb(var(--v-theme-warning));background:rgba(var(--v-theme-warning),.25)}\
.autosignin-dot--error{color:rgb(var(--v-theme-error));background:rgba(var(--v-theme-error),.22)}";

/// 状态的四个级别；数字是排序的权重，要处理的排在前面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Error = 0,
    Warning = 1,
    None = 2,
    Success = 3,
}

struct Meta {
    level: Level,
    color: &'static str,
    icon: &'static str,
    label: String,
}

/// 状态文字对应的级别、颜色与图标。
fn meta(status: &str) -> Meta {
    let status = mp_config::py_strip(status);
    let any = |words: &[&str]| words.iter().any(|word| status.contains(word));
    let (level, color, icon) = if any(&["失效"]) {
        (Level::Error, "error", "mdi-cookie-off")
    } else if any(&["失败", "错误", "未成功", "未签到", "未簽到"]) {
        (Level::Error, "error", "mdi-alert-circle")
    } else if any(&["重试", "未确认", "未执行签到", "仿真签到成功"]) {
        (Level::Warning, "warning", "mdi-refresh")
    } else if any(&["成功", "已签到"]) {
        (Level::Success, "success", "mdi-check-circle")
    } else if status.is_empty() {
        (Level::None, "grey", "mdi-minus-circle-outline")
    } else {
        (Level::None, "grey", "mdi-help-circle-outline")
    };
    let label = if status.is_empty() {
        "未记录"
    } else {
        status
    };
    Meta {
        level,
        color,
        icon,
        label: label.to_owned(),
    }
}

/// 站点标识到名称。
#[derive(Default)]
pub(super) struct Names(IndexMap<String, String>);

impl Names {
    /// 后加的覆盖先加的。
    pub(super) fn add(&mut self, sites: impl IntoIterator<Item = (Value, String)>) {
        let sites = sites
            .into_iter()
            .filter(|(id, name)| !id.is_null() && !name.is_empty());
        self.0.extend(sites.map(|(id, name)| (key(&id), name)));
    }

    /// 显示的名称，同名的站点带上标识；查不到时为空。
    fn show(&self, id: &Value) -> Option<String> {
        let id = key(id);
        let name = self.0.get(&id)?;
        let same = self.0.values().filter(|other| *other == name).count();
        Some(if same > 1 {
            format!("{name}（{id}）")
        } else {
            name.clone()
        })
    }
}

/// 一条记录。
#[derive(Clone)]
struct Record {
    site: String,
    status: String,
    day: Date,
}

/// 站点名称到它的记录，一天一条。
type Table = IndexMap<String, Vec<Record>>;

fn text<'a>(record: &'a Value, key: &str) -> &'a str {
    record[key].as_str().unwrap_or_default()
}

/// 数据页的内容。
pub(super) struct Page<'a> {
    pub(super) today: Date,
    pub(super) names: Names,
    /// 全部插件数据。
    pub(super) data: &'a IndexMap<String, Value>,
    /// 已选的签到站点与登录站点，“全部”已经展开。
    pub(super) sign_sites: Vec<Value>,
    pub(super) login_sites: Vec<Value>,
}

impl Page<'_> {
    pub(super) fn render(&self) -> Vec<Value> {
        let (signs, logins) = self.records();
        let selected = !self.sign_sites.is_empty() || !self.login_sites.is_empty();
        if signs.is_empty() && logins.is_empty() && !selected {
            return vec![json!({"component": "VAlert", "props": {
                "type": "info",
                "text": "暂无签到数据",
                "variant": "tonal",
                "class": "mt-4",
                "prepend-icon": "mdi-information",
            }})];
        }
        let signs = self.table(signs, &self.sign_sites);
        let logins = self.table(logins, &self.login_sites);
        vec![
            json!({"component": "style", "text": STYLE}),
            json!({"component": "div", "props": {"class": "autosignin-page"}, "content": [
                self.summary(&signs, &logins),
                self.section("签到", "mdi-calendar-check", signs),
                self.section("登录", "mdi-login-variant", logins),
            ]}),
        ]
    }

    /// 保留期内的签到记录与登录记录，从今天往前。
    fn records(&self) -> (Vec<Record>, Vec<Record>) {
        let (mut signs, mut logins) = (Vec::new(), Vec::new());
        for day in history::days(self.today, history::DAYS) {
            let details = self
                .data
                .get(&history::label(day))
                .and_then(Value::as_array);
            for detail in details
                .into_iter()
                .flatten()
                .filter(|detail| detail.is_object())
            {
                self.detail(detail, day, &mut signs, &mut logins);
            }
            for action in [Action::Sign, Action::Login] {
                self.executed(action, day, &mut signs, &mut logins);
            }
        }
        (signs, logins)
    }

    /// 一条明细。
    fn detail(&self, detail: &Value, day: Date, signs: &mut Vec<Record>, logins: &mut Vec<Record>) {
        let (kind, mut status) = (text(detail, "type"), text(detail, "status").to_owned());
        let named = self.names.show(&detail["site_id"]);
        let site = named.unwrap_or_else(|| match text(detail, "site") {
            "" => "未知站点".to_owned(),
            site => site.to_owned(),
        });
        let login = kind == "登录" || (kind.is_empty() && status.contains("登录"));
        // 旧版的签到成功没有核对过站点的应答。
        if kind.is_empty() && !login && meta(&status).level == Level::Success {
            status.push_str("（历史结果未确认）");
        }
        let record = Record { site, status, day };
        if login {
            logins.push(record);
            return;
        }
        if crate::web::truthy(&detail["logged_in"]) {
            logins.push(Record {
                status: "登录成功".to_owned(),
                ..record.clone()
            });
        }
        signs.push(record);
    }

    /// 一天的执行记录：有结果的显示结果；没有结果、明细里也没有的，显示未确认。
    fn executed(
        &self,
        action: Action,
        day: Date,
        signs: &mut Vec<Record>,
        logins: &mut Vec<Record>,
    ) {
        let name = action.name();
        let Some(saved) = self.data.get(&format!("{name}-{day}")) else {
            return;
        };
        let today = Today::parse(saved);
        for id in &today.executed {
            let Some(site) = self.names.show(id) else {
                continue;
            };
            let known = if action == Action::Sign {
                &*signs
            } else {
                &*logins
            };
            let status = if let Some(result) = today.results.get(&key(id)) {
                let mut status = match text(result, "message") {
                    "" => format!("{name}结果未确认"),
                    message => message.to_owned(),
                };
                if action == Action::Sign {
                    let (success, logged_in) =
                        (result["success"] == true, result["logged_in"] == true);
                    if !success && !logged_in && meta(&status).level == Level::Success {
                        status = format!("签到失败：{status}");
                    }
                    if success && status.contains("登录成功") {
                        status.push_str("（未执行签到）");
                    }
                    if logged_in {
                        logins.push(Record {
                            site: site.clone(),
                            status: "登录成功".to_owned(),
                            day,
                        });
                    }
                }
                status
            } else if known
                .iter()
                .any(|record| record.site == site && record.day == day)
            {
                continue;
            } else {
                let again = contains(&today.retry, id);
                match (action, again) {
                    (Action::Sign, true) => "需要重试".to_owned(),
                    (Action::Login, true) => "登录需要重试".to_owned(),
                    (_, false) => format!("{name}结果未确认"),
                }
            };
            let records = if action == Action::Sign {
                &mut *signs
            } else {
                &mut *logins
            };
            records.push(Record { site, status, day });
        }
    }

    /// 按站点分组，一天只留最后一条；选中而没有记录的站点也列出来。
    fn table(&self, records: Vec<Record>, selected: &[Value]) -> Table {
        let mut latest: IndexMap<(String, Date), Record> = IndexMap::new();
        for record in records {
            latest.insert((record.site.clone(), record.day), record);
        }
        let mut table = Table::new();
        for ((site, _), record) in latest {
            table.entry(site).or_default().push(record);
        }
        for site in selected.iter().filter_map(|id| self.names.show(id)) {
            table.entry(site).or_default();
        }
        table
    }

    fn summary(&self, signs: &Table, logins: &Table) -> Value {
        let count = |table: &Table, level: Level| {
            let rows = table.values().map(|records| on(records, self.today));
            rows.filter(|status| meta(status).level == level).count()
        };
        let counts = |table: &Table| {
            [Level::Success, Level::Error, Level::Warning].map(|level| count(table, level))
        };
        let ([signed, failed, unsure], [logged_in, lost, doubt]) = (counts(signs), counts(logins));
        // 认不出的状态有记录，不算“未记录”。
        let missing = |table: &Table| {
            let rows = table.values();
            rows.filter(|records| records.iter().all(|record| record.day != self.today))
                .count()
        };
        let sign_color = if signs.is_empty() {
            "info"
        } else if failed > 0 {
            "error"
        } else if unsure + missing(signs) > 0 {
            "warning"
        } else {
            "success"
        };
        let login_color = if !logins.is_empty() && lost + doubt == 0 {
            "success"
        } else {
            "info"
        };
        let unfinished = format!("失败 {failed} · 未确认 {unsure}");
        json!({"component": "div", "props": {"class": "autosignin-summary"}, "content": [
            stat("今日签到", &format!("{signed}/{}", signs.len()),
                &format!("{unfinished} · 未记录 {}", missing(signs)), sign_color, "mdi-calendar-check"),
            stat("签到未完成", &(failed + unsure).to_string(), &unfinished,
                if failed > 0 { "error" } else { "warning" }, "mdi-alert-circle-outline"),
            stat("今日登录", &format!("{logged_in}/{}", logins.len()),
                &format!("异常 {} · 未记录 {}", lost + doubt, missing(logins)), login_color, "mdi-login-variant"),
            stat("历史范围", &format!("{}天", history::DAYS), "矩阵显示最近7天", "info", "mdi-history"),
        ]})
    }

    fn section(&self, name: &str, icon: &str, table: Table) -> Value {
        json!({"component": "div", "props": {"class": "autosignin-section"}, "content": [
            {"component": "div", "props": {"class": "autosignin-section-head"}, "content": [
                {"component": "VIcon", "props": {"size": "small", "color": "primary"}, "text": icon},
                {"component": "span", "props": {"class": "autosignin-section-title"}, "text": format!("{name}状态")},
                {"component": "VSpacer"},
                {"component": "VChip", "props": {"size": "x-small", "variant": "tonal", "color": "primary"},
                 "text": format!("{} 个站点", table.len())},
            ]},
            self.matrix(name, table),
        ]})
    }

    fn matrix(&self, name: &str, table: Table) -> Value {
        if table.is_empty() {
            return json!({"component": "VAlert", "props": {
                "type": "info",
                "text": format!("暂无{name}数据"),
                "variant": "tonal",
                "density": "compact",
                "prepend-icon": "mdi-information",
            }});
        }
        let mut days = history::days(self.today, history::DAYS);
        days.truncate(SHOWN);
        let mut head = vec![
            json!({"component": "th", "props": {"class": "text-start"}, "text": "站点"}),
            json!({"component": "th", "props": {"class": "text-start autosignin-status-cell"}, "text": "今日"}),
        ];
        head.extend(days.iter().map(|day| {
            let day = format!("{}/{}", day.month(), day.day());
            json!({"component": "th", "props": {"class": "text-center"}, "text": day})
        }));
        let mut sites: Vec<(String, Vec<Record>)> = table.into_iter().collect();
        // 今天有问题的排在前面，其次是最近有记录的。
        sites.sort_by_cached_key(|(site, records)| {
            let last = records.iter().map(|record| record.day).max();
            let level = meta(on(records, self.today)).level as u8;
            (level, std::cmp::Reverse(last), site.clone())
        });
        let rows: Vec<Value> = sites
            .iter()
            .map(|(site, records)| self.row(site, records, &days))
            .collect();
        json!({"component": "div", "props": {"class": "autosignin-table-wrap"}, "content": [
            {"component": "VTable", "props": {"hover": true, "density": "compact", "class": "autosignin-table"}, "content": [
                {"component": "thead", "content": [{"component": "tr", "content": head}]},
                {"component": "tbody", "content": rows},
            ]},
        ]})
    }

    fn row(&self, site: &str, records: &[Record], days: &[Date]) -> Value {
        let count = match records.len() {
            0 => "暂无记录".to_owned(),
            count => format!("{count} 条记录"),
        };
        let today = meta(on(records, self.today));
        let mut cells = vec![
            json!({"component": "td", "content": [
                {"component": "div", "props": {"class": "autosignin-site-name", "title": site}, "text": site},
                {"component": "div", "props": {"class": "autosignin-site-meta"}, "text": count},
            ]}),
            json!({"component": "td", "props": {"class": "autosignin-status-cell"}, "content": [
                {"component": "VChip", "props": {
                    "size": "x-small", "variant": "tonal", "color": today.color, "prepend-icon": today.icon,
                }, "text": today.label},
            ]}),
        ];
        cells.extend(days.iter().map(|day| dot(&meta(on(records, *day)), *day)));
        json!({"component": "tr", "content": cells})
    }
}

/// 某一天的状态文字，没有记录时为空。
fn on(records: &[Record], day: Date) -> &str {
    let record = records.iter().find(|record| record.day == day);
    record.map_or("", |record| &record.status)
}

fn dot(meta: &Meta, day: Date) -> Value {
    let level = match meta.level {
        Level::Error => "error",
        Level::Warning => "warning",
        Level::None => "none",
        Level::Success => "success",
    };
    json!({"component": "td", "props": {"class": "autosignin-dot-cell"}, "content": [
        {"component": "span", "props": {
            "class": format!("autosignin-dot autosignin-dot--{level}"),
            "title": format!("{} {}", history::label(day), meta.label),
        }, "content": [{"component": "VIcon", "props": {"size": "x-small"}, "text": meta.icon}]},
    ]})
}

fn stat(label: &str, value: &str, meta: &str, color: &str, icon: &str) -> Value {
    json!({"component": "div", "props": {
        "class": "autosignin-stat app-card-shell app-card-colorful",
        "style": format!("--app-card-accent-rgb: var(--v-theme-{color});"),
    }, "content": [
        {"component": "div", "props": {"class": "autosignin-stat__head"}, "content": [
            {"component": "VIcon", "props": {"size": "x-small", "color": color}, "text": icon},
            {"component": "span", "text": label},
        ]},
        {"component": "div", "props": {"class": format!("autosignin-stat__value text-{color}")}, "text": value},
        {"component": "div", "props": {"class": "autosignin-stat__meta"}, "text": meta},
    ]})
}

/// 配置表单；`sites` 是可选的站点。
pub(super) fn form(sites: &[(Value, String)]) -> mp_plugin::Form {
    let column = |width: u8, component: &str, props: Value| {
        json!({"component": "VCol", "props": {"cols": 12, "md": width}, "content": [
            {"component": component, "props": props}
        ]})
    };
    let switch =
        |model: &str, label: &str| column(3, "VSwitch", json!({"model": model, "label": label}));
    let mut items = vec![json!({"title": "全部", "value": super::config::ALL})];
    items.extend(
        sites
            .iter()
            .map(|(id, name)| json!({"title": name, "value": id})),
    );
    let wide = |component: &str, props: Value| {
        json!({"component": "VRow", "content": [
            {"component": "VCol", "props": {"cols": 12}, "content": [{"component": component, "props": props}]}
        ]})
    };
    let select = |model: &str, label: &str| {
        wide(
            "VSelect",
            json!({
                "chips": true, "multiple": true, "model": model, "label": label, "items": items,
                "hint": "选择全部后自动包含后续新增站点", "persistent-hint": true,
            }),
        )
    };
    let alert = |kind: &str, text: &str| {
        wide(
            "VAlert",
            json!({"type": kind, "variant": "tonal", "text": text}),
        )
    };
    let conf = json!({"component": "VForm", "content": [
        {"component": "VRow", "content": [
            switch("enabled", "启用插件"),
            switch("notify", "发送通知"),
            column(3, "VSwitch", json!({
                "model": "rich_notify", "label": "优化消息通知样式",
                "hint": "支持的渠道使用富文本，关闭后恢复原有纯文本样式。", "persistent-hint": true,
            })),
            switch("onlyonce", "立即运行一次"),
            switch("clean", "清理本日缓存"),
        ]},
        {"component": "VRow", "content": [
            column(6, "VCronField", json!({
                "model": "cron", "label": "执行周期", "placeholder": "5位cron表达式，留空自动",
            })),
            column(6, "VTextField", json!({"model": "queue_cnt", "label": "队列数量"})),
            column(6, "VTextField", json!({
                "model": "retry_keyword", "label": "重试关键词", "placeholder": "支持正则表达式，命中才重签",
            })),
        ]},
        select("sign_sites", "签到站点"),
        select("login_sites", "登录站点"),
        alert("info", "执行周期支持：1、5位cron表达式；2、配置间隔（小时），如2.3/9-23（9-23点之间每隔2.3小时执行一次）；\
                      3、周期不填默认9-23点随机执行2次。每天首次全量执行，其余重试未确认登录或命中重试关键词的站点。\
                      已确认登录但签到未确认的站点会单独记录登录成功。"),
        alert("info", "站点的 Cookie 失效时只提示，不会自动登录：请用 CookieCloud 同步，或手动更新该站点的 Cookie。"),
        alert("warning", "不是所有的站点都会把程序自动登录/签到定义为用户活跃（比如馒头），提示签到/登录成功仍然存在掉号风险！\
                         请结合站点公告说明自行把握。"),
    ]});
    let model = json!({
        "enabled": false,
        "notify": true,
        "rich_notify": true,
        "cron": "",
        "auto_cf": 0,
        "onlyonce": false,
        "clean": false,
        "queue_cnt": 5,
        "sign_sites": [],
        "login_sites": [],
        "retry_keyword": "错误|失败",
    });
    let model = match model {
        Value::Object(model) => model,
        _ => Map::new(),
    };
    mp_plugin::Form {
        conf: vec![conf],
        model,
    }
}
