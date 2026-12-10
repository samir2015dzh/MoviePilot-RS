"""
校验 contracts/ 下的契约基准：JSON 可解析、元数据来源一致且不是脏工作区、结构基线文件齐全；
并校验 docs/api-coverage.json（已实现接口清单）与 contracts/openapi/routes.json 一致。

来源提交按顶层目录分组校验：同一目录（如 openapi、corpus、config）内的 JSON 必须来自同一提交，
不同目录可以来自不同提交（各自在 contracts/README.md 中登记）。

只用标准库，CI 的 contracts 任务直接用系统 python3 运行。
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "contracts"
COVERAGE = ROOT.parent / "docs" / "api-coverage.json"


def _meta(document: dict) -> dict:
    """取出导出元数据：openapi.json 在 x-moviepilot-export，其余在 meta。"""
    return document.get("x-moviepilot-export") or document.get("meta") or {}


def _check_coverage() -> list[str]:
    """docs/api-coverage.json：清单内的接口都在 routes.json 里，排序去重，统计与清单一致。"""
    errors: list[str] = []
    routes_file = ROOT / "openapi" / "routes.json"
    if not COVERAGE.is_file():
        return ["缺少 docs/api-coverage.json"]
    if not routes_file.is_file():
        return ["缺少 contracts/openapi/routes.json"]
    coverage = json.loads(COVERAGE.read_text(encoding="utf-8"))
    routes = json.loads(routes_file.read_text(encoding="utf-8")).get("routes") or []
    openapi = json.loads((ROOT / "openapi" / "openapi.json").read_text(encoding="utf-8"))
    known = {f"{route['method']} {route['path']}" for route in routes}
    implemented = coverage.get("implemented") or []
    meta = coverage.get("meta") or {}
    summary = coverage.get("summary") or {}
    if meta.get("routes_sha") != _meta(openapi).get("git", {}).get("sha"):
        errors.append("docs/api-coverage.json 的 routes_sha 与 contracts/openapi 来源提交不符")
    if implemented != sorted(set(implemented)):
        errors.append("docs/api-coverage.json 的 implemented 未排序或有重复")
    unknown = sorted(set(implemented) - known)
    if unknown:
        errors.append(f"docs/api-coverage.json 中有 routes.json 没有的接口：{unknown}")
    if summary.get("total") != len(routes) or summary.get("implemented") != len(implemented):
        errors.append("docs/api-coverage.json 的 summary 计数与清单不符")
    by_prefix = summary.get("by_prefix") or {}
    if sum(pair[1] for pair in by_prefix.values()) != len(routes) or sum(
        pair[0] for pair in by_prefix.values()
    ) != len(implemented):
        errors.append("docs/api-coverage.json 的 by_prefix 合计与清单不符")
    return errors


def main() -> int:
    errors: list[str] = []
    shas: dict[str, set[str]] = {}
    files = sorted(ROOT.rglob("*.json"))
    if not files:
        errors.append("contracts/ 下没有 JSON 文件")
    for path in files:
        name = path.relative_to(ROOT.parent)
        try:
            document = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            errors.append(f"{name}: 无法解析：{exc}")
            continue
        git = _meta(document).get("git") or {}
        group = path.relative_to(ROOT).parts[0]
        if not git.get("sha"):
            errors.append(f"{name}: 缺少来源 git sha")
        else:
            shas.setdefault(group, set()).add(git["sha"])
        if git.get("dirty") is not False:
            errors.append(f"{name}: 来源工作区不干净或未记录 dirty")
    for group, group_shas in sorted(shas.items()):
        if len(group_shas) > 1:
            errors.append(f"contracts/{group} 的 JSON 产物来自不同提交：{sorted(group_shas)}")

    config_fields = ROOT / "config" / "fields.json"
    if config_fields.is_file():
        document = json.loads(config_fields.read_text(encoding="utf-8"))
        fields = document.get("fields") or []
        if document.get("meta", {}).get("count") != len(fields):
            errors.append("config/fields.json 的 meta.count 与字段数不符")
        names = [field.get("name") for field in fields]
        if len(set(names)) != len(names):
            errors.append("config/fields.json 有重复字段名")

    for name in ("cases.json", "rotation.json"):
        log_file = ROOT / "log" / name
        if log_file.is_file():
            document = json.loads(log_file.read_text(encoding="utf-8"))
            cases = document.get("cases") or []
            if document.get("meta", {}).get("count") != len(cases):
                errors.append(f"log/{name} 的 meta.count 与场景数不符")
            if not document.get("meta", {}).get("timezone"):
                errors.append(f"log/{name} 缺少导出时区")

    events_file = ROOT / "events" / "events.json"
    if events_file.is_file():
        document = json.loads(events_file.read_text(encoding="utf-8"))
        contracts = document.get("contracts") or []
        if document.get("meta", {}).get("count") != len(contracts):
            errors.append("events/events.json 的 meta.count 与契约数不符")
        members = len(document.get("event_types") or []) + len(document.get("chain_event_types") or [])
        if members != len(contracts):
            errors.append("events/events.json 的事件成员数与契约数不符")

    store_file = ROOT / "outbox" / "store.json"
    if store_file.is_file():
        document = json.loads(store_file.read_text(encoding="utf-8"))
        if len(document.get("ops") or []) != len(document.get("results") or []):
            errors.append("outbox/store.json 的操作数与结果数不符")
        if not document.get("meta", {}).get("t0"):
            errors.append("outbox/store.json 缺少时间原点 meta.t0")

    fsworker_file = ROOT / "fsworker" / "protocol.json"
    if fsworker_file.is_file():
        document = json.loads(fsworker_file.read_text(encoding="utf-8"))
        if document.get("meta", {}).get("count") != len(document.get("output") or []):
            errors.append("fsworker/protocol.json 的 meta.count 与输出行数不符")

    triggers_file = ROOT / "scheduler" / "triggers.json"
    if triggers_file.is_file():
        document = json.loads(triggers_file.read_text(encoding="utf-8"))
        for case in document.get("cron") or []:
            if len(case.get("zoneinfo") or []) != case.get("count") or len(case.get("pytz") or []) != case.get("count"):
                errors.append(f"scheduler/triggers.json 中 {case.get('expr')} 的触发序列长度与 count 不符")

    api_static = ROOT / "api" / "static.json"
    if api_static.is_file():
        document = json.loads(api_static.read_text(encoding="utf-8"))
        specs = (document.get("settings") or {}).get("specs") or []
        keys = [spec.get("key") for spec in specs]
        if not keys or len(set(keys)) != len(keys):
            errors.append("api/static.json 的设置契约为空或有重复键")
        if not (document.get("modules") or {}).get("modules"):
            errors.append("api/static.json 缺少模块目录")

    sort_cases_file = ROOT / "sort" / "cases.json"
    if sort_cases_file.is_file():
        document = json.loads(sort_cases_file.read_text(encoding="utf-8"))
        counts = (document.get("meta") or {}).get("counts") or {}
        for section in (
            "sort_cases",
            "free_string_cases",
            "pub_minutes_cases",
            "match_season_episodes_cases",
        ):
            if counts.get(section) != len(document.get(section) or []):
                errors.append(f"sort/cases.json 的 meta.counts.{section} 与实际条目数不符")
        if not (document.get("meta") or {}).get("fixed_now"):
            errors.append("sort/cases.json 缺少固定参考时间 meta.fixed_now")

    for name in ("scenarios.json", "module.json"):
        qb_file = ROOT / "qbittorrent" / name
        if qb_file.is_file():
            document = json.loads(qb_file.read_text(encoding="utf-8"))
            scenarios = document.get("scenarios") or []
            meta = document.get("meta") or {}
            if not scenarios or meta.get("count") != len(scenarios):
                errors.append(f"qbittorrent/{name} 的 meta.count 与场景数不符")
            ids = [scenario.get("id") for scenario in scenarios]
            if len(set(ids)) != len(ids):
                errors.append(f"qbittorrent/{name} 有重复场景 id")
            credentials = (meta.get("normalization") or {}).get("credentials") or {}
            if credentials.get("username") != "admin" or credentials.get("password") != "test-password":
                errors.append(f"qbittorrent/{name} 未记录固定测试凭据")
            for scenario in scenarios:
                if not scenario.get("steps") and "raised" not in (scenario.get("init") or {}):
                    errors.append(f"qbittorrent/{name} 的场景 {scenario.get('id')} 没有调用步骤")
                for exchange in scenario.get("exchanges") or []:
                    request = exchange.get("request") or {}
                    if "status" not in (exchange.get("response") or {}) or not request.get("method"):
                        errors.append(f"qbittorrent/{name} 的场景 {scenario.get('id')} 有不完整的请求记录")
                        break
    qb_units = ROOT / "qbittorrent" / "units.json"
    if qb_units.is_file():
        document = json.loads(qb_units.read_text(encoding="utf-8"))
        for section in (
            "parse_address",
            "site_cookies",
            "normalize_torrent_state",
            "normalize_query_status",
            "normalize_path",
            "normalize_return_path",
            "format_compact_size",
            "format_duration",
            "parse_add_torrent_response",
        ):
            if not document.get(section):
                errors.append(f"qbittorrent/units.json 缺少 {section} 样例")

    for name in ("scenarios.json", "module.json"):
        emby_file = ROOT / "emby" / name
        if emby_file.is_file():
            document = json.loads(emby_file.read_text(encoding="utf-8"))
            scenarios = document.get("scenarios") or []
            meta = document.get("meta") or {}
            if not scenarios or meta.get("count") != len(scenarios):
                errors.append(f"emby/{name} 的 meta.count 与场景数不符")
            ids = [scenario.get("id") for scenario in scenarios]
            if len(set(ids)) != len(ids):
                errors.append(f"emby/{name} 有重复场景 id")
            credentials = (meta.get("normalization") or {}).get("credentials") or {}
            if credentials.get("apikey") != "emby-test-api-key-0000":
                errors.append(f"emby/{name} 未记录固定测试 API 密钥")
            for scenario in scenarios:
                if not scenario.get("steps"):
                    errors.append(f"emby/{name} 的场景 {scenario.get('id')} 没有调用步骤")
                for exchange in scenario.get("exchanges") or []:
                    request = exchange.get("request") or {}
                    if (
                        "status" not in (exchange.get("response") or {})
                        or not request.get("method")
                        or "query" not in request
                        or "Host" not in (request.get("headers") or {})
                    ):
                        errors.append(f"emby/{name} 的场景 {scenario.get('id')} 有不完整的请求记录")
                        break
                    if "127.0.0.1:<" not in request["headers"]["Host"]:
                        errors.append(f"emby/{name} 的场景 {scenario.get('id')} 访问了非本地模拟服务")
                        break
    emby_units = ROOT / "emby" / "units.json"
    if emby_units.is_file():
        document = json.loads(emby_units.read_text(encoding="utf-8"))
        counts = (document.get("meta") or {}).get("counts") or {}
        for section in (
            "format_emby_item",
            "from_provider_ids",
            "is_compatible",
            "episode_numbers",
            "query_params",
            "latest_watch_state",
            "standardize_base_url",
            "mediaserver_conf",
        ):
            if not document.get(section) or counts.get(section) != len(document.get(section) or []):
                errors.append(f"emby/units.json 缺少 {section} 样例或计数不符")

    errors.extend(_check_coverage())

    revision_file = ROOT / "schema" / "baseline.revision"
    baseline_file = ROOT / "schema" / "baseline.sql"
    if not revision_file.is_file() or not baseline_file.is_file():
        errors.append("缺少 contracts/schema/baseline.sql 或 baseline.revision")
    else:
        revision = revision_file.read_text(encoding="utf-8").strip()
        if not re.fullmatch(r"[0-9a-f]{12}", revision):
            errors.append(f"baseline.revision 不是 Alembic revision：{revision!r}")
        if "CREATE TABLE public.alembic_version" not in baseline_file.read_text(encoding="utf-8"):
            errors.append("baseline.sql 缺少 alembic_version 表")

    for error in errors:
        print(f"::error::{error}")
    if errors:
        return 1
    sources = "，".join(f"{group} {next(iter(group_shas))[:7]}" for group, group_shas in sorted(shas.items()))
    coverage = json.loads(COVERAGE.read_text(encoding="utf-8"))["summary"]
    print(f"契约基准检查通过：{len(files)} 个 JSON，来源提交：{sources}")
    print(f"接口覆盖：{coverage['implemented']}/{coverage['total']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
