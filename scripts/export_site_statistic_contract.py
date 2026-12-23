#!/usr/bin/env python3
"""
导出站点数据统计插件的契约（工单 #104）：原 SiteStatistic。

必须用 Python 仓的虚拟环境运行，只读各仓，不访问外网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_statistic_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/jxxghp/MoviePilot-Plugins \\
        --output-dir contracts/site_statistic --pg-url postgresql://postgres@127.0.0.1:55432/postgres

插件源码从参数给出的仓库读取，复制到一次性目录里由 Python 主仓真实的插件运行时加载，不写进本仓。站点与用户数据写在一次性
PostgreSQL 库里，由真实的仓储读出；插件看到的当前时刻是场景里写明的，与导出的日期无关。站点资源与刷新换成替身：
``refreshable`` 写明各域名刷新的结果，“立即运行一次”只记下调用次数。

输出 ``scenarios.json``：``plugin`` 是登记信息与表单；每个场景写明开始时的时刻、站点、读数、插件配置与数据，逐步执行后记录
页面、仪表盘、接口应答，以及发出的通知、插件数据、已保存的配置与全部刷新的次数。只有合成数据。
"""

from __future__ import annotations

import argparse
import atexit
import copy
import importlib.util
import itertools
import json
import os
import random
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_site_statistic_contract.py"
SCRIPTS = Path(__file__).resolve().parent
PLUGIN, SOURCE = "SiteStatistic", "plugins.v2/sitestatistic"

_spec = importlib.util.spec_from_file_location("export_plugin_contract", SCRIPTS / "export_plugin_contract.py")
framework = importlib.util.module_from_spec(_spec)  # type: ignore[arg-type]
sys.modules["export_plugin_contract"] = framework
_spec.loader.exec_module(framework)  # type: ignore[union-attr]
transfer = framework.transfer

# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
KB, MB, GB, TB, PB = (1024**power for power in range(1, 6))
STEP = PB / 1000
NUMBERS = itertools.count()
COLUMNS = ("domain", "name", "username", "userid", "user_level", "bonus", "upload", "download", "ratio", "seeding", "seeding_size", "err_msg", "updated_day",
           "updated_time")
PAGE, DASHBOARD, EVENT = {"kind": "page"}, {"kind": "dashboard"}, {"kind": "event", "site_id": "*"}


def site(key: str, name: str, *, active: bool = True) -> dict[str, Any]:
    return {"domain": f"{key}.example", "name": name, "active": active}


def row(key: str, name: str | None, day: str, upload: float | str | None, download: float | None, time: str | None = None, **rest: Any) -> dict[str, Any]:
    """一条读数；不写更新时间时各不相同，上传量相同的站点才有确定的次序。"""
    if time is None:
        number = next(NUMBERS)
        time = f"08:{10 + number // 60:02}:{number % 60:02}"
    return {"domain": f"{key}.example", "name": name, "username": f"user-{key}", "userid": "1", "user_level": "Power User", "bonus": 1234.56, "upload": upload,
            "download": download, "ratio": 2.5, "seeding": 12, "seeding_size": 3 * TB, "err_msg": "", "updated_day": f"2026-01-{day}", "updated_time": time, **rest}


def config(**changed: Any) -> dict[str, Any]:
    return {"kind": "config", "config": {**ON, **changed}}


def rows(*items: dict[str, Any]) -> dict[str, Any]:
    """换掉全部读数。"""
    return {"kind": "rows", "rows": list(items)}


def clock(now: str) -> dict[str, Any]:
    return {"kind": "clock", "now": now}


def api(user: str = "query", **query: str) -> dict[str, Any]:
    """``user``：密钥放在地址里（``query``）、两处都放（``both``）、只放在请求头（``header``）、写错（``wrong``）或不放（``none``）。"""
    return {"kind": "api", "user": user, "query": query}


ON = {"enabled": True, "onlyonce": False, "dashboard_type": "today", "notify_type": "inc"}
SHOWN = [PAGE, DASHBOARD, config(dashboard_type="total"), DASHBOARD, config(dashboard_type="all"), DASHBOARD]


