#!/usr/bin/env python3
"""
从 Python 版导出站点仓储、站点管理接口与本地流控契约（工单 #60）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/site \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``domain.json``：站点键与地址规则。``site_domain``（索引模块的 ``get_site_domain``，含 ``u2.dmhy.org`` 等多级
  域名例外）、``extract_domain``、``host_label``，以及站点接口保存地址时的 ``scheme://netloc/`` 规范化；异常记录类型与
  文案。
- ``throttle.json``：``RequestRateLimiter`` 在注入的单调时钟下的操作序列（申请、远端冷却、冷却余量），
  ``_site_key``、``_request_delay``（含超过 60 秒原地等待上限时的限流说明，墙上时钟固定）与 ``defer_site_request``
  （按限流文案识别冷却秒数）的序列。
- ``repository.json``：在一次性 PostgreSQL 库（按 ``contracts/schema/baseline.sql`` 建表）上，用真实的
  ``SiteOper``、``TransactionalSiteRepository``、``SessionSiteRepository`` 与 ``site_request_config`` 执行操作序列。
  每个场景先清空四张站点表并按 ``seed`` 的 SQL 写入种子行，再依次执行操作，记录每步结果（快照按字段展开）或异常，
  最后记录四张表的行原文（全部列按 ``::text`` 读出）。时钟固定，每步可另给 ``now``。
- ``api.json``：用 ``TestClient`` 调用 ``app/api/endpoints/site.py`` 中工单 #60 的 15 个接口：每个场景按 ``seed`` 写
  种子行、按 ``system_config`` 设置 ``RssSites``，``x-contract-user`` 指定主体；资源包换成按 ``indexers`` 返回合成
  索引定义的替身，认证等级取场景的 ``auth_level``。记录状态码、集合响应头、响应体、提交后发布的站点事件与执行后的
  四张表。

``Site.lst_mod_date`` 的模型默认值是 Python 导入模块时的时间，写成 ``<import-time>``。每个子任务在独立子进程中运行
（``-I`` 隔离，环境变量只保留必需项），一次性库名随机、用完即删。
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import os
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_site_contract.py"
SCRIPTS = Path(__file__).resolve().parent
IMPORT_TIME = "<import-time>"
FIXED_LOCAL = (2026, 12, 10, 16, 0, 0)  # FIXED_NOW 2026-12-10T08:00:00+00:00 在 Asia/Shanghai 的本地时间
TABLES = ("site", "siteuserdata", "siteicon", "sitestatistic")


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


transfer = _load("export_transfer_api_contract")


# ---------------------------------------------------------------------------
# 样例
# ---------------------------------------------------------------------------
DOMAIN_INPUTS = [
    None, "", "https://pt.example.org/", "https://pt.example.org/index.php?x=1", "http://PT.Example.ORG:8080/a",
    "pt.example.org", "pt.example.org/path", ".hdsky.me", "https://u2.dmhy.org/", "https://www.u2.dmhy.org/x",
    "u2.dmhy.org", "https://U2.DMHY.ORG/", "https://pt.ecust.pp.ua/", "https://a.pt.gtk.pw/", "https://pt.gtkpw.xyz",
    "https://a.b.c.example.org/", "https://a.b.example.org/", "https://localhost/", "http://127.0.0.1:3000/",
    "https://user:pw@pt.example.org:443/", "https://[::1]:8080/", "https://[bad/", "ftp://pt.example.org/",
    "httpx://pt.example.org/", "https://", "http:", "https://xn--fiq228c.example.org/", "https://中文.example.org/",
    "  https://pt.example.org/  ", "https://pt.example.org#frag", "audiences.me", "https://totheglory.im/",
    "https://kp.m-team.cc/", "https://pterclub.net", "https://www.hdsky.me/", ":///", "http://.example.org/",
]


def _rows_sql(table: str, rows: list[dict[str, Any]]) -> list[str]:
    """种子行写成 INSERT 语句（JSON 列给 JSON 文本，主键显式给出并推进序列）。"""
    statements = []
    for row in rows:
        cols = ", ".join(row)
        values = ", ".join(_literal(v) for v in row.values())
        statements.append(f"INSERT INTO {table} ({cols}) OVERRIDING SYSTEM VALUE VALUES ({values})")
    if rows:
        statements.append(f"SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT max(id) FROM {table}))")
    return statements


def _literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, (dict, list)):
        return "'" + json.dumps(value).replace("'", "''") + "'::json"
    return "'" + str(value).replace("'", "''") + "'"


def site(sid: int, name: str, domain: str | None, url: str, **cols: Any) -> dict[str, Any]:
    base = {"id": sid, "name": name, "domain": domain, "url": url, "pri": sid, "rss": None, "cookie": None,
            "ua": None, "apikey": None, "token": None, "proxy": 0, "filter": None, "render": 0, "public": 0,
            "note": None, "limit_interval": None, "limit_count": None, "limit_seconds": None, "timeout": 15,
            "is_active": True, "lst_mod_date": "2026-12-01 10:00:00", "downloader": None}
    return {**base, **cols}


def userdata(uid: int, domain: str, day: str, time: str, **cols: Any) -> dict[str, Any]:
    base = {"id": uid, "domain": domain, "name": domain.split(".")[0], "username": "user", "userid": "100",
            "user_level": "Elite", "join_at": "2020-01-01", "bonus": 12.5, "upload": 1024.0, "download": 512.0,
            "ratio": 2.0, "seeding": 3.0, "leeching": 0.0, "seeding_size": 2048.0, "leeching_size": 0.0,
            "seeding_info": [[1, 100], [2, 200]], "message_unread": 0, "message_unread_contents": [],
            "err_msg": None, "updated_day": day, "updated_time": time}
    return {**base, **cols}


SITES = [
    site(1, "站点甲", "example.org", "https://pt.example.org/", cookie="uid=1; pass=x", rss="https://pt.example.org/rss",
         apikey="k1", token="t1", ua="UA/1", note={"tag": "甲", "n": [1, 2]}, pri=2, limit_seconds=3,
         limit_interval=60, limit_count=10),
    site(2, "U2", "u2.dmhy.org", "https://u2.dmhy.org/", pri=1, cookie="c2", is_active=False),
    site(3, "站点丙", "sample.net", "https://www.sample.net/", pri=None, public=1, downloader="qb"),
    site(4, "无域名", None, "https://nodomain.example.com/", pri=5),
    site(5, "站点戊", "fifth.org", "https://fifth.org/", pri=2, render=1, proxy=1, timeout=30),
]
USERDATA = [
    userdata(1, "example.org", "2026-12-08", "10:00:00"),
    userdata(2, "example.org", "2026-12-09", "09:00:00", upload=4096.0, seeding_info=[[5, 500]]),
    userdata(3, "example.org", "2026-12-09", "21:00:00", err_msg="登录失败"),
    userdata(4, "example.org", "2026-12-10", "08:00:00", err_msg="超时"),
    userdata(5, "u2.dmhy.org", "2026-12-07", "12:00:00", ratio=None, seeding_info=None,
             message_unread=2, message_unread_contents=[["标题", "2026-12-07", "内容"], ["二", None, "x", "src"]]),
    userdata(6, "sample.net", "2026-12-09", "08:30:00", bonus=0.1, upload=1.5e12, download=0.0),
    userdata(7, "u2.dmhy.org", "2026-12-07", "23:00:00", userid="7", seeding_info=[]),
]
ICONS = [
    {"id": 1, "name": "站点甲", "domain": "example.org", "url": "https://pt.example.org/favicon.ico",
     "base64": "data:image/ico;base64,AAAA"},
    {"id": 2, "name": "U2", "domain": "u2.dmhy.org", "url": "https://u2.dmhy.org/favicon.ico", "base64": ""},
    {"id": 3, "name": "丙", "domain": "sample.net", "url": "https://www.sample.net/favicon.ico", "base64": None},
]
STATISTICS = [
    {"id": 1, "domain": "example.org", "success": 5, "fail": 1, "seconds": 3, "lst_state": 0,
     "lst_mod_date": "2026-12-09 10:00:00", "note": {"2026-12-09 10:00:00": 3, "2026-12-09 09:00:00": 4}},
    {"id": 2, "domain": "u2.dmhy.org", "success": 0, "fail": 2, "seconds": None, "lst_state": 1,
     "lst_mod_date": "2026-12-09 11:00:00", "note": None},
    {"id": 3, "domain": "sample.net", "success": 1, "fail": 0, "seconds": 1, "lst_state": 0,
     "lst_mod_date": "2026-12-08 11:00:00", "note": {"2026-12-08 11:00:00": 1}},
]


def full_seed() -> list[str]:
    return (_rows_sql("site", SITES) + _rows_sql("siteuserdata", USERDATA) + _rows_sql("siteicon", ICONS)
            + _rows_sql("sitestatistic", STATISTICS))


def payload(**cols: Any) -> dict[str, Any]:
    """pydantic ``Site`` 的 ``model_dump()`` 形状。"""
    base = {"id": None, "name": None, "domain": None, "url": None, "pri": 0, "rss": None, "cookie": None, "ua": None,
            "apikey": None, "token": None, "proxy": 0, "filter": None, "render": 0, "public": 0, "note": None,
            "timeout": 15, "limit_interval": None, "limit_count": None, "limit_seconds": None, "is_active": True,
            "downloader": None}
    return {**base, **cols}


def op(operation: str, /, **args: Any) -> dict[str, Any]:
    return {"op": operation, "args": args}


def repository_scenarios() -> list[dict[str, Any]]:
    mutation = {k: v for k, v in payload(name="新站", url="https://new.example.com/", domain="example.com").items()
                if k != "id"}
    return [
        {"name": "site_queries", "seed": full_seed(), "steps": [
            op("get", site_id=1), op("get", site_id=99), op("get_by_domain", domain="u2.dmhy.org"),
            op("get_by_domain", domain="missing.org"), op("get_by_name", name="站点丙"), op("list"),
            op("list_active"), op("list_ordered"), op("list_ordered", page=1, count=2),
            op("list_ordered", page=2, count=2), op("list_ordered", page=9, count=2),
            op("list_ordered", is_active=True), op("list_ordered", is_active=False),
            op("list_ordered", name="站点"), op("list_ordered", name="u"), op("list_ordered", name="%"),
            op("list_ordered", site_ids=[3, 1, 99]), op("list_ordered", site_ids=[]),
            op("list_ordered", domains=["u2.dmhy.org", "x.org"]), op("list_ordered", site_ids=[5], domains=["sample.net"]),
            op("list_ordered", site_ids=[], domains=[]), op("list_ordered", site_ids=[1, 2, 3], page=2, count=1),
            op("count_sites"), op("count_sites", is_active=True), op("count_sites", site_ids=[]),
            op("count_sites", site_ids=[1, 3, 4]), op("count_sites", name="站点", domains=["u2.dmhy.org"]),
            op("domains_by_ids", ids=[1, 4, 2]), op("domains_by_ids", ids=[]),
        ]},
        {"name": "site_writes", "seed": _rows_sql("site", SITES[:3]), "steps": [
            op("mutation", values={"cookie": "  c  ", "ua": "\tUA ", "rss": " r ", "apikey": " a", "token": "t ",
                                   "name": " 名 ", "note": {"a": [1, None]}}),
            op("mutation", values={"bogus": 1, "zz": 2, "name": "x"}),
            op("add", values=mutation),
            op("add", values={**mutation, "name": "重复"}),
            op("add", values={**mutation, "domain": None, "url": "https://nodomain.example.net/", "name": "无域名",
                              "lst_mod_date": "2026-12-02 00:00:00"}),
            op("add", values={**mutation, "domain": None, "url": "https://nodomain2.example.net/", "name": "无域名二",
                              "note": {"k": "中文"}, "lst_mod_date": "2026-12-02 00:00:00"}),
            op("create", values={**mutation, "domain": "created.org", "url": "https://created.org/", "name": "建",
                                 "cookie": " ck ", "is_active": False}),
            op("create", values={**mutation, "domain": "example.org", "name": "冲突"}),
            op("update", site_id=1, values={"name": "改名", "pri": 9, "note": None, "cookie": " x "}),
            op("update", site_id=1, values={"domain": "u2.dmhy.org"}),
            op("update", site_id=1, values={"domain": "example.org", "url": "https://pt.example.org/"}),
            op("update", site_id=99, values={"name": "无"}),
            op("update", site_id=99, values={"domain": "u2.dmhy.org"}),
            op("stage_update", site_id=2, values={"limit_seconds": 5, "is_active": True, "domain": "u2.dmhy.org"}),
            op("stage_update", site_id=98, values={"name": "无"}),
            op("stage_update", site_id=3, values={"domain": "u2.dmhy.org"}),
            op("priorities", items=[[1, 7], [2, 0], [0, 3], [99, 1], [3, -1]]),
            op("update_cookie", domain="sample.net", cookie="  newck=1  "),
            op("update_cookie", domain="none.org", cookie="x"),
            op("update_rss", domain="sample.net", rss=" https://www.sample.net/rss "),
            op("update_rss", domain="none.org", rss="x"),
            op("snapshot", site_id=3, slot="s3"),
            op("update_rss_if_unchanged", slot="s3", rss="https://www.sample.net/rss2"),
            op("update_rss_if_unchanged", slot="s3", rss="https://www.sample.net/rss3"),
            op("snapshot", site_id=2, slot="s2"),
            op("sql", sql="UPDATE site SET cookie = 'changed' WHERE id = 2"),
            op("update_rss_if_unchanged", slot="s2", rss="https://u2.dmhy.org/rss"),
            op("snapshot", site_id=1, slot="s1"),
            op("delete", site_id=1),
            op("update_rss_if_unchanged", slot="s1", rss="https://pt.example.org/rss2"),
            op("delete", site_id=1),
            op("list_ordered"),
        ]},
        {"name": "site_reset", "seed": _rows_sql("site", SITES), "steps": [
            op("reset"), op("count_sites"), op("add", values=mutation), op("list"),
        ]},
        {"name": "userdata", "seed": _rows_sql("siteuserdata", USERDATA), "steps": [
            op("userdata_by_domain", domain="example.org"),
            op("userdata_by_domain", domain="example.org", workdate="2026-12-09"),
            op("userdata_by_domain", domain="example.org", page=2, count=1),
            op("userdata_by_domain", domain="none.org"),
            op("count_userdata", domain="example.org"), op("count_userdata", domain="example.org", workdate="2026-12-08"),
            op("userdata_latest"), op("userdata_latest", page=1, count=2), op("userdata_latest", page=3, count=2),
            op("count_userdata_latest"), op("userdata_by_date", date="2026-12-07"),
            op("update_userdata", domain="example.org", name="站点甲", now=[2026, 12, 11, 9, 30, 0],
               payload={"username": "u", "upload": 10.0, "seeding_info": [[9, 9]], "message_unread_contents": None}),
            op("update_userdata", domain="example.org", name="站点甲", now=[2026, 12, 11, 10, 0, 0],
               payload={"username": "u2", "bonus": 1.0, "ratio": None}),
            op("update_userdata", domain="example.org", name="站点甲", now=[2026, 12, 11, 11, 0, 0],
               payload={"username": "err", "err_msg": "失败"}),
            op("update_userdata", domain="sample.net", name="丙", now=[2026, 12, 12, 8, 0, 0],
               payload={"err_msg": "首次失败", "upload": None}),
            op("update_userdata", domain="new.org", name="新", now=[2026, 12, 12, 8, 0, 1], payload={"err_msg": ""}),
            op("update_userdata", domain="new.org", name="新", now=[2026, 12, 12, 8, 0, 2], payload={"bogus": 1}),
            op("userdata_latest"),
            op("delete_userdata_before", before_day="2026-12-09", limit=2),
            op("delete_userdata_before", before_day="2026-12-09", limit=500),
            op("delete_userdata_before", before_day="2000-01-01", limit=500),
        ]},
        {"name": "icons_statistics", "seed": _rows_sql("siteicon", ICONS) + _rows_sql("sitestatistic", STATISTICS), "steps": [
            op("icon", domain="example.org"), op("icon", domain="none.org"),
            op("update_icon", name="新", domain="new.org", url="https://new.org/favicon.ico", base64="QUJD"),
            op("update_icon", name="空", domain="empty.org", url="https://empty.org/favicon.ico", base64=""),
            op("update_icon", name="改", domain="example.org", url="https://pt.example.org/f2.ico", base64=""),
            op("update_icon", name="改", domain="u2.dmhy.org", url="https://u2.dmhy.org/f2.ico", base64="WFla"),
            op("statistic", domain="example.org"), op("statistic", domain="none.org"),
            op("list_statistics"), op("list_statistics", page=2, count=2), op("count_statistics"),
            *[op("success", domain="busy.org", seconds=s, now=[2026, 12, 10, 16, 0, i]) for i, s in
              enumerate([2, 0, 5, 7, 1, 3, 4, 9, 2, 8, 6, 10, 3])],
            op("success", domain="busy.org", seconds=None, now=[2026, 12, 10, 17, 0, 0]),
            op("success", domain="busy.org", seconds=5, now=[2026, 12, 10, 16, 0, 12]),
            op("success", domain="fresh.org", seconds=None, now=[2026, 12, 10, 17, 0, 1]),
            op("success", domain="zero.org", seconds=0, now=[2026, 12, 10, 17, 0, 2]),
            op("success", domain="zero.org", seconds=0, now=[2026, 12, 10, 17, 0, 3]),
            op("success", domain="u2.dmhy.org", seconds=4, now=[2026, 12, 10, 17, 0, 4]),
            op("fail", domain="example.org", now=[2026, 12, 10, 18, 0, 0]),
            op("fail", domain="failing.org", now=[2026, 12, 10, 18, 0, 1]),
            op("fail", domain="failing.org", now=[2026, 12, 10, 18, 0, 2]),
            op("success", domain="failing.org", seconds=2, now=[2026, 12, 10, 18, 0, 3]),
            op("statistic", domain="busy.org"),
        ]},
        {"name": "request_config", "seed": _rows_sql("site", SITES), "steps": [
            op("site_request_config", url="https://pt.example.org/download.php?id=1", site_id=None),
            op("site_request_config", url="https://cdn.other.net/x.torrent", site_id=1),
            op("site_request_config", url="https://cdn.other.net/x.torrent", site_id=99),
            op("site_request_config", url="https://cdn.other.net/x.torrent", site_id=None),
            op("site_request_config", url="https://u2.dmhy.org/dl", site_id=None),
            op("site_request_config", url="https://tracker.u2.dmhy.org/dl", site_id=None),
            op("site_request_config", url="", site_id=None),
        ]},
    ]


def throttle_cases() -> dict[str, Any]:
    limiter = [
        ("acquire", "a", 2.0, 0.0, 0), ("acquire", "a", 2.0, 0.0, 0), ("advance", 1.5), ("acquire", "a", 2.0, 0.0, 0),
        ("advance", 0.5), ("acquire", "a", 2.0, 0.0, 0), ("acquire", "w", 0.0, 10.0, 2), ("advance", 1.0),
        ("acquire", "w", 0.0, 10.0, 2), ("advance", 1.0), ("acquire", "w", 0.0, 10.0, 2), ("advance", 8.0),
        ("acquire", "w", 0.0, 10.0, 2), ("advance", 0.5), ("acquire", "w", 0.0, 10.0, 2), ("acquire", "w", 0.0, 10.0, 2),
        ("acquire", "b", 3.0, 10.0, 1), ("advance", 3.0), ("acquire", "b", 3.0, 10.0, 1), ("defer", "a", 30.0, "冷却甲"),
        ("cooldown", "a"), ("acquire", "a", 0.0, 0.0, 0), ("defer", "a", 5.0, "较短"), ("cooldown", "a"),
        ("advance", 10.0), ("cooldown", "a"), ("acquire", "a", 2.0, 0.0, 0), ("advance", 21.0), ("cooldown", "a"),
        ("acquire", "a", 2.0, 0.0, 0), ("acquire", "a", 2.0, 0.0, 0), ("cooldown", "none"), ("defer", "c", 4.0, ""),
        ("acquire", "c", 0.0, 0.0, 0), ("advance", 4.0), ("acquire", "c", 0.0, 0.0, 0), ("acquire", "x", 0.0, 5.0, 0),
        ("acquire", "x", 0.0, 5.0, 0), ("acquire", "y", 0.0, 0.0, 3), ("acquire", "y", 0.0, 0.0, 3),
    ]
    s1 = {"id": 1, "domain": "example.org", "limit_seconds": 3, "limit_interval": 60, "limit_count": 2}
    s2 = {"id": None, "domain": "cdn.net", "limit_seconds": None, "limit_interval": None, "limit_count": None}
    s3 = {"id": 7, "domain": "slow.org", "limit_seconds": 90, "limit_interval": None, "limit_count": None}
    s4 = {"id": None, "domain": "", "limit_seconds": 0, "limit_interval": 0, "limit_count": 0}
    s5 = {"id": 8, "domain": "win.org", "limit_seconds": None, "limit_interval": 120, "limit_count": 1}
    site_steps = [
        ("key", s1), ("key", s2), ("key", s4), ("request", s1), ("request", s1), ("advance", 3.0), ("request", s1),
        ("advance", 3.0), ("request", s1), ("advance", 57.0), ("request", s1), ("request", s2), ("request", s2),
        ("request", s3), ("request", s3), ("advance", 29.5), ("request", s3), ("advance", 0.5), ("request", s3),
        ("request", s5), ("request", s5), ("advance", 59.0), ("request", s5), ("advance", 1.5), ("request", s5),
        ("defer", s2, "请求过于频繁，请 30 秒后再试"), ("cooldown", s2), ("request", s2), ("defer", s2, "无法识别的错误"),
        ("cooldown", s2), ("advance", 31.0), ("request", s2), ("defer", s1, "Too Many Requests, retry after 120"),
        ("cooldown", s1), ("request", s1), ("defer", s4, "限流 10 秒"), ("cooldown", s4), ("request", s4),
    ]
    return {"limiter": limiter, "site": site_steps}


def api_requests() -> list[dict[str, Any]]:
    def req(method: str, path: str, user: str = "admin", **extra: Any) -> dict[str, Any]:
        return {"method": method, "path": path, "user": user, **extra}

    new_site = payload(url="  https://pt.newsite.org/index.php  ", cookie=" c=1 ", ua=" UA ", pri=3,
                       note={"memo": "备注"}, limit_seconds=2, name="忽略", domain="ignored", public=1, id=55)
    return [
        {"name": "read", "seed": full_seed(), "auth_level": 2, "system_config": {}, "requests": [
            req("GET", "/site/"), req("GET", "/site/", "manager"), req("GET", "/site/", "viewer"),
            req("GET", "/site/", query={"page": "1", "count": "2"}), req("GET", "/site/", query={"page": "2"}),
            req("GET", "/site/", query={"count": "3"}), req("GET", "/site/", query={"page": "0"}),
            req("GET", "/site/", query={"count": "201"}), req("GET", "/site/", query={"page": "x"}),
            req("GET", "/site/1"), req("GET", "/site/3", "manager"), req("GET", "/site/99"), req("GET", "/site/abc"),
            req("GET", "/site/1", "viewer"),
            req("GET", "/site/domain/pt.example.org"), req("GET", "/site/domain/PT.Example.ORG:8080"),
            req("GET", "/site/domain/example.org", "viewer"), req("GET", "/site/domain/www.u2.dmhy.org", "viewer"),
            req("GET", "/site/domain/none.org"), req("GET", "/site/domain/u2.dmhy.org", "manager"),
            req("GET", "/site/mapping"), req("GET", "/site/mapping", "manager"),
            req("GET", "/site/statistic"), req("GET", "/site/statistic", "viewer", query={"page": "2", "count": "1"}),
            req("GET", "/site/statistic/pt.example.org"), req("GET", "/site/statistic/none.org", "viewer"),
            req("GET", "/site/statistic/tracker.u2.dmhy.org"),
            req("GET", "/site/userdata/latest"), req("GET", "/site/userdata/latest", query={"page": "1", "count": "1"}),
            req("GET", "/site/userdata/latest", "viewer"),
            req("GET", "/site/userdata/1"), req("GET", "/site/userdata/1", query={"workdate": "2026-12-09"}),
            req("GET", "/site/userdata/1", query={"latest_seeding_only": "true"}),
            req("GET", "/site/userdata/1", query={"page": "2", "count": "1", "latest_seeding_only": "1"}),
            req("GET", "/site/userdata/1", query={"workdate": "2025-01-01"}), req("GET", "/site/userdata/2"),
            req("GET", "/site/userdata/4"), req("GET", "/site/userdata/99"),
            req("GET", "/site/userdata/1", query={"latest_seeding_only": "maybe"}),
            req("GET", "/site/userdata/3"), req("GET", "/site/userdata/1", "viewer"),
            req("GET", "/site/icon/1", "viewer"), req("GET", "/site/icon/2"), req("GET", "/site/icon/3"),
            req("GET", "/site/icon/4"), req("GET", "/site/icon/5"), req("GET", "/site/icon/99"),
            req("GET", "/site/rss"), req("GET", "/site/rss", "viewer"),
        ]},
        {"name": "rss_selected", "seed": _rows_sql("site", SITES), "auth_level": 2,
         "system_config": {"RssSites": [3, "1", "x", 99, 3, 2.0]}, "requests": [
            req("GET", "/site/rss"), req("GET", "/site/rss", "viewer", query={"page": "1", "count": "1"}),
            req("GET", "/site/rss", query={"page": "2", "count": "1"}),
        ]},
        {"name": "rss_invalid", "seed": _rows_sql("site", SITES), "auth_level": 2,
         "system_config": {"RssSites": ["x", None]}, "requests": [req("GET", "/site/rss")]},
        {"name": "create", "seed": _rows_sql("site", SITES[:2]), "auth_level": 2, "system_config": {}, "requests": [
            req("POST", "/site/", body=new_site), req("POST", "/site/", body=new_site),
            req("POST", "/site/", "manager", body=payload(url="https://u2.dmhy.org/torrents.php")),
            req("POST", "/site/", body=payload(url="https://www.u2.dmhy.org/")),
            req("POST", "/site/", body=payload(url="https://pub.net/", ua="x")),
            req("POST", "/site/", body=payload(url="https://unknown.org/")),
            req("POST", "/site/", body=payload(url="   ")), req("POST", "/site/", body=payload(url=None)),
            req("POST", "/site/", body=payload()),
            req("POST", "/site/", body={"url": "https://nameless.org/"}),
            req("POST", "/site/", "viewer", body=payload(url="https://pub.net/")),
            req("POST", "/site/", body={"url": 5}), req("POST", "/site/", body={"url": "https://x.org", "pri": "abc"}),
            req("POST", "/site/", body={"url": "https://pub2.net", "is_active": "yes", "pri": "4", "proxy": True}),
            req("POST", "/site/", raw="{bad"), req("POST", "/site/", raw="[]"),
            req("GET", "/site/"),
        ]},
        {"name": "create_unauthenticated", "seed": [], "auth_level": 1, "system_config": {}, "requests": [
            req("POST", "/site/", body=payload(url="https://pt.newsite.org/")),
            req("POST", "/site/", body=payload(url="")),
        ]},
        {"name": "update", "seed": _rows_sql("site", SITES), "auth_level": 2, "system_config": {}, "requests": [
            req("PUT", "/site/", body=payload(id=1, name="新名", url=" https://pt.example.org/x/y?z=1 ", cookie=" k ",
                                               note={"a": 1}, pri=4, limit_count=3)),
            req("PUT", "/site/", "manager", body=payload(id=3, name="丙改", url="https://u2.dmhy.org/")),
            req("PUT", "/site/", body=payload(id=3, name="丙二", url="https://other.sample.net/")),
            req("PUT", "/site/", body=payload(id=99, url="https://x.org/")),
            req("PUT", "/site/", body=payload(id=None, url="https://x.org/")),
            req("PUT", "/site/", body=payload(id=0, url="https://x.org/")),
            req("PUT", "/site/", body=payload(id=5, name="戊")),
            req("PUT", "/site/", body=payload(id="2", name="U2", url="https://u2.dmhy.org/", is_active=0)),
            req("PUT", "/site/", "viewer", body=payload(id=1, url="https://x.org/")),
            req("PUT", "/site/", body={"id": 1.5, "url": "https://x.org/"}),
            req("GET", "/site/"),
        ]},
        {"name": "cookie_priority_delete", "seed": _rows_sql("site", SITES), "auth_level": 2, "system_config": {},
         "requests": [
            req("POST", "/site/cookie/1/set", body={"cookie": "  uid=9; pass=y  ", "ua": " Mozilla/5.0 "}),
            req("POST", "/site/cookie/3/set", "manager", body={"cookie": "only"}),
            req("POST", "/site/cookie/3/set", body={"cookie": "n", "ua": None}),
            req("POST", "/site/cookie/99/set", body={"cookie": "x"}),
            req("POST", "/site/cookie/1/set", body={"ua": "x"}),
            req("POST", "/site/cookie/1/set", body={"cookie": 1}),
            req("POST", "/site/cookie/x/set", body={"cookie": "x"}),
            req("POST", "/site/cookie/1/set", "viewer", body={"cookie": "x"}),
            req("POST", "/site/priorities", body=[{"id": 1, "pri": 10}, {"id": 2, "pri": "3"}, {"id": 99, "pri": 1}]),
            req("POST", "/site/priorities", "manager", body=[]),
            req("POST", "/site/priorities", body=[{"id": 1}]),
            req("POST", "/site/priorities", body={"id": 1, "pri": 2}),
            req("POST", "/site/priorities", body=[{"id": "a", "pri": 1}, {"pri": 2}]),
            req("POST", "/site/priorities", body=[{"id": 0, "pri": 1}, {"id": 4, "pri": True}]),
            req("DELETE", "/site/2"), req("DELETE", "/site/99", "manager"), req("DELETE", "/site/abc"),
            req("DELETE", "/site/1", "viewer"),
            req("GET", "/site/"),
        ]},
    ]


INDEXERS = {
    "newsite.org": {"name": "新站点", "domain": "https://pt.newsite.org/", "public": False},
    "u2.dmhy.org": {"name": "U2", "public": True},
    "pub.net": {"name": "公开站", "public": 1},
    "pub2.net": {"name": "公开站二", "public": 0},
    "nameless.org": {"public": True, "category": {}},
}

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "manager": {"id": 2, "name": "manager", "is_superuser": False, "permissions": {"manage": True}},
    "viewer": {"id": 3, "name": "viewer", "is_superuser": False, "permissions": {"search": True}},
}


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _error(err: BaseException) -> dict[str, Any]:
    return {"error": type(err).__name__, "message": str(err)}


def _plain(value: Any) -> Any:
    import dataclasses  # noqa: PLC0415

    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {f.name: _plain(getattr(value, f.name)) for f in dataclasses.fields(value)}
    if isinstance(value, dict):
        return {str(k): _plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    return value


def _setup(python_repo: str, system_config: dict[str, Any]) -> None:
    transfer._bootstrap(python_repo, system_config)  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    from app.application.site.protocol import configure_site_protocol_port  # noqa: PLC0415
    from app.modules.indexer import IndexerModule  # noqa: PLC0415

    configure_site_protocol_port(SimpleNamespace(get_site_domain=IndexerModule.get_site_domain))


def child_domain(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"], {})
    from app.application.site.protocol import site_domain  # noqa: PLC0415
    from app.domain.site import extract_domain  # noqa: PLC0415
    from app.foundation import url as url_tools  # noqa: PLC0415

    def call(fn: Any, value: Any) -> Any:
        try:
            return {"value": fn(value)}
        except Exception as err:  # noqa: BLE001
            return _error(err)

    def normalize(value: str) -> str:
        scheme, netloc = url_tools.split_netloc(value)
        return f"{scheme}://{netloc}/"

    cases = []
    for value in DOMAIN_INPUTS:
        cases.append({"input": value, "site_domain": call(site_domain, value),
                      "extract_domain": call(extract_domain, value),
                      "host_label": call(url_tools.host_label, value) if value is not None else None,
                      "normalize_url": call(normalize, value) if value is not None else None})
    return {"cases": cases}


def child_throttle(payload_: dict[str, Any]) -> dict[str, Any]:
    _setup(payload_["python_repo"], {})
    import datetime as dt  # noqa: PLC0415
    import time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    import app.runtime.rate as rate  # noqa: PLC0415
    from app.application.site import throttle  # noqa: PLC0415

    clock = {"t": 1000.0}
    rate.time = SimpleNamespace(monotonic=lambda: clock["t"], time=time.time, sleep=time.sleep)  # type: ignore[assignment]

    class FixedDateTime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: ARG003
            return dt.datetime(*FIXED_LOCAL)

    throttle.datetime = FixedDateTime  # type: ignore[attr-defined]
    cases = throttle_cases()
    limiter = rate.RequestRateLimiter()
    limiter_out = []
    for step in cases["limiter"]:
        kind = step[0]
        if kind == "advance":
            clock["t"] += step[1]
            result: Any = None
        elif kind == "acquire":
            delay, reason = limiter.acquire(step[1], interval=step[2], window=step[3], count=step[4])
            result = [delay, reason]
        elif kind == "defer":
            limiter.defer(step[1], step[2], step[3])
            result = None
        else:
            result = limiter.cooldown(step[1])
        limiter_out.append({"step": list(step), "result": result})
    throttle._site_requests = rate.RequestRateLimiter()  # noqa: SLF001
    site_out = []
    for step in cases["site"]:
        kind = step[0]
        if kind == "advance":
            clock["t"] += step[1]
            result = None
        elif kind == "key":
            result = throttle._site_key(step[1])  # noqa: SLF001
        elif kind == "request":
            try:
                result = {"delay": throttle._request_delay(step[1])}  # noqa: SLF001
            except Exception as err:  # noqa: BLE001
                result = _error(err)
        elif kind == "defer":
            throttle.defer_site_request(step[1], step[2])
            result = None
        else:
            result = throttle.site_request_cooldown(step[1])
        site_out.append({"step": list(step), "result": result})
    return {"limiter": limiter_out, "site": site_out, "fixed_local": list(FIXED_LOCAL),
            "max_local_wait_seconds": throttle._MAX_LOCAL_WAIT_SECONDS}  # noqa: SLF001


def _engines(db_url: str) -> tuple[Any, Any, Any, Any]:
    from sqlalchemy import create_engine  # noqa: PLC0415
    from sqlalchemy.ext.asyncio import async_sessionmaker, create_async_engine  # noqa: PLC0415
    from sqlalchemy.orm import sessionmaker  # noqa: PLC0415
    from sqlalchemy.pool import NullPool  # noqa: PLC0415

    engine = create_engine(db_url.replace("postgresql://", "postgresql+psycopg2://", 1))
    aengine = create_async_engine(db_url.replace("postgresql://", "postgresql+asyncpg://", 1),
                                  poolclass=NullPool)
    return (engine, sessionmaker(bind=engine, expire_on_commit=False), aengine,
            async_sessionmaker(bind=aengine, expire_on_commit=False))


def _tables(engine: Any) -> dict[str, Any]:
    from sqlalchemy import text  # noqa: PLC0415

    out = {}
    with engine.connect() as conn:
        for table in TABLES:
            cols = [r[0] for r in conn.execute(text(
                "SELECT column_name FROM information_schema.columns WHERE table_name = :t ORDER BY ordinal_position"),
                {"t": table})]
            select = ", ".join(f"{c}::text" for c in cols)
            rows = conn.execute(text(f"SELECT {select} FROM {table} ORDER BY id")).all()
            out[table] = [dict(zip(cols, (IMPORT_TIME if v == _IMPORT[0] else v for v in row), strict=True))
                          for row in rows]
    return out


_IMPORT: list[Any] = [None]
LOOP = asyncio.new_event_loop()


def _mask(value: Any) -> Any:
    """把 ``Site.lst_mod_date`` 的导入时默认值写成占位。"""
    if isinstance(value, dict):
        return {k: _mask(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_mask(v) for v in value]
    return IMPORT_TIME if value == _IMPORT[0] and value is not None else value


def _reset(engine: Any, seed: list[str]) -> None:
    from sqlalchemy import text  # noqa: PLC0415

    with engine.begin() as conn:
        for table in TABLES:
            conn.execute(text(f"TRUNCATE {table} RESTART IDENTITY"))
        for statement in seed:
            conn.execute(text(statement))


def _install_clock(state: dict[str, Any]) -> None:
    import datetime as dt  # noqa: PLC0415

    import app.db.oper.site as oper  # noqa: PLC0415

    class FakeDateTime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: ARG003
            return dt.datetime(*state["now"])

    oper.datetime = FakeDateTime  # type: ignore[attr-defined]


def child_repository(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    _setup(payload_["python_repo"], {})
    from sqlalchemy import text  # noqa: PLC0415

    from app.application.site import query as site_query  # noqa: PLC0415
    from app.application.site.contract import SiteMutation, SitePriorityMutation  # noqa: PLC0415
    from app.application.site.query import SiteQueryService  # noqa: PLC0415
    from app.application.site.throttle import site_request_config  # noqa: PLC0415
    from app.db.adapters.site import SessionSiteRepository, TransactionalSiteRepository  # noqa: PLC0415
    from app.db.models.site import Site  # noqa: PLC0415
    from app.db.models.siteuserdata import SiteUserData  # noqa: PLC0415
    from app.db.oper.site import SiteOper  # noqa: PLC0415

    _IMPORT[0] = Site.__table__.c.lst_mod_date.default.arg
    engine, factory, aengine, afactory = _engines(payload_["db_url"])
    state: dict[str, Any] = {"now": FIXED_LOCAL}
    _install_clock(state)

    class AsyncCtx:
        def __call__(self) -> Any:
            return afactory()

    repo = TransactionalSiteRepository(sync_session=factory, async_session=AsyncCtx())
    site_query.configure_site_query_service(SiteQueryService(repo))

    def run_async(fn: Any, commit: bool = False) -> Any:
        async def inner() -> Any:
            async with afactory() as session:
                result = await fn(SessionSiteRepository(session))
                if commit:
                    await session.commit()
                return result
        return LOOP.run_until_complete(inner())

    def window(args: dict[str, Any]) -> dict[str, Any]:
        return {k: args[k] for k in ("page", "count") if k in args}

    def filters(args: dict[str, Any]) -> dict[str, Any]:
        return {k: args[k] for k in ("is_active", "name", "site_ids", "domains") if k in args}

    slots: dict[str, Any] = {}

    def execute(name: str, args: dict[str, Any]) -> Any:  # noqa: C901, PLR0911, PLR0912
        if name == "mutation":
            return SiteMutation(args["values"]).to_payload()
        if name == "add":
            return _plain(repo.add(SiteMutation(args["values"])))
        if name == "create":
            return run_async(lambda r: r.stage_create(SiteMutation(args["values"])), commit=True)
        if name == "update":
            return _plain(repo.update(args["site_id"], SiteMutation(args["values"])))
        if name == "stage_update":
            return run_async(lambda r: r.stage_update(args["site_id"], SiteMutation(args["values"])), commit=True)
        if name == "delete":
            return run_async(lambda r: r.stage_delete(args["site_id"]), commit=True)
        if name == "priorities":
            items = tuple(SitePriorityMutation(site_id=i, priority=p) for i, p in args["items"])
            return run_async(lambda r: r.stage_priorities(items), commit=True)
        if name == "reset":
            return run_async(lambda r: r.stage_reset(), commit=True)
        if name == "get":
            return _plain(repo.get(args["site_id"]))
        if name == "get_by_domain":
            return _plain(repo.get_by_domain(args["domain"]))
        if name == "get_by_name":
            return _plain(run_async(lambda r: r.async_get_by_name(args["name"])))
        if name == "list":
            return sorted(_plain(repo.list()), key=lambda s: s["id"])
        if name == "list_active":
            return sorted(_plain(repo.list_active()), key=lambda s: s["id"])
        if name == "list_ordered":
            return _plain(run_async(lambda r: r.async_list_order_by_pri(**filters(args), **window(args))))
        if name == "count_sites":
            return run_async(lambda r: r.async_count_sites(**filters(args)))
        if name == "domains_by_ids":
            return sorted(repo.get_domains_by_ids(args["ids"]))
        if name == "update_cookie":
            return _plain(repo.update_cookie(args["domain"], args["cookie"]))
        if name == "update_rss":
            return _plain(repo.update_rss(args["domain"], args["rss"]))
        if name == "snapshot":
            slots[args["slot"]] = repo.get(args["site_id"])
            return _plain(slots[args["slot"]])
        if name == "update_rss_if_unchanged":
            return _plain(repo.update_rss_if_unchanged(slots[args["slot"]], args["rss"]))
        if name == "sql":
            with engine.begin() as conn:
                conn.execute(text(args["sql"]))
            return None
        if name == "update_userdata":
            from app.application.site.contract import SiteUserDataMutation  # noqa: PLC0415

            state["now"] = tuple(args["now"])
            return _plain(repo.update_userdata(args["domain"], args["name"], SiteUserDataMutation(args["payload"])))
        if name == "userdata_by_domain":
            return _plain(run_async(lambda r: r.async_get_userdata_by_domain(
                args["domain"], args.get("workdate"), **window(args))))
        if name == "count_userdata":
            return run_async(lambda r: r.async_count_userdata_by_domain(args["domain"], args.get("workdate")))
        if name == "userdata_latest":
            return _plain(run_async(lambda r: r.async_get_userdata_latest(**window(args))))
        if name == "count_userdata_latest":
            return run_async(lambda r: r.async_count_userdata_latest())
        if name == "userdata_by_date":
            return sorted(_plain([_plain_userdata(u) for u in SiteOper(db=factory()).get_userdata_by_date(args["date"])]),
                          key=lambda u: u["id"])
        if name == "delete_userdata_before":
            with factory() as session:
                deleted = SiteUserData.delete_before(session, args["before_day"], args["limit"])
                session.commit()
            return deleted
        if name == "icon":
            return _plain(run_async(lambda r: r.async_get_icon_by_domain(args["domain"])))
        if name == "update_icon":
            return repo.update_icon(args["name"], args["domain"], args["url"], args["base64"])
        if name == "statistic":
            return _plain(run_async(lambda r: r.async_get_statistic_by_domain(args["domain"])))
        if name == "list_statistics":
            return _plain(run_async(lambda r: r.async_list_statistics(**window(args))))
        if name == "count_statistics":
            return run_async(lambda r: r.async_count_statistics())
        if name == "success":
            state["now"] = tuple(args["now"])
            return repo.success(args["domain"], args["seconds"])
        if name == "fail":
            state["now"] = tuple(args["now"])
            return repo.fail(args["domain"])
        if name == "site_request_config":
            return site_request_config(args["url"], args["site_id"])
        raise ValueError(name)

    scenarios = []
    for scenario in repository_scenarios():
        _reset(engine, scenario["seed"])
        slots.clear()
        state["now"] = FIXED_LOCAL
        steps = []
        for step in scenario["steps"]:
            try:
                result: Any = {"value": execute(step["op"], step["args"])}
            except Exception as err:  # noqa: BLE001
                result = _error(err)
            steps.append({**step, "result": _mask(_plain(result))})
        scenarios.append({"name": scenario["name"], "seed": scenario["seed"], "steps": steps,
                          "tables": _tables(engine)})
    engine.dispose()
    LOOP.run_until_complete(aengine.dispose())
    return {"scenarios": scenarios, "fixed_local": list(FIXED_LOCAL)}


def _plain_userdata(record: Any) -> dict[str, Any]:
    from app.db.adapters.site import _project_userdata  # noqa: PLC0415

    return _plain(_project_userdata(record))


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    system_config: dict[str, Any] = {}
    _setup(payload_["python_repo"], system_config)
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies import site as site_deps  # noqa: PLC0415
    from app.api.endpoints import site as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.site.mutation import SiteMutationCommand  # noqa: PLC0415
    from app.application.site.protocol import site_domain  # noqa: PLC0415
    from app.application.site.query import SiteQueryService  # noqa: PLC0415
    from app.db.adapters.site import SessionSiteRepository  # noqa: PLC0415
    from app.db.models.site import Site  # noqa: PLC0415
    from app.db.uow import SqlAlchemyAsyncUnitOfWork  # noqa: PLC0415
    from app.foundation import url as url_tools  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415

    _IMPORT[0] = Site.__table__.c.lst_mod_date.default.arg
    engine, _factory, aengine, afactory = _engines(payload_["db_url"])
    state: dict[str, Any] = {"auth_level": 2, "events": []}

    async def query_service():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with afactory() as session:
            yield SiteQueryService(repository=SessionSiteRepository(session))

    async def indexer_loader(domain: str) -> Any:
        return INDEXERS.get(domain)

    def recorder(kind: str) -> Any:
        async def publish(data: dict[str, Any]) -> None:
            state["events"].append({"event": kind, "data": data})
        return publish

    def normalize_url(value: str) -> str:
        scheme, netloc = url_tools.split_netloc(value)
        return f"{scheme}://{netloc}/"

    async def mutation_command():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with afactory() as session:
            yield SiteMutationCommand(
                repository=SessionSiteRepository(session), unit_of_work=SqlAlchemyAsyncUnitOfWork(session),
                auth_level_provider=lambda: state["auth_level"], indexer_loader=indexer_loader,
                domain_extractor=site_domain, url_normalizer=normalize_url,
                publish_updated=recorder("site.updated"), publish_deleted=recorder("site.deleted"))

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return SimpleNamespace(is_active=True, notification_identity=data["name"], **data)

    principal.__annotations__ = {"request": Request}

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                            purpose="authentication")

    token.__annotations__ = {"request": Request}

    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/site")
    app.dependency_overrides[auth_deps.get_current_active_user] = principal
    app.dependency_overrides[auth_deps.get_current_active_user_async] = principal
    app.dependency_overrides[access.verify_token] = token
    app.dependency_overrides[site_deps.get_site_query_service] = query_service
    app.dependency_overrides[site_deps.get_site_mutation_command] = mutation_command
    client = TestClient(app, raise_server_exceptions=False)

    headers_of_interest = ("x-total-count", "x-result-count", "x-page", "x-page-size")
    scenarios = []
    for scenario in api_requests():
        _reset(engine, scenario["seed"])
        system_config.clear()
        system_config.update(scenario["system_config"])
        state["auth_level"] = scenario["auth_level"]
        exchanges = []
        for request in scenario["requests"]:
            state["events"] = []
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "raw" in request:
                kwargs["content"] = request["raw"].encode()
                kwargs["headers"]["content-type"] = "application/json"
            elif "body" in request:
                kwargs["content"] = json.dumps(request["body"], ensure_ascii=False).encode()
                kwargs["headers"]["content-type"] = "application/json"
            if "query" in request:
                kwargs["params"] = request["query"]
            response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
            exchanges.append({"request": request, "response": {
                "status": response.status_code,
                "headers": {h: response.headers[h] for h in headers_of_interest if h in response.headers},
                "text": response.text, "json": response.json()}, "events": state["events"]})
        scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges,
                          "tables": _tables(engine)})
    engine.dispose()
    return {"principals": PRINCIPALS, "indexers": INDEXERS, "scenarios": scenarios}


def _execute(url: str, sql: str) -> None:
    import psycopg2  # noqa: PLC0415

    conn = psycopg2.connect(url)
    try:
        conn.autocommit = True
        with conn.cursor() as cursor:
            cursor.execute(sql)
    finally:
        conn.close()


def _with_database(pg_url: str, prefix: str, func: Any) -> Any:
    """建随机命名的一次性库并按基线结构建表，执行后强制删除（同 #52 导出脚本，驱动用 psycopg2）。"""
    import secrets  # noqa: PLC0415
    from urllib.parse import urlsplit, urlunsplit  # noqa: PLC0415

    name = f"{prefix}_{os.getpid()}_{secrets.token_hex(4)}"
    _execute(pg_url, f'CREATE DATABASE "{name}" TEMPLATE template0 ENCODING \'UTF8\'')
    try:
        parts = urlsplit(pg_url)
        target = urlunsplit((parts.scheme, parts.netloc, "/" + name, parts.query, parts.fragment))
        _execute(target, (SCRIPTS.parent / "contracts" / "schema" / "baseline.sql").read_text(encoding="utf-8"))
        return func(target, transfer._pg_env(pg_url, name))  # noqa: SLF001
    finally:
        _execute(pg_url, f'DROP DATABASE IF EXISTS "{name}" WITH (FORCE)')


