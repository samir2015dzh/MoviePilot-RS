#!/usr/bin/env python3
"""
从 Python 版导出 API 型专站爬虫契约（工单 #64、#65）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_api_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/site_api \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres [--only haidan,colapt]

用例在 ``scripts/site_api_cases/<名称>.py``，每个文件提供 ``scenarios(h)``，``h`` 为本文件的 :class:`Helper`；
输出 ``<名称>.json``，另有 ``time.json``（日期文本规则，固定当前时间）。站点、凭据与响应都是合成的，站点 HTTP 换成按到达
顺序应答的替身，不访问网络；重试等待换成记录。运行环境与 ``export_site_access_contract.py`` 相同。场景种类：

- ``search``：``IndexerModule.async_search_torrents``，结果含站点观察（``raw_count``、``has_more``）与站点统计；
- ``connection``：``IndexerModule.test_site``；``supported`` 为假时结果为空；
- ``download``：``IndexerModule.parse_torrent_download_response``；
- ``restore``：``IndexerModule.restore_search_torrent``；
- ``page_size``：``IndexerModule.get_search_page_size``。

同一场景内多次调用共用站点额度与爬虫缓存，场景之间清空。Python 内部异常的文本（JSON 解码、属性与类型错误）写成占位
``<内部异常>``，这类文本不属于契约。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_site_api_contract.py"
SCRIPTS = Path(__file__).resolve().parent
CASES = SCRIPTS / "site_api_cases"
INTERNAL = "<内部异常>"


def _load(name: str, directory: Path = SCRIPTS) -> Any:
    spec = importlib.util.spec_from_file_location(name, directory / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access_contract = _load("export_site_access_contract")
site_contract = access_contract.site_contract
transfer = access_contract.transfer


class Helper:
    """用例文件使用的场景构造工具。"""

    FAIL = {"fail": True}
    BASE = access_contract.BASE

    reply = staticmethod(access_contract.reply)
    html = staticmethod(access_contract.html)

    @staticmethod
    def site(parser: str, **overrides: Any) -> dict[str, Any]:
        """合成站点：索引定义加上当前用户配置。值为 ``None`` 的项照样写出。"""
        return {"id": 1, "name": "合成站", "domain": access_contract.BASE, "parser": parser, "cookie": "uid=1; pass=x",
                "ua": "UA/1", "proxy": 0, "pri": 2, "downloader": "qb", **overrides}

    @staticmethod
    def calls(name: str, site: dict[str, Any], replies: list[Any], calls: list[dict[str, Any]]) -> dict[str, Any]:
        """同一站点连续搜索多次。"""
        return {"kind": "search", "name": name, "site": site, "replies": replies, "calls": calls}

    @staticmethod
    def search(name: str, site: dict[str, Any], *replies: Any, **call: Any) -> dict[str, Any]:
        """搜索一次；参数为 ``keyword``、``mtype``（movie/tv）、``cat``、``page``。"""
        return Helper.calls(name, site, list(replies), [call])

    @staticmethod
    def connection(name: str, site: dict[str, Any], *replies: Any, times: int = 1) -> dict[str, Any]:
        """连接检测。"""
        return {"kind": "connection", "name": name, "site": site, "replies": list(replies), "calls": [{}] * times}

    @staticmethod
    def download(name: str, params: dict[str, Any], status: int | None, payload: Any) -> dict[str, Any]:
        """解释换票响应。"""
        return {"kind": "download", "name": name, "calls": [{"params": params, "status": status, "payload": payload}]}

    @staticmethod
    def restore(name: str, site: dict[str, Any], record: dict[str, Any]) -> dict[str, Any]:
        """按检查点记录恢复候选。"""
        return {"kind": "restore", "name": name, "site": site, "calls": [record]}

    @staticmethod
    def page_size(site: dict[str, Any], *keywords: str | None) -> dict[str, Any]:
        """单页容量。"""
        return {"kind": "page_size", "name": "page_size", "site": site,
                "calls": [{"keyword": k} for k in (keywords or (None, "x"))]}


def _record(torrent: Any) -> dict[str, Any]:
    """种子记录；倍率字段声明为 ``float``，爬虫写入的整数统一成浮点数。"""
    fields = access_contract._torrent(torrent)  # noqa: SLF001
    for name in ("uploadvolumefactor", "downloadvolumefactor"):
        if fields.get(name) is not None:
            fields[name] = float(fields[name])
    return fields


def _internal(err: BaseException | None) -> bool:
    return isinstance(err, (AttributeError, TypeError, KeyError, IndexError)) or type(err).__name__ == "JSONDecodeError"


def child_cases(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = access_contract.Runtime(payload_)
    import asyncio  # noqa: PLC0415
    import time  # noqa: PLC0415

    import app.modules.indexer as indexer  # noqa: PLC0415
    from app.application.site.observation import capture_site_search_observation  # noqa: PLC0415
    from app.schemas.types import MediaType  # noqa: PLC0415

    module, mtypes = runtime.module, {None: None, "movie": MediaType.MOVIE, "tv": MediaType.TV}
    sleeps: list[float] = []

    async def async_sleep(seconds: float, *_args: Any) -> None:
        sleeps.append(seconds)

    asyncio.sleep, time.sleep = async_sleep, sleeps.append  # type: ignore[assignment]
    errors: list[BaseException] = []
    log_error = module._IndexerModule__log_search_error  # noqa: SLF001

    def record_error(site: dict[str, Any], error: Exception) -> None:
        errors.append(error)
        log_error(site, error)

    indexer.IndexerModule._IndexerModule__log_search_error = staticmethod(record_error)  # noqa: SLF001

    def attempt(fn: Any, *args: Any) -> Any:
        try:
            return {"value": fn(*args)}
        except Exception as err:  # noqa: BLE001
            return {"error": INTERNAL if _internal(err) else str(err)}

    def search(site: dict[str, Any], call: dict[str, Any]) -> Any:
        errors.clear()
        with capture_site_search_observation() as seen:
            torrents = site_contract.LOOP.run_until_complete(module.async_search_torrents(
                site=site, keyword=call.get("keyword"), mtype=mtypes[call.get("mtype")], cat=call.get("cat"),
                page=call.get("page", 0)))
        return {"torrents": [_record(t) for t in torrents], "attempted": seen.attempted,
                "outcome": seen.outcome, "error": INTERNAL if errors and _internal(errors[0]) else seen.error,
                "raw_count": seen.raw_count, "has_more": seen.has_more}

    def connection(site: dict[str, Any]) -> Any:
        result = module.test_site(site)
        return [result.success, result.message] if result.supported else None

    def restore(site: dict[str, Any], record: dict[str, Any]) -> Any:
        torrent = module.restore_search_torrent(site, record)
        return torrent and torrent.enclosure

    def clear_caches() -> None:
        """清空爬虫模块里的缓存（``cached`` 装饰的函数与 ``MemoryBackend`` 的全部区域）。"""
        for name, loaded in list(sys.modules.items()):
            if not name.startswith("app.modules.indexer.spider"):
                continue
            for owner in [loaded, *(v for v in vars(loaded).values() if isinstance(v, type) and v.__module__ == name)]:
                for value in list(vars(owner).values()):
                    value = getattr(value, "__func__", value)
                    if callable(clear := getattr(value, "cache_clear", None)):
                        clear()
                    elif type(value).__name__ == "MemoryBackend":
                        value.clear(region=None)

    cases = _load(payload_["case"], CASES)
    scenarios = []
    for scenario in cases.scenarios(Helper):
        runtime.reset(scenario)
        clear_caches()
        sleeps.clear()
        site, results = scenario.get("site") or {}, []
        for call in scenario["calls"]:
            results.append({
                "search": lambda c=call: search(site, c),
                "connection": lambda: attempt(connection, site),
                "download": lambda c=call: attempt(module.parse_torrent_download_response, c["params"], c["status"], c["payload"]),
                "restore": lambda c=call: attempt(restore, site, c),
                "page_size": lambda c=call: module.get_search_page_size(site, c["keyword"]),
            }[scenario["kind"]]())
        scenarios.append({**scenario, "results": access_contract._mask_time(results),  # noqa: SLF001
                          "requests": runtime.http.requests, "sleeps": list(sleeps), "statistics": runtime.statistics()})
    runtime.engine.dispose()
    return {"scenarios": scenarios, "site_user_agent": access_contract.SITE_UA, "user_agent": runtime.settings.USER_AGENT,
            "normal_user_agent": runtime.settings.NORMAL_USER_AGENT, "proxy": access_contract.PROXY,
            "timezone": transfer.TIMEZONE}


NOW = (2026, 3, 31, 10, 20, 30)
NORMALIZE = [
    None, "", 0, "2026-01-02 03:04:05", "2026-01-02 03:04", "2026-01-02", "2026/1/2 3:04:05", "2026.01.02", "2026-01-02T03:04:05Z",
    "2026-01-02T03:04:05.123456+08:00", "2026-01-02T03:04:05+0800", "2026-01-02 03:04:05 UTC", "20260102", "20260102T030405",
    "Fri, 02 Jan 2026 03:04:05 GMT", "Fri, 02 Jan 2026 03:04:05 +0800", "2 January 2026", "Jan 2, 2026", "Jan 2 2026, 03:04",
    "Sept 2, 2026", "1767225600", 1767225600, "1767225600123", "1767225600123456", "12345", "刚刚", "just now", "Now", "今天",
    "昨天 08:00", "前天", "yesterday 7:05:09", "明天", "后天 1:02", "3 小时前", "1天2小时前", "2 days ago", "in 2 days", "2天后", "1个月前",
    "1 month ago", "an hour ago", "a year ago", "3个月 2天 前", "2 weeks and 1 day ago", "90分钟前", "3 minx ago",
    "2025年09月30日 12:30:00", "9月30日", "9月30日 12时30分", "2月30日", "9月30日 abc", "未知", "January", "0000-00-00 00:00:00",
    "2026-02-30", "  2026-01-02   03:04:05 ", "99999999999999999999",
    "Thursday 1st January 2026 03:04:05 AM", "Friday 2nd January 2026 12:04:05 PM", "3rd Jan 2026 12:04 am", "January 24th, 2026 3:04 PM",
    "Friday, January 2, 2026", "02-Jan-2026 03:04:05", "2026-01-02 03:04:05 PM", "2026-01-02 13:04 PM", "2 Foo 2026", "Foo 2, 2026",
]
TIMESTAMPS = [None, "", "1767225600", 1767225600, 1767225600.9, "2026-01-02 03:04:05", "-1", 0, "0", "x", "99999999999999999999"]


def child_time(payload_: dict[str, Any]) -> dict[str, Any]:
    access_contract._setup(payload_["python_repo"])  # noqa: SLF001
    import datetime  # noqa: PLC0415

    from app.foundation import temporal  # noqa: PLC0415

    temporal._now = lambda: datetime.datetime(*NOW)  # noqa: SLF001
    return {"now": list(NOW), "timezone": transfer.TIMEZONE,
            "normalize": [{"value": v, "result": temporal.normalize_datetime(v)} for v in NORMALIZE],
            "timestamps": [{"value": v, "result": temporal.format_timestamp(v)} for v in TIMESTAMPS]}


CHILDREN = {"cases": child_cases, "time": child_time}


def main() -> int:
    names = sorted(p.stem for p in CASES.glob("*.py"))
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t64")
    parser.add_argument("--only", help="逗号分隔的用例名称，默认全部")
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
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    selected = args.only.split(",") if args.only else [*names, "time"]

    def export(name: str) -> str:
        if name == "time":
            data = transfer._run_child("time", python_repo)  # noqa: SLF001
            items = len(data["normalize"]) + len(data["timestamps"])
        else:
            data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
                "cases", python_repo, {"db_url": url, "case": name}, env))
            items = len(data["scenarios"])
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{name}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        return f"{name}：{items} 项"

    with ThreadPoolExecutor(4) as pool:
        for line in pool.map(export, selected):
            print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