def scene(name: str, sites: list[Any], readings: list[Any], *steps: dict[str, Any], now: str = "2026-01-05T09:00:00", saved: Any = None, data: Any = None,
          refreshable: Any = None) -> dict[str, Any]:
    return {"name": name, "now": now, "sites": sites, "rows": readings, "config": ON if saved is None else saved, "data": data or {},
            "refreshable": refreshable or {}, "steps": list(steps)}


def various(seed: int) -> dict[str, Any]:
    """若干站点九天的读数，有缺失、失败、回退与零值。"""
    dice = random.Random(seed)
    sites, readings, clocks = [], [], iter(dice.sample(range(3600), 400))
    for index in range(12):
        key, name = f"s{index}", f"站点{index}"
        sites.append(site(key, name, active=dice.random() > 0.15))
        scale = dice.choice([MB, GB, TB, 100 * TB, 2 * PB])
        upload, download = float(int(dice.random() * scale)), float(int(dice.random() * scale))
        for day in range(1, 10):
            upload, download = upload + int(dice.random() * scale / 20), download + int(dice.random() * scale / 50)
            chance, second = dice.random(), next(clocks)
            if chance < 0.2:
                continue
            time = f"07:{second // 60:02}:{second % 60:02}"
            if chance < 0.35:
                readings.append(row(key, name, f"{day:02}", 0, 0, time, err_msg="未登录", ratio=0, seeding=0, seeding_size=0, bonus=0))
                continue
            readings.append(row(key, name, f"{day:02}", 0.0 if chance < 0.4 else upload, None if chance > 0.95 else download, time,
                                ratio=round(dice.random() * 9, 3), seeding=dice.randrange(3000), seeding_size=float(int(dice.random() * scale)), bonus=round(dice.random() * 1e7, 2)))
    dice.shuffle(readings)
    return scene(f"各种情形 {seed}", sites, readings, PAGE, EVENT, config(notify_type="all"), EVENT, now="2026-01-09T09:00:00")