CHILDREN = {"domain": child_domain, "throttle": child_throttle, "repository": child_repository, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t60")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001

    domain = transfer._run_child("domain", python_repo)  # noqa: SLF001
    transfer._write(output / "domain.json", {"meta": meta({"cases": len(domain["cases"])}), **domain})  # noqa: SLF001
    throttle = transfer._run_child("throttle", python_repo)  # noqa: SLF001
    transfer._write(output / "throttle.json", {"meta": meta({  # noqa: SLF001
        "limiter_steps": len(throttle["limiter"]), "site_steps": len(throttle["site"]),
        "clock": "单调时钟从 1000.0 起由 advance 推进；墙上时钟固定为 fixed_local（Asia/Shanghai）"}), **throttle})

    def run(mode: str) -> Any:
        return _with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, env))

    repository = run("repository")
    steps = sum(len(s["steps"]) for s in repository["scenarios"])
    transfer._write(output / "repository.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(repository["scenarios"]), "steps": steps,
        "normalization": {"import_time": f"Site.lst_mod_date 的模型默认值写成 {IMPORT_TIME}"}}), **repository})
    api = run("api")
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(api["scenarios"]), "exchanges": exchanges,
        "normalization": {"import_time": f"Site.lst_mod_date 的模型默认值写成 {IMPORT_TIME}"}}), **api})
    print(f"domain {len(domain['cases'])} 例，throttle {len(throttle['limiter']) + len(throttle['site'])} 步，"
          f"repository {steps} 步，api {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
