#!/usr/bin/env python3
"""
从 Python 版导出站点数据刷新链契约（工单 #68）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_data_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/site_data \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

在一次性 PostgreSQL 库上执行真实的 ``SiteChain``：``refresh_userdata``、``refresh_userdatas`` 与站点更新事件的处理函数
``cache_site_userdata``、``cache_site_icon``、``clear_site_data``。记录返回值或异常、进度、``SiteRefreshed`` 事件、通知、
请求，以及结束后的 ``siteuserdata``、``siteicon`` 与系统配置键。站点、凭据、页面与接口响应都是合成的，不访问网络。
解析器本身的行为由 ``export_site_userdata_contract.py`` 覆盖。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import export_site_userdata_contract as userdata_contract  # noqa: E402

GENERATOR = "scripts/export_site_data_contract.py"
access_contract = userdata_contract.access_contract
site_contract = access_contract.site_contract
transfer = access_contract.transfer
html, reply, redirect = access_contract.html, access_contract.reply, access_contract.redirect
FAIL = {"fail": True}
API = "https://api.example.org/mp/"
BASE = "https://pt.example.org/"
PROFILE = {"id": 42, "username": "tester", "level": "Power", "registered_at": "2020-01-02 03:04:05", "uploaded": 2048,
           "downloaded": 1024, "ratio": 2, "bonus": 1.5, "seeding_count": 3, "seeding_size": 9, "unread_messages": 0}


def sunny(**overrides: Any) -> dict[str, Any]:
    """用一次请求就能取到全部资料的合成站点。"""
    return {"id": 1, "name": "合成站", "domain": BASE, "url": BASE, "schema": "SunnyPT", "apikey": "synthetic-key", "api_url": API,
            "ua": "UA/1", "public": False, "is_active": True, **overrides}


def pages(items: Any = (), unread: int | None = None, api: str = API, **profile: Any) -> dict[str, Any]:
    items = list(items)
    count = len(items) if unread is None else unread
    return {f"{api}profile": [reply({"code": 0, "data": {**PROFILE, "unread_messages": count, **profile}})],
            f"{api}messages?unread_only=true&page=1&page_size=100": [
                reply({"code": 0, "data": {"unread_count": count, "items": items}})]}


def mail(number: Any, **overrides: Any) -> dict[str, Any]:
    return {"id": number, "unread": True, "title": f"标题{number}", "content": "正文\n第二行", "created_at": "2020-01-02 03:04:05", **overrides}


def scenarios() -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []

    def case(kind: str, name: str, routes: dict[str, Any] | None = None, seed: Any = (), **options: Any) -> None:
        out.append({"name": f"{kind}：{name}", "kind": kind, "seed": list(seed), "routes": routes or {}, "stop_after": None,
                    "indexers": {}, **options})

    def rows(table: str, *items: dict[str, Any]) -> list[str]:
        return list(site_contract._rows_sql(table, list(items)))  # noqa: SLF001

    # 单站刷新
    case("refresh", "普通", pages(), site=sunny())
    case("refresh", "名称为空时用站点键", pages(), site=sunny(name=""))
    case("refresh", "没有域名时用地址", pages(), site=sunny(domain="", id=None))
    case("refresh", "域名只有主机", pages(), site=sunny(domain="www.example.net"))
    case("refresh", "没有解析器", site=sunny(schema="None"))
    case("refresh", "没有取到用户", {f"{API}profile": [reply({"code": 1, "msg": "密钥无效"})]}, site=sunny(public=True))
    day = "2026-12-01"
    case("refresh", "已有其他日期的记录", pages(), rows("siteuserdata", site_contract.userdata(1, "example.org", day, "01:02:03")), site=sunny())
    for name, items, unread in (
            ("一条", [mail(1)], None), ("多条", [mail(1), mail(2, title="<b>x</b>"), mail("a")], None), ("没有来源标识", [mail(None)], None),
            ("只有数量", [], 5)):
        case("refresh", f"未读消息：{name}", pages(items, unread), site=sunny())
    seen = ["INSERT INTO message (source, title) VALUES ('sunnypt-message:1', '已通知')"]
    case("refresh", "未读消息：已通知过的跳过", pages([mail(1), mail(2)]), seen, site=sunny())
    case("refresh", "未读消息：没有站点地址", pages([], 2), site=sunny(url=None, domain=BASE))
    for name, ratio, level in (
            ("低", 0.5, "User"), ("很低", 0.0004, "User"), ("四舍五入", 0.9996, "User"), ("等于一", 1, "User"), ("零", 0, "User"), ("负数", -0.5, "User"),
            ("贵宾", 0.5, "贵宾会员"), ("VIP", 0.5, "vip"), ("等级含 vi", 0.5, "Service"), ("没有等级", 0.5, "")):
        case("refresh", f"分享率：{name}", pages(ratio=ratio, level=level), site=sunny())
    case("refresh", "低分享率与未读消息", pages([mail(1)], ratio=0.25), site=sunny())
    case("refresh", "不读取消息", pages([], 2), site=sunny(), site_message=False)

    # 全部站点
    other, third = "https://api.example.net/mp/", "https://api.example.com/mp/"
    several = {"a": sunny(), "b": sunny(id=2, name="停用站", is_active=False),
               "c": sunny(id=3, name="第二站", domain="https://pt.example.net/", api_url=other),
               "d": sunny(id=4, name="", domain="https://pt.example.com/", api_url=third)}
    routes = {**pages(), **pages(api=other, ratio=0.5), **pages(api=third)}
    case("all", "多个站点", routes, indexers=several)
    case("all", "没有站点")
    case("all", "都没有取到用户", {}, indexers={"a": sunny(public=True)})
    case("all", "同名站点", routes, indexers={"a": sunny(), "c": {**several["c"], "name": "合成站"}})
    case("all", "开始前停止", routes, indexers=several, stop_after=0)
    case("all", "处理一个后停止", routes, indexers=several, stop_after=1)

    # 站点更新事件
    site_row = site_contract.site(1, "样例站", "example.org", BASE, cookie="uid=1", ua="Site-UA/1.0")
    known = {"example.org": sunny()}
    no_domain: list[Any] = [None, {}, {"domain": ""}, {"domain": None}, {"site_id": 1}]
    for index, event in enumerate(no_domain):
        case("userdata", f"没有域名 #{index}", event=event, indexers=known)
    case("userdata", "域名", pages(), event={"domain": "example.org"}, indexers=known)
    case("userdata", "完整地址", pages(), event={"domain": "https://www.example.org/x"}, indexers=known)
    case("userdata", "没有索引定义", event={"domain": "example.net"}, indexers=known)

    icon = html("图标内容")
    icon_page = lambda head: {BASE: [html(f"<html><head>{head}</head><body>x</body></html>")]}  # noqa: E731
    default = f"{BASE}favicon.ico"
    seed = rows("site", site_row)
    for index, event in enumerate(no_domain):
        case("icon", f"没有域名 #{index}", event=event, seed=seed, indexers=known)
    event = {"domain": "example.org"}

    def icons(name: str, routes: dict[str, Any], **options: Any) -> None:
        case("icon", name, routes, **{"seed": seed, "event": event, "indexers": known, **options})

    icons("没有维护的站点", {}, seed=[])
    icons("没有索引定义", {}, indexers={})
    icons("索引没有名称", {}, indexers={"example.org": sunny(name=None)})
    icons("索引没有域名", {}, indexers={"example.org": sunny(domain=None)})
    icons("默认地址", {**icon_page(""), default: [icon]})
    icons("事件为完整地址", {**icon_page(""), default: [icon]}, event={"domain": BASE})
    icons("没有 Cookie 与 UA", {**icon_page(""), default: [icon]}, seed=rows("site", {**site_row, "cookie": None, "ua": None}))
    for name, link, target in (
            ("相对地址", '<link rel="shortcut icon" href="static/a.png">', f"{BASE}static/a.png"),
            ("第一个声明", '<link rel="stylesheet" href="s.css"><link rel="icon" href="/1.ico"><link rel="icon" href="/2.ico">', f"{BASE}1.ico"),
            ("其他来源不带 Cookie", '<link rel="apple-touch-icon" href="//cdn.example.net/i.ico">', "https://cdn.example.net/i.ico"),
            ("大写不匹配", '<link rel="ICON" href="/1.ico">', default), ("地址为空", '<link rel="icon" href="">', BASE),
            ("没有地址", '<link rel="icon">', default)):
        routes = {**icon_page(link)}
        routes[target] = [*routes.get(target, []), icon]
        icons(name, routes)
    icons("声明在正文里", {BASE: [html('<html><head></head><body><link rel="icon" href="/1.ico"></body></html>')], default: [icon]})
    icons("纯文本页面", {BASE: [html("hello")], default: [icon]})
    icons("空页面", {BASE: [html("")], default: [icon]})
    icons("只有注释的页面", {BASE: [html("<!-- x -->")], default: [icon]})
    icons("页面没有响应", {BASE: [FAIL]})
    icons("页面 404", {BASE: [html("x", 404)]})
    icons("页面 500", {BASE: [html("x", 500)]})
    icons("页面重定向", {BASE: [redirect(f"{BASE}index.php")], f"{BASE}index.php": [html("x")], default: [icon]})
    icons("图标没有响应", {**icon_page(""), default: [FAIL]})
    icons("图标 404", {**icon_page(""), default: [html("x", 404)]})
    icons("图标为空", {**icon_page(""), default: [html("")]})
    saved = [*seed, *rows("siteicon", {"id": 1, "name": "旧", "domain": "example.org", "url": "https://old.example/i.ico", "base64": "data:image/ico;base64,eA=="})]
    icons("更新已有图标", {**icon_page(""), default: [icon]}, seed=saved)
    icons("失败时保留已有图标", {**icon_page(""), default: [FAIL]}, seed=saved)

    keys = ["site.example", "site.example.cookie", "site.examples.x", "site.exam", "site.other.x", "Site.example", "example", "xsite.example"]
    for index, value in enumerate([*no_domain, {"domain": "example.org"}, {"domain": "https://pt.example.org/"}, {"domain": "a.b.other.net"}, {"domain": "none.test"},
                                   {"domain": "localhost"}]):
        case("clear", f"#{index}", event=value, configs=keys)
    return out


def child_flows(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = access_contract.Runtime(payload_)
    from types import SimpleNamespace  # noqa: PLC0415

    from sqlalchemy import text  # noqa: PLC0415

    from app.chain import site as chain_site  # noqa: PLC0415
    from app.db.models.site import Site  # noqa: PLC0415

    site_contract._IMPORT[0] = Site.__table__.c.lst_mod_date.default.arg  # noqa: SLF001
    runtime.module.init_module()
    routes = userdata_contract._install_routes(runtime.http)  # noqa: SLF001
    state: dict[str, Any] = {}

    class Stop:
        @property
        def is_system_stopped(self) -> bool:
            state["checks"] += 1
            return state["stop_after"] is not None and state["checks"] > state["stop_after"]

    def execute(sql: str, **params: Any) -> list[Any]:
        with runtime.engine.begin() as conn:
            result = conn.execute(text(sql), params)
            return result.all() if result.returns_rows else []

    def config_keys() -> dict[str, Any]:
        return {row[0]: None for row in execute("SELECT key FROM systemconfig ORDER BY id")}

    chain_site.runtime_stop_state = Stop()  # type: ignore[assignment]
    chain_site.get_configured_system_config = lambda: SimpleNamespace(  # type: ignore[assignment]
        get=config_keys, delete=lambda key: execute("DELETE FROM systemconfig WHERE key = :k", k=key))

    def post_message(_self: Any, message: Any) -> None:
        state["messages"].append({"type": message.mtype.value, "title": message.title, "text": message.text, "link": message.link,
                                  "source": message.source})

    chain = type("DataChain", (runtime.site_chain,), {
        "eventmanager": SimpleNamespace(send_event=lambda event, data: state["events"].append({"event": event.value, "data": data})),
        "messageoper": SimpleNamespace(
            exists_by_source=lambda source: bool(execute("SELECT id FROM message WHERE source = :s LIMIT 1", s=source))),
        "post_message": post_message})()

    def progress(value: float | None = None, text: str | None = None, data: Any = None) -> None:
        state["progress"].append({"value": None if value is None else float(value), "text": text, "data": data})

    def plain(data: Any) -> Any:
        return data and {**data.model_dump(mode="json"), "updated_day": userdata_contract.TODAY}

    out = []
    for scenario in scenarios():
        execute("TRUNCATE message, systemconfig RESTART IDENTITY")
        runtime.reset(scenario)
        for key in scenario.get("configs", []):
            execute("INSERT INTO systemconfig (key, value) VALUES (:k, '1')", k=key)
        routes.clear()
        routes.update({url: list(replies) for url, replies in scenario["routes"].items()})
        runtime.settings.SITE_MESSAGE = scenario.get("site_message", True)
        runtime.sites.indexers, runtime.sites.indexer_list = scenario["indexers"], list(scenario["indexers"].values())
        state.update(checks=0, stop_after=scenario["stop_after"], events=[], messages=[], progress=[])
        kind, event = scenario["kind"], SimpleNamespace(event_data=scenario.get("event"))
        calls = {"refresh": lambda: plain(chain.refresh_userdata(scenario["site"])),  # noqa: B023
                 "all": lambda: (lambda r: r if r is None else {k: plain(v) for k, v in r.items()})(chain.refresh_userdatas(progress)),
                 "userdata": lambda: chain.cache_site_userdata(event),  # noqa: B023
                 "icon": lambda: chain.cache_site_icon(event),  # noqa: B023
                 "clear": lambda: chain.clear_site_data(event)}  # noqa: B023
        try:
            result: Any = {"value": calls[kind]()}
        except Exception as err:  # noqa: BLE001
            result = {"error": type(err).__name__, "message": str(err)}
        tables = site_contract._tables(runtime.engine)  # noqa: SLF001
        for row in tables["siteuserdata"]:
            if row["updated_day"] != "2026-12-01":
                row["updated_day"], row["updated_time"] = userdata_contract.TODAY, "<时间>"
        out.append({**scenario, "result": result, **{k: state[k] for k in ("progress", "messages", "events")},
                    "requests": runtime.http.requests, "userdata": tables["siteuserdata"], "icons": tables["siteicon"],
                    "remaining": list(config_keys())})
    runtime.engine.dispose()
    return {"scenarios": out, "site_user_agent": access_contract.SITE_UA, "user_agent": runtime.settings.USER_AGENT,
            "normal_user_agent": runtime.settings.NORMAL_USER_AGENT, "proxy": access_contract.PROXY, "timezone": transfer.TIMEZONE}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t68d")
    parser.add_argument("--child", choices=["flows"])
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = child_flows(payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
        "flows", python_repo, {"db_url": url}, env))
    items = len(data["scenarios"])
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
    (output / "flows.json").write_text(json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"flows：{items} 项")
    return 0


if __name__ == "__main__":
    sys.exit(main())