def scenarios() -> list[dict[str, Any]]:
    a, b, c = site("a", "甲站"), site("b", "乙站"), site("c", "丙站")
    days = [row("a", "甲站", "05", 1.5 * TB, 300 * GB, "08:00:01"), row("a", "甲站", "04", 1.4 * TB, 299 * GB),
            row("b", "乙站", "05", 20 * GB, 7 * GB, "08:00:02"), row("b", "乙站", "04", 18 * GB, 7 * GB)]
    approximate = [site(key, name) for key, name in (("p1", "没有变"), ("p2", "跳了一步"), ("p3", "回退"), ("p4", "不在步长上"), ("p5", "正好一千"), ("p6", "不到一千"),
                                                     ("p7", "上次失败"), ("p8", "差一点"))]
    steps = [("p1", 1.234, 1.234, 0.5, 0.5), ("p2", 1.5, 1.501, 1.1, 1.1), ("p3", 1.3, 1.299, 1.3, 1.302), ("p4", 1.23456, 1.23457, 0, 0), ("p5", 1, 1.001, 0.999, 1),
             ("p6", 0.976, 0.977, 0.9, 0.976), ("p7", 1.1, 1.101, 1, 1)]
    names = {item["domain"].split(".")[0]: item["name"] for item in approximate}
    stepped = [row(key, names[key], day, value * PB if key == "p4" else round(value * 1000) * STEP, round(down * 1000) * STEP, f"08:00:{index}{day}",
                   err_msg="失败了" if key == "p7" and day == "04" else "")
               for index, (key, up0, up1, down0, down1) in enumerate(steps) for day, value, down in (("04", up0, down0), ("05", up1, down1))]
    stepped += [row("p8", "差一点", "04", 1100 * STEP + 2, 1200 * STEP + 1), row("p8", "差一点", "05", 1101 * STEP - 2, 1201 * STEP - 1)]
    edges = [0, 0.9, 1023, 1024, MB - 1, MB, GB - 1, GB, 1.005 * GB, TB - 1, TB, 1.125 * TB, PB - 1, PB, 1.125 * PB, 1.375 * PB, 12.345 * PB, 2048 * PB]
    edge_sites = [site(f"e{index}", f"边界{index}") for index in range(len(edges))]
    increments = [1, 0.04 * GB, 0.05 * GB, 0.25 * GB, 0.35 * GB, 1.05 * GB, 1234.56 * GB, 3 * TB]
    increment_sites = [site(f"i{index}", f"增量{index}") for index in range(len(increments))]
    odd = ["<b>加粗</b><script>alert(1)</script>", "{{ settings.API_TOKEN }}", "*星*_下划线_`代码`", "两\n行", "%s {0} \\ \"引号\""]
    odd_sites = [site(f"o{index}", name) for index, name in enumerate(odd)]
    # 字段齐全，次序同模型，应答里的数据与它相同。
    user = {"domain": "a.example", "name": "甲站", "username": "user-a", "userid": "7", "user_level": "VIP", "join_at": "2020-01-01", "bonus": 12.5, "upload": 3 * TB, "download": TB,
            "ratio": 3.0, "seeding": 4, "leeching": 1, "seeding_size": GB, "leeching_size": 0, "seeding_info": [[1, GB]], "message_unread": 0, "message_unread_contents": [],
            "err_msg": None, "updated_day": "2026-01-05", "updated_time": "08:00:00"}
    old = {"enabled": True, "onlyonce": False, "cron": "5 1 * * *", "notify": True, "sitemsg": True, "queue_cnt": 5, "remove_failed": False, "statistic_type": "add",
           "statistic_sites": [1, 2]}
    return [
        scene("四天的读数", [a, b, site("d", "停用站", active=False), site("e", "昨天之后没刷新")],
              [row("a", "甲站", "02", 1.1 * TB, 290 * GB), row("a", "甲站", "03", 1.2 * TB, 295 * GB), *days, row("d", "停用站", "05", 9 * TB, 9 * TB), row("d", "停用站", "04", 8 * TB, 8 * TB),
               row("x", "已删除", "05", 9 * TB, 9 * TB), row("e", "昨天之后没刷新", "03", 50 * GB, GB), row("e", "昨天之后没刷新", "02", 40 * GB, GB)],
              *SHOWN, EVENT, EVENT, {"kind": "event", "site_id": 1}, config(notify_type="all"), EVENT, EVENT, config(notify_type=""), EVENT, config(notify_type="inc"), EVENT),
        scene("同一天", [a, b], days, *SHOWN, EVENT),
        scene("往前找读数", [site(f"b{index}", f"隔{index}天") for index in (1, 2, 3, 7, 8)] + [site("f1", "昨天失败"), site("f2", "一直失败"), site("f3", "前天失败")],
              [row(f"b{index}", f"隔{index}天", "09", 30 * GB + index, 2 * GB, f"08:00:0{index}") for index in (1, 2, 3, 7, 8)]
              + [row(f"b{index}", f"隔{index}天", f"{9 - index:02}", 20 * GB, GB) for index in (1, 2, 3, 7, 8)]
              + [row("f1", "昨天失败", "09", 5 * GB, GB), row("f1", "昨天失败", "08", 0, 0, err_msg="失败"), row("f1", "昨天失败", "06", 4 * GB, GB), row("f2", "一直失败", "09", 3 * GB, GB),
                 row("f2", "一直失败", "08", 2 * GB, 0, err_msg="失败"), row("f2", "一直失败", "07", GB, 0, err_msg="失败"), row("f3", "前天失败", "09", 2 * GB, GB),
                 row("f3", "前天失败", "07", GB, 0, err_msg="失败")],
              PAGE, EVENT, now="2026-01-09T09:00:00"),
        scene("只有一天", [a, b], [days[0], days[2]], *SHOWN, EVENT, config(notify_type="all"), EVENT),
        scene("没有读数", [a], [], *SHOWN, EVENT, config(notify_type="all"), EVENT),
        scene("没有启用的站点", [site("a", "甲站", active=False)], days, PAGE, DASHBOARD, EVENT),
        scene("今天失败", [a, b], [row("a", "甲站", "05", 0, 0, err_msg="未登录"), *days[1:], row("a", "甲站", "03", TB, GB)], PAGE, EVENT, config(notify_type="all"), EVENT),
        scene("零值与缺项", [site(f"z{index}", f"零{index}") for index in range(8)],
              [row("z0", "零0", "05", 5 * GB, 3 * GB, "08:00:09"), row("z0", "零0", "04", 0, GB), row("z1", "零1", "05", 4 * GB, 2 * GB), row("z1", "零1", "04", GB, 0),
               row("z2", "零2", "05", 3 * GB, 2 * GB), row("z2", "零2", "04", 0, 0), row("z3", "零3", "05", 2 * GB, 2 * GB), row("z3", "零3", "04", 3 * GB, 3 * GB),
               row("z4", "零4", "05", None, None, username=None, user_level=None, bonus=None, ratio=None, seeding=None, seeding_size=None), row("z4", "零4", "04", GB, GB),
               row("z5", "零5", "05", 1.5 * GB, GB, username="12345", user_level="", bonus=0, ratio=0, seeding=0, seeding_size=0), row("z5", "零5", "04", None, None),
               row("z6", "零6", "05", GB, 9 * GB, bonus=-1234.5, seeding=1234567), row("z6", "零6", "04", 2 * GB, 8 * GB), row("z7", "零7", "05", 0, 0)],
              *SHOWN, EVENT, config(notify_type="all"), EVENT),
        scene("疑似舍入过的读数", approximate, stepped, *SHOWN, EVENT, EVENT, config(notify_type="all"), EVENT),
        scene("单位的边界", edge_sites, [row(f"e{index}", f"边界{index}", "05", value, value, f"08:00:{index:02}", seeding_size=value, bonus=value / 7 if value < TB else 999.95, seeding=index * 500)
                                          for index, value in enumerate(edges)], PAGE, config(notify_type="all"), EVENT),
        scene("增量的舍入", increment_sites, [item for index, value in enumerate(increments) for item in (
            row(f"i{index}", f"增量{index}", "04", 7 * TB + index, TB), row(f"i{index}", f"增量{index}", "05", 7 * TB + index + int(value), TB + int(value / 3)))], PAGE, EVENT),
        scene("跨过零点", [a, b], days, EVENT, clock("2026-01-05T23:59:59"), EVENT, clock("2026-01-06T00:00:00"), EVENT, EVENT, PAGE,
              rows(*days, row("a", "甲站", "06", 1.6 * TB, 301 * GB)), EVENT, PAGE, now="2026-01-05T23:59:30"),
        scene("同一天又有变化", [a, b], days, EVENT, rows(*days[1:], row("a", "甲站", "05", 1.55 * TB, 300 * GB, "12:00:00")), EVENT, EVENT, rows(*days), EVENT, clock("2026-01-05T21:00:00"), EVENT),
        scene("接着用原来的记录", [a, b], days, EVENT, data={LAST: "<同一内容>"}),
        scene("原来的记录不完整", [a, b], days, EVENT, data={LAST: {"date": "2026-01-05"}, "别的": [1]}),
        scene("名称里有特殊字符", odd_sites, [item for index, name in enumerate(odd) for item in (
            row(f"o{index}", name, "04", (9 - index) * GB, GB), row(f"o{index}", name, "05", (20 - index) * GB, 2 * GB, username=name, user_level=name))], PAGE, DASHBOARD, EVENT),
        scene("改了名称", [site("a", "新名称")], [row("a", "旧名称", "04", GB, GB), row("a", "新名称", "05", 2 * GB, 2 * GB)], PAGE, EVENT),
        scene("旧配置", [a, b], days, DASHBOARD, EVENT, {"kind": "config", "config": {"enabled": True, "dashboard_type": None, "notify_type": None}}, DASHBOARD, EVENT,
              config(dashboard_type="", notify_type="别的"), DASHBOARD, EVENT, config(dashboard_type="别的"), DASHBOARD, {"kind": "config", "config": {"enabled": 0}}, DASHBOARD, saved=old),
        scene("没有配置", [a, b], days, PAGE, DASHBOARD, EVENT, saved={}),
        scene("立即运行一次", [a], [], config(onlyonce=True), {"kind": "config", "config": {**old, "enabled": False, "onlyonce": True}}, config()),
        scene("接口", [a], [], api(domain="a.example"), api(domain="none.example"), api(domain="nobody.example"), api(domain=""), api(), api("both", domain="a.example"), api("wrong", domain="a.example"),
              api("none", domain="a.example"), refreshable={"a.example": user, "none.example": None}),
        *(various(seed) for seed in range(3)),
        # 下面的场景里原插件的结果不对。
        scene("修正：两个站点同名", [site("a", "同名"), site("b", "同名"), c],
              [row("a", "同名", "05", 900 * GB, 9 * GB, "08:00:01"), row("a", "同名", "04", 890 * GB, 8 * GB, "08:00:02"), row("b", "同名", "05", 30 * GB, 3 * GB, "08:00:03"),
               row("b", "同名", "04", 28 * GB, 2 * GB, "08:00:04"), row("c", "丙站", "05", 10 * GB, GB), row("c", "丙站", "04", 9 * GB, GB)], PAGE, EVENT),
        scene("修正：同一天两条读数", [a, b], [*days, row("a", "甲站", "05", 1.45 * TB, 299.5 * GB, "07:00:00"), row("b", "乙站", "05", 0, 0, "09:00:00", err_msg="失败")], PAGE, config(notify_type="all"), EVENT),
        scene("修正：上传量相同", [a, b], [row("a", "甲站", "05", 20 * TB, TB, "08:00:01"), row("b", "乙站", "05", 20 * TB, 2 * TB, "08:00:02")], config(notify_type="all"), EVENT),
        scene("修正：非数", [a, b], [row("a", "甲站", "05", "NaN", GB, "08:00:01"), row("a", "甲站", "04", GB, GB), *days[2:]], PAGE, DASHBOARD, EVENT),
        scene("修正：没有登录成功", [a], [], api(domain="a.example"), refreshable={"a.example": {**user, "userid": None, "err_msg": "未获取到站点用户信息，请检查 Cookie 是否有效"}}),
        scene("修正：密钥只在请求头里", [a], [], api("header", domain="a.example"), refreshable={"a.example": user}),
    ]


LAST = "last_notify"


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
class OnceScheduler:
    """记下插件自己的一次性任务，配置保存后立即执行。"""

    pending: list[Any] = []

    def __init__(self, **_kwargs: Any) -> None:
        pass

    def add_job(self, func: Any, trigger: str, run_date: Any, name: str) -> None:
        assert trigger == "date" and run_date is not None and name == "站点数据统计服务"
        self.pending.append(func)

    def print_jobs(self) -> None:
        pass

    def start(self) -> None:
        pass


def child_scenarios(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    def copy_plugin(root: Path) -> None:
        target = root / PLUGIN.lower()
        target.mkdir(parents=True)
        (target / "__init__.py").write_text(Path(payload["source"], "__init__.py").read_text(encoding="utf-8"), encoding="utf-8")

    framework.SOURCES, framework.write_plugins = {PLUGIN.lower(): ""}, copy_plugin
    parts = framework.assemble(payload)
    parts["level"]["value"] = 2

    import datetime as real  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from apscheduler.schedulers import background  # noqa: PLC0415
    from fastapi import FastAPI  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text as sql  # noqa: PLC0415
    from starlette.exceptions import HTTPException as StarletteHTTPException  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.plugin.routes import FastAPIDynamicRouteRegistry  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.configuration import get_configured_system_config  # noqa: PLC0415
    from app.application.plugin import routes  # noqa: PLC0415
    from app.application.site import sites as site_resources  # noqa: PLC0415
    from app.chain import site as site_chain  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.runtime.events import eventmanager  # noqa: PLC0415
    from app.runtime.extensions.plugin.manager import PluginManager  # noqa: PLC0415
    from app.schemas.site import SiteUserData  # noqa: PLC0415
    from app.schemas.types import EventType, SystemConfigKey  # noqa: PLC0415
    from app.sdk.plugin import base as plugin_base  # noqa: PLC0415

    recorder = framework.Recorder()
    plugin_base.PluginChain = lambda: recorder  # type: ignore[assignment,misc]
    background.BackgroundScheduler = OnceScheduler  # type: ignore[misc]
    manager, configured = PluginManager(), get_configured_system_config()
    current: dict[str, Any] = {}

    class Clock(real.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            fixed = cls.fromisoformat(current["now"])
            return fixed if tz is None else real.datetime.now(tz)

    class Sites:
        @staticmethod
        def get_indexer(domain: str) -> Any:
            return {"domain": domain} if domain in current["refreshable"] else None

    class Chain:
        @staticmethod
        def refresh_userdatas() -> None:
            current["refreshed"] += 1

        @staticmethod
        def refresh_userdata(site: dict[str, Any]) -> Any:
            data = current["refreshable"][site["domain"]]
            return None if data is None else SiteUserData.model_validate(data)

    site_resources.SitesHelper, site_chain.SiteChain = Sites, Chain  # type: ignore[assignment,misc]

    # 密钥在请求头里时也用真实的取法；账号是否有效由主程序校验，这里不涉及。
    access.validate_api_credential_identity = lambda: None
    app = FastAPI()
    app.add_exception_handler(StarletteHTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    registry = FastAPIDynamicRouteRegistry(
        app=app, plugin_ids=manager.get_running_plugin_ids, plugin_apis=manager.get_plugin_apis, verify_token=access.verify_token,
        verify_apikey=access.verify_apikey, prefix="/api/v1/plugin", log=SimpleNamespace(debug=lambda *_: None, error=lambda *_: None))
    routes.configure_plugin_routes(registry)
    client = TestClient(app, raise_server_exceptions=False)

    def execute(statement: str, values: Any = None) -> None:
        with SessionFactory() as session:
            session.execute(sql(statement), values if values is not None else {})
            session.commit()

    def fetch(statement: str) -> list[Any]:
        with SessionFactory() as session:
            return [dict(item) for item in session.execute(sql(statement)).mappings()]

    def save_rows(items: list[Any]) -> None:
        execute("DELETE FROM siteuserdata")
        if items:
            items = [{**item, "upload": float(item["upload"]) if item["upload"] == "NaN" else item["upload"]} for item in items]
            execute(f"INSERT INTO siteuserdata ({', '.join(COLUMNS)}) VALUES ({', '.join(':' + name for name in COLUMNS)})", items)  # noqa: S608  固定的列名

    def plugin() -> Any:
        running = manager.running_plugins[PLUGIN]
        sys.modules[type(running).__module__].datetime = Clock  # type: ignore[attr-defined]
        return running

    def start(item: dict[str, Any]) -> None:
        for table in ("plugindata", "plugininstance", "site"):
            execute(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        for number, entry in enumerate(item["sites"], 1):
            execute("INSERT INTO site (id, name, domain, url, is_active) OVERRIDING SYSTEM VALUE VALUES (:id, :name, :domain, :url, :active)",
                    {"id": number, "url": f"https://{entry['domain']}/", **entry})
        save_rows(item["rows"])
        execute("INSERT INTO plugininstance (instance_id, source_plugin_id, is_default_target, is_enabled, config_data, created_at, updated_at)"
                " VALUES (:id, :id, false, true, CAST(:config AS json), :now, :now)", {"id": PLUGIN, "config": json.dumps(item["config"]), "now": "2026-01-01T00:00:00+00:00"})
        for key, value in item["data"].items():
            execute("INSERT INTO plugindata (plugin_id, key, value) VALUES (:id, :key, CAST(:value AS json))", {"id": PLUGIN, "key": key, "value": json.dumps(value)})
        current.update(now=item["now"], refreshable=item["refreshable"], refreshed=0)
        recorder.messages.clear()
        configured.set(SystemConfigKey.UserInstalledPlugins, [PLUGIN])
        manager.start()
        routes.register_plugin_api()

    def request(step: dict[str, Any]) -> dict[str, Any]:
        query, headers = dict(step["query"]), {}
        if step["user"] in ("query", "both", "wrong"):
            query["apikey"] = "contract-wrong-0000" if step["user"] == "wrong" else framework.API_TOKEN
        if step["user"] in ("header", "both"):
            headers["x-api-key"] = framework.API_TOKEN
        reply = client.get(f"/api/v1/plugin/{PLUGIN}/refresh_by_domain", params=query, headers=headers)
        assert framework.API_TOKEN not in reply.text
        return {"status": reply.status_code, "json": reply.json()}

    def perform(step: dict[str, Any]) -> dict[str, Any]:
        kind, shown = step["kind"], None
        OnceScheduler.pending.clear()
        try:
            if kind == "page":
                shown = plugin().get_page()
            elif kind == "dashboard":
                cols, attrs, elements = plugin().get_dashboard("")
                shown = {"cols": cols, "attrs": attrs, "elements": elements}
            elif kind == "event":
                plugin()
                eventmanager.send_event_strict(EventType.SiteRefreshed, {"site_id": step["site_id"]})
            elif kind == "api":
                shown = request(step)
            elif kind == "rows":
                save_rows(step["rows"])
            elif kind == "clock":
                current["now"] = step["now"]
            else:
                # 插件会改动收到的字典，场景里的要保持原样。
                manager.save_plugin_config(PLUGIN, copy.deepcopy(step["config"]))
                manager.init_plugin(PLUGIN, copy.deepcopy(step["config"]))
        except Exception as error:  # noqa: BLE001
            shown = {"error": type(error).__name__}
        for func in OnceScheduler.pending:
            func()
        messages = list(recorder.messages)
        recorder.messages.clear()
        refreshed, current["refreshed"] = current["refreshed"], 0
        return {"shown": shown, "messages": messages, "refreshed": refreshed, "enabled": bool(manager.get_plugin_state(PLUGIN)),
                "data": {item["key"]: item["value"] for item in fetch("SELECT key, value FROM plugindata ORDER BY id")},
                "config": fetch("SELECT config_data FROM plugininstance")[0]["config_data"]}

    eventmanager.start()
    described, last, result = None, None, []
    for item in scenarios():
        if item["data"].get(LAST) == "<同一内容>":
            item["data"][LAST] = last
        start(item)
        running = plugin()
        if described is None:
            form, model = running.get_form()
            described = {"manifest": {key: getattr(running, key) for key in (
                "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}, "form": form, "model": model}
        steps = [{"step": step, "result": perform(step)} for step in item["steps"]]
        if item["name"] == "同一天":
            last = steps[-1]["result"]["data"][LAST]
        routes.remove_plugin_api(PLUGIN)
        manager.stop()
        manager._plugin_registry._runtime_statuses.clear()  # noqa: SLF001
        result.append({**item, "steps": steps})
    eventmanager.stop()
    return {"api_token": framework.API_TOKEN, "plugin": described, "scenarios": result}


CHILDREN = {"scenarios": child_scenarios}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t104")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        result = CHILDREN[args.child](json.loads(sys.stdin.read()))
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not all((args.output_dir, args.pg_url, args.plugin_repo)):
        parser.error("需要 --output-dir、--pg-url 与 --plugin-repo")
    sha = subprocess.run(["git", "-C", args.plugin_repo, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    env = {"RESOURCE_SECRET_KEY": framework.SECRET, "MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix}
    data = transfer._run_child("scenarios", python_repo, {"source": str(Path(args.plugin_repo, SOURCE).resolve())}, env)  # noqa: SLF001
    steps = sum(len(item["steps"]) for item in data["scenarios"])
    source = {"repo": "jxxghp/MoviePilot-Plugins", "path": SOURCE, "sha": sha}
    meta = transfer._meta(python_repo, {"generator": GENERATOR, "plugin": source, "scenarios": len(data["scenarios"]), "steps": steps})  # noqa: SLF001
    (output / "scenarios.json").write_text(json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{len(data['scenarios'])} 个场景，{steps} 步")
    return 0


if __name__ == "__main__":
    sys.exit(main())
