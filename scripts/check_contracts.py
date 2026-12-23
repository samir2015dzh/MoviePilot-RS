"""
校验 contracts/ 下的契约基准：JSON 可解析、元数据来源一致且不是脏工作区、结构基线文件齐全；
并校验 docs/api-coverage.json（已实现接口清单）与 contracts/openapi/routes.json 一致；
tmdb/、fanart/、douban/、recognition/ 的场景录制只含假密钥且引用的素材齐全。

来源提交按顶层目录分组校验：同一目录（如 openapi、corpus、config）内的 JSON 必须来自同一提交，
不同目录可以来自不同提交（各自在 contracts/README.md 中登记）。

只用标准库，CI 的 contracts 任务直接用系统 python3 运行。
"""

import hashlib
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


NOTIFY_SCENARIO_FILES = (
    "wechat/client.json",
    "wechat/parse.json",
    "telegram/client.json",
    "telegram/parse.json",
    "wechatclawbot/client.json",
    "wechatclawbot/parse.json",
)


def _check_notify() -> list[str]:
    """消息渠道契约（工单 #39）：场景数、请求数与 mock 响应全部用完。"""
    errors: list[str] = []
    base = ROOT / "notify"
    if not base.is_dir():
        return errors
    for rel in NOTIFY_SCENARIO_FILES:
        path = base / rel
        if not path.is_file():
            errors.append(f"缺少 contracts/notify/{rel}")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if meta.get("generator") != "scripts/export_notify_contract.py":
            errors.append(f"notify/{rel} 的 meta.generator 不是 scripts/export_notify_contract.py")
        if meta.get("count") != len(scenarios) or not scenarios:
            errors.append(f"notify/{rel} 的 meta.count 与场景数不符或为空")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"notify/{rel} 有重复场景名")
        if meta.get("requests") != sum(len(scenario.get("requests") or []) for scenario in scenarios):
            errors.append(f"notify/{rel} 的 meta.requests 与请求总数不符")
        for scenario in scenarios:
            if scenario.get("unused_responses") != 0:
                errors.append(f"notify/{rel} 场景 {scenario.get('name')} 有未用的 mock 响应")
            if len(scenario.get("outcomes") or []) != len(scenario.get("steps") or []):
                errors.append(f"notify/{rel} 场景 {scenario.get('name')} 的结果数与步骤数不符")
    crypto_file = base / "wechat" / "crypto.json"
    if crypto_file.is_file():
        document = json.loads(crypto_file.read_text(encoding="utf-8"))
        counts = (document.get("meta") or {}).get("counts") or {}
        for section in ("sha1", "pkcs7", "encrypt", "decrypt", "verify_url", "invalid_keys"):
            if not counts.get(section) or counts.get(section) != len(document.get(section) or []):
                errors.append(f"notify/wechat/crypto.json 的 meta.counts.{section} 与实际条目数不符")
    else:
        errors.append("缺少 contracts/notify/wechat/crypto.json")
    telegram_client = base / "telegram" / "client.json"
    if telegram_client.is_file() and not json.loads(telegram_client.read_text(encoding="utf-8")).get("markdown"):
        errors.append("notify/telegram/client.json 缺少 markdown 对照表")
    return errors


def _check_storage() -> list[str]:
    """storage/：本地存储场景数与步数、接口场景的请求数与 meta 一致，每步有结果、每个请求有响应。"""
    errors: list[str] = []
    local_file = ROOT / "storage" / "local.json"
    if local_file.is_file():
        document = json.loads(local_file.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if meta.get("count") != len(scenarios):
            errors.append("storage/local.json 的 meta.count 与场景数不符")
        if meta.get("steps") != sum(len(scenario.get("steps") or []) for scenario in scenarios):
            errors.append("storage/local.json 的 meta.steps 与步数不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append("storage/local.json 有重复场景名")
        modes = meta.get("modes") or []
        for scenario in scenarios:
            results = scenario.get("results") or {}
            for mode in modes:
                if len(results.get(mode) or []) != len(scenario.get("steps") or []):
                    errors.append(f"storage/local.json 中 {scenario.get('name')} 的 {mode} 结果数与步数不符")
    api_file = ROOT / "storage" / "api.json"
    if api_file.is_file():
        document = json.loads(api_file.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if meta.get("count") != len(scenarios):
            errors.append("storage/api.json 的 meta.count 与场景数不符")
        if meta.get("requests") != sum(len(scenario.get("requests") or []) for scenario in scenarios):
            errors.append("storage/api.json 的 meta.requests 与请求数不符")
        for scenario in scenarios:
            if len(scenario.get("requests") or []) != len(scenario.get("responses") or []):
                errors.append(f"storage/api.json 中 {scenario.get('name')} 的请求数与响应数不符")
    units_file = ROOT / "storage" / "units.json"
    if units_file.is_file():
        document = json.loads(units_file.read_text(encoding="utf-8"))
        for section in ("transtype", "constants", "temp_names", "uris", "storage_configs", "mimetypes"):
            if not document.get(section):
                errors.append(f"storage/units.json 缺少 {section}")
    return errors


def _check_naming() -> list[str]:
    """naming/：五个文件齐全，条目数与 meta 一致，接口场景每个请求都有响应与识别调用记录。"""
    errors: list[str] = []
    base = ROOT / "naming"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("context", "render", "directory", "target", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/naming/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    context = documents.get("context")
    if context is not None:
        cases = context.get("cases") or []
        if (context.get("meta") or {}).get("count") != len(cases) or not cases:
            errors.append("naming/context.json 的 meta.count 与用例数不符")
        if not context.get("templates"):
            errors.append("naming/context.json 缺少 templates")
    render = documents.get("render")
    if render is not None:
        meta = render.get("meta") or {}
        renders = render.get("renders") or []
        contexts = render.get("contexts") or {}
        if meta.get("templates") != len(renders) or meta.get("contexts") != len(contexts):
            errors.append("naming/render.json 的 meta.templates/contexts 与条目数不符")
        for item in renders:
            if len(item.get("results") or {}) != len(contexts):
                errors.append(f"naming/render.json 中模板 {item.get('name')} 的结果数与上下文数不符")
        for section in ("rename_path", "within_root"):
            if meta.get(section) != len(render.get(section) or []):
                errors.append(f"naming/render.json 的 meta.{section} 与条目数不符")
    directory = documents.get("directory")
    if directory is not None:
        for section in ("directories", "resolve", "library_path", "download_path", "directory_category",
                        "dest_path", "get_dir", "by_save_path", "by_task_path", "media_root"):
            if not directory.get(section):
                errors.append(f"naming/directory.json 缺少 {section}")
    target = documents.get("target")
    if target is not None:
        meta = target.get("meta") or {}
        if meta.get("count") != len(target.get("cases") or []):
            errors.append("naming/target.json 的 meta.count 与用例数不符")
        if meta.get("subtitles") != len(target.get("subtitles") or []):
            errors.append("naming/target.json 的 meta.subtitles 与条目数不符")
        if not target.get("disc_names") or not target.get("defaults"):
            errors.append("naming/target.json 缺少 disc_names 或 defaults")
    api = documents.get("api")
    if api is not None:
        meta = api.get("meta") or {}
        scenarios = (api.get("scenarios") or []) + (api.get("rename_scenarios") or [])
        if meta.get("count") != len(scenarios):
            errors.append("naming/api.json 的 meta.count 与场景数不符")
        if meta.get("requests") != sum(len(scenario.get("requests") or []) for scenario in scenarios):
            errors.append("naming/api.json 的 meta.requests 与请求数不符")
        for scenario in scenarios:
            responses = scenario.get("responses") or []
            if len(scenario.get("requests") or []) != len(responses):
                errors.append(f"naming/api.json 中 {scenario.get('name')} 的请求数与响应数不符")
            if any("calls" not in response for response in responses):
                errors.append(f"naming/api.json 中 {scenario.get('name')} 缺少识别调用记录")
        for scenario in api.get("rename_scenarios") or []:
            if "after" not in scenario:
                errors.append(f"naming/api.json 中 {scenario.get('name')} 缺少执行后的目录树")
    return errors


def _check_classification() -> list[str]:
    """classification/：六个文件齐全，各节条目数与 meta 一致，识别链与接口场景的记录完整。"""
    errors: list[str] = []
    base = ROOT / "classification"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("vocabulary", "domain", "legacy", "execution", "chain", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/classification/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    sections = {
        "vocabulary": ("standard_fields",),
        "domain": ("schema", "validation", "evaluation", "facts"),
        "legacy": ("migrations", "resolve", "extension_facts", "discard_removed_source_fallbacks", "projections"),
        "execution": ("finalize", "enrich"),
    }
    for name, keys in sections.items():
        document = documents.get(name)
        if document is None:
            continue
        meta = document.get("meta") or {}
        for key in keys:
            if not document.get(key) or meta.get(key) != len(document.get(key) or []):
                errors.append(f"classification/{name}.json 的 meta.{key} 与条目数不符")
    vocabulary = documents.get("vocabulary")
    if vocabulary is not None:
        for key in ("value_type_operators", "limits", "default_policy", "country_options"):
            if not vocabulary.get(key):
                errors.append(f"classification/vocabulary.json 缺少 {key}")
    chain = documents.get("chain")
    if chain is not None:
        meta = chain.get("meta") or {}
        scenarios = chain.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("classification/chain.json 的 meta.scenarios 与场景数不符")
        if meta.get("calls") != sum(len(scenario.get("calls") or []) for scenario in scenarios):
            errors.append("classification/chain.json 的 meta.calls 与调用数不符")
        for scenario in scenarios:
            if len(scenario.get("calls") or []) != len(scenario.get("results") or []):
                errors.append(f"classification/chain.json 中 {scenario.get('name')} 的调用数与结果数不符")
            if "warnings" not in scenario or "requests" not in scenario:
                errors.append(f"classification/chain.json 中 {scenario.get('name')} 缺少请求或告警记录")
    api = documents.get("api")
    if api is not None:
        meta = api.get("meta") or {}
        scenarios = api.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("classification/api.json 的 meta.scenarios 与场景数不符")
        if meta.get("requests") != sum(len(scenario.get("exchanges") or []) for scenario in scenarios):
            errors.append("classification/api.json 的 meta.requests 与请求数不符")
        for scenario in scenarios:
            if any("request" not in item or "response" not in item for item in scenario.get("exchanges") or []):
                errors.append(f"classification/api.json 中 {scenario.get('name')} 有缺少请求或响应的交换")
            if "state_after" not in scenario or "recognized" not in scenario:
                errors.append(f"classification/api.json 中 {scenario.get('name')} 缺少执行后的策略状态或识别调用记录")
    return errors


def _check_transfer_execution() -> list[str]:
    """transfer_execution/：四份文件齐全，各类用例数与 meta 一致，场景与接口组都有执行前后的表行。"""
    errors: list[str] = []
    base = ROOT / "transfer_execution"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("units", "repository", "scenarios", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/transfer_execution/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    units = documents.get("units")
    if units is not None:
        meta = units.get("meta") or {}
        for section in ("intents", "checkpoints", "overwrite_paths", "settlements", "history_facts"):
            if not units.get(section) or meta.get(section) != len(units.get(section) or []):
                errors.append(f"transfer_execution/units.json 缺少 {section} 样例或计数不符")
    repository = documents.get("repository")
    if repository is not None:
        meta = repository.get("meta") or {}
        sequences = repository.get("sequences") or []
        if not sequences or meta.get("sequences") != len(sequences):
            errors.append("transfer_execution/repository.json 的 meta.sequences 与序列数不符")
        if meta.get("operations") != sum(len(sequence.get("results") or []) for sequence in sequences):
            errors.append("transfer_execution/repository.json 的 meta.operations 与操作数不符")
        for sequence in sequences:
            if "seed" not in sequence or "tables" not in sequence:
                errors.append(f"transfer_execution/repository.json 中 {sequence.get('name')} 缺少执行前后的表行")
            if any("ok" not in item and "error" not in item for item in sequence.get("results") or []):
                errors.append(f"transfer_execution/repository.json 中 {sequence.get('name')} 有缺少结果的操作")
    scenarios = documents.get("scenarios")
    if scenarios is not None:
        meta = scenarios.get("meta") or {}
        items = scenarios.get("scenarios") or []
        if not items or meta.get("scenarios") != len(items):
            errors.append("transfer_execution/scenarios.json 的 meta.scenarios 与场景数不符")
        if meta.get("rounds") != sum(len(item.get("rounds") or []) for item in items):
            errors.append("transfer_execution/scenarios.json 的 meta.rounds 与轮次数不符")
        for item in items:
            if not all(key in item for key in ("seed", "tables", "files")):
                errors.append(f"transfer_execution/scenarios.json 中 {item.get('name')} 缺少表行或文件树")
    api = documents.get("api")
    if api is not None:
        meta = api.get("meta") or {}
        items = api.get("scenarios") or []
        if not items or meta.get("scenarios") != len(items):
            errors.append("transfer_execution/api.json 的 meta.scenarios 与场景数不符")
        if meta.get("exchanges") != sum(len(item.get("exchanges") or []) for item in items):
            errors.append("transfer_execution/api.json 的 meta.exchanges 与请求数不符")
        if not api.get("principals"):
            errors.append("transfer_execution/api.json 缺少鉴权用户")
        for item in items:
            if any("request" not in ex or "response" not in ex for ex in item.get("exchanges") or []):
                errors.append(f"transfer_execution/api.json 中 {item.get('name')} 有缺少请求或响应的交换")
            if "seed" not in item or "tables" not in item:
                errors.append(f"transfer_execution/api.json 中 {item.get('name')} 缺少请求前后的表行")
    return errors


def _check_history() -> list[str]:
    """history/：仓储与接口两份文件齐全，场景、步骤、请求与反馈用例数和 meta 一致，每个场景都有执行后的表快照。"""
    errors: list[str] = []
    base = ROOT / "history"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("repository", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/history/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    repository = documents.get("repository")
    if repository is not None:
        meta = repository.get("meta") or {}
        scenarios = repository.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("history/repository.json 的 meta.scenarios 与场景数不符")
        if meta.get("steps") != sum(len(scenario.get("steps") or []) for scenario in scenarios):
            errors.append("history/repository.json 的 meta.steps 与步骤数不符")
        feedback = repository.get("feedback") or {}
        if not feedback.get("classify") or meta.get("classify") != len(feedback.get("classify") or []):
            errors.append("history/repository.json 的 meta.classify 与反馈分类用例数不符")
        if not feedback.get("cleanup"):
            errors.append("history/repository.json 缺少反馈清理用例")
        for scenario in scenarios:
            if not scenario.get("steps") or "tables" not in scenario:
                errors.append(f"history/repository.json 中 {scenario.get('name')} 缺少步骤或执行后的表快照")
            if any("result" not in step for step in scenario.get("steps") or []):
                errors.append(f"history/repository.json 中 {scenario.get('name')} 有缺少结果的步骤")
    api = documents.get("api")
    if api is not None:
        meta = api.get("meta") or {}
        scenarios = api.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("history/api.json 的 meta.scenarios 与场景数不符")
        if meta.get("requests") != sum(len(scenario.get("exchanges") or []) for scenario in scenarios):
            errors.append("history/api.json 的 meta.requests 与请求数不符")
        if not api.get("principals"):
            errors.append("history/api.json 缺少鉴权用户")
        for scenario in scenarios:
            if any("request" not in item or "response" not in item for item in scenario.get("exchanges") or []):
                errors.append(f"history/api.json 中 {scenario.get('name')} 有缺少请求或响应的交换")
            if "tables" not in scenario or "tree" not in scenario:
                errors.append(f"history/api.json 中 {scenario.get('name')} 缺少执行后的表快照或目录树")
    return errors


def _check_transfer() -> list[str]:
    """transfer/：五份文件齐全，用例、操作与登记数和 meta 一致，每步都有结果，回放记录完整。"""
    errors: list[str] = []
    base = ROOT / "transfer"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("models", "admission", "recovery", "planning", "replay"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/transfer/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    models = documents.get("models")
    if models is not None:
        meta = models.get("meta") or {}
        if not models.get("cases") or meta.get("count") != len(models.get("cases") or []):
            errors.append("transfer/models.json 的 meta.count 与用例数不符")
        if not models.get("effective") or meta.get("effective") != len(models.get("effective") or []):
            errors.append("transfer/models.json 的 meta.effective 与有效分类用例数不符")
    for name in ("admission", "recovery"):
        document = documents.get(name)
        if document is None:
            continue
        ops = document.get("ops") or []
        if not ops or (document.get("meta") or {}).get("count") != len(ops):
            errors.append(f"transfer/{name}.json 的 meta.count 与操作数不符")
        if len(document.get("results") or []) != len(ops):
            errors.append(f"transfer/{name}.json 的结果数与操作数不符")
        if "rows" not in document or "tokens_used" not in document:
            errors.append(f"transfer/{name}.json 缺少最终表行或令牌计数")
    planning = documents.get("planning")
    if planning is not None:
        cases = planning.get("cases") or []
        if not cases or (planning.get("meta") or {}).get("count") != len(cases):
            errors.append("transfer/planning.json 的 meta.count 与用例数不符")
        for case in cases:
            if any(key not in case for key in ("fileitem", "planning_input", "planning_input_fingerprint", "result")):
                errors.append(f"transfer/planning.json 中 {case.get('name')} 缺少文件项、规划输入或结果")
        if not planning.get("tree") or not planning.get("defaults"):
            errors.append("transfer/planning.json 缺少目录树或命名默认值")
    replay = documents.get("replay")
    if replay is not None:
        specs = replay.get("rows_spec") or []
        if not specs or (replay.get("meta") or {}).get("count") != len(specs):
            errors.append("transfer/replay.json 的 meta.count 与登记数不符")
        if len(replay.get("setup") or []) != len(specs):
            errors.append("transfer/replay.json 的准入记录数与登记数不符")
        if any(key not in replay for key in ("events", "owned_leases", "rows", "tree", "tokens_used")):
            errors.append("transfer/replay.json 缺少回放事件、租约、表行、目录树或令牌计数")
    return errors


def _check_transfer_followup() -> list[str]:
    """
    transfer_followup/：五个文件齐全，场景、步骤、请求与各节用例数和 meta 一致，场景都有令牌序列与执行后的两张表；
    结果事件用例数、登记事件数与 meta 一致，登记事件的事件键与载荷幂等键相同。
    """
    errors: list[str] = []
    base = ROOT / "transfer_followup"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("aiqueue", "api", "notifications", "outbox", "results"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/transfer_followup/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    for name, unit, key in (("aiqueue", "steps", "steps"), ("api", "requests", "exchanges")):
        document = documents.get(name)
        if document is None:
            continue
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append(f"transfer_followup/{name}.json 的 meta.scenarios 与场景数不符")
        if meta.get(unit) != sum(len(scenario.get(key) or []) for scenario in scenarios):
            errors.append(f"transfer_followup/{name}.json 的 meta.{unit} 与{unit}数不符")
        if not document.get("t0"):
            errors.append(f"transfer_followup/{name}.json 缺少固定时钟 t0")
        for scenario in scenarios:
            label = f"transfer_followup/{name}.json 中 {scenario.get('name')}"
            if not scenario.get(key):
                errors.append(f"{label} 没有{unit}")
            if any(field not in scenario for field in ("tokens", "transferaiqueue", "outboxmessage")):
                errors.append(f"{label} 缺少令牌序列或执行后的表")
            if name == "aiqueue":
                if len(scenario.get("ops") or []) != len(scenario.get("steps") or []):
                    errors.append(f"{label} 的操作与步骤数不符")
                if any("result" not in step and "error" not in step for step in scenario.get("steps") or []):
                    errors.append(f"{label} 有缺少结果或错误的步骤")
            elif any("request" not in item or "response" not in item for item in scenario.get("exchanges") or []):
                errors.append(f"{label} 有缺少请求或响应的交换")
    for name in ("notifications", "outbox"):
        document = documents.get(name)
        if document is None:
            continue
        counts = (document.get("meta") or {}).get("counts") or {}
        if not counts:
            errors.append(f"transfer_followup/{name}.json 缺少 meta.counts")
        for section, count in counts.items():
            cases = document.get(section)
            if not cases or count != len(cases):
                errors.append(f"transfer_followup/{name}.json 的 {section} 用例数与 meta 不符")
    outbox = documents.get("outbox")
    if outbox is not None and not outbox.get("handled_topics"):
        errors.append("transfer_followup/outbox.json 缺少已登记主题清单")
    results = documents.get("results")
    if results is not None:
        meta = results.get("meta") or {}
        cases = results.get("cases") or []
        events = [case.get("expected") or {} for case in cases]
        if not cases or meta.get("cases") != len(cases):
            errors.append("transfer_followup/results.json 的 meta.cases 与用例数不符")
        if meta.get("events") != sum(1 for expected in events if expected.get("topic")):
            errors.append("transfer_followup/results.json 的 meta.events 与登记事件数不符")
        if not all(results.get("extensions", {}).get(kind) for kind in ("media", "subtitle", "audio")):
            errors.append("transfer_followup/results.json 缺少扩展名配置")
        for case, expected in zip(cases, events):
            label = f"transfer_followup/results.json 中 {case.get('name')}"
            if expected.get("topic") and (expected.get("payload") or {}).get("idempotency_key") != expected.get(
                    "event_key"):
                errors.append(f"{label} 的事件键与载荷幂等键不一致")
            if expected.get("topic") and (expected.get("payload") or {}).get("transfer_history_id") != case.get(
                    "history_id"):
                errors.append(f"{label} 的载荷历史主键与结算不一致")
    return errors


def _check_scraping() -> list[str]:
    """scraping/：六个文件齐全，各节条目数与 meta 一致，链场景的调用、结果、请求与目录树记录完整。"""
    errors: list[str] = []
    base = ROOT / "scraping"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("nfo", "images", "layout", "artwork", "batch", "chain"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/scraping/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    for name in ("nfo", "images", "layout"):
        document = documents.get(name)
        if document is None:
            continue
        counts = (document.get("meta") or {}).get("counts") or {}
        if not counts:
            errors.append(f"scraping/{name}.json 缺少 meta.counts")
        for key, count in counts.items():
            if not document.get(key) or count != len(document.get(key) or []):
                errors.append(f"scraping/{name}.json 的 meta.counts.{key} 与条目数不符")
    for name in ("artwork", "batch"):
        document = documents.get(name)
        if document is None:
            continue
        cases = document.get("cases") or []
        if not cases or (document.get("meta") or {}).get("count") != len(cases):
            errors.append(f"scraping/{name}.json 的 meta.count 与用例数不符")
    batch = documents.get("batch")
    if batch is not None:
        for case in batch.get("cases") or []:
            if len(case.get("steps") or []) != len(case.get("events") or []):
                errors.append(f"scraping/batch.json 中 {case.get('name')} 的步骤数与事件记录数不符")
    chain = documents.get("chain")
    if chain is not None:
        meta = chain.get("meta") or {}
        scenarios = chain.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("scraping/chain.json 的 meta.scenarios 与场景数不符")
        if meta.get("calls") != sum(len(scenario.get("calls") or []) for scenario in scenarios):
            errors.append("scraping/chain.json 的 meta.calls 与调用数不符")
        if meta.get("requests") != sum(len(scenario.get("requests") or []) for scenario in scenarios):
            errors.append("scraping/chain.json 的 meta.requests 与请求数不符")
        if not chain.get("images"):
            errors.append("scraping/chain.json 缺少图片素材")
        for scenario in scenarios:
            if len(scenario.get("calls") or []) != len(scenario.get("results") or []):
                errors.append(f"scraping/chain.json 中 {scenario.get('name')} 的调用数与结果数不符")
            if not isinstance(scenario.get("tree"), dict) or not scenario.get("final_tree"):
                errors.append(f"scraping/chain.json 中 {scenario.get('name')} 缺少初始文件或执行后的目录树")
    return errors


def _check_transfer_workflow() -> list[str]:
    """transfer_workflow/：三份文件齐全，单元、作业视图步骤与工作流场景数与 meta 一致，每个场景都有结果与入队记录。"""
    errors: list[str] = []
    base = ROOT / "transfer_workflow"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("units", "jobs", "workflow"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/transfer_workflow/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    units = documents.get("units")
    if units is not None:
        meta = units.get("meta") or {}
        for section, key in (("formats", "formats"), ("paths", "paths"), ("stems", "stems")):
            if not units.get(section) or meta.get(key) != len(units.get(section) or []):
                errors.append(f"transfer_workflow/units.json 缺少 {section} 样例或计数不符")
        files = sum(len(case.get("results") or []) for case in units.get("formats") or [])
        if meta.get("format_files") != files:
            errors.append("transfer_workflow/units.json 的 meta.format_files 与文件数不符")
    jobs = documents.get("jobs")
    if jobs is not None:
        steps = jobs.get("steps") or []
        if not steps or (jobs.get("meta") or {}).get("steps") != len(steps):
            errors.append("transfer_workflow/jobs.json 的 meta.steps 与步骤数不符")
        if any("result" not in step or "view" not in step for step in steps):
            errors.append("transfer_workflow/jobs.json 有缺少结果或队列窗口的步骤")
    workflow = documents.get("workflow")
    if workflow is not None:
        meta = workflow.get("meta") or {}
        scenarios = workflow.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("transfer_workflow/workflow.json 的 meta.scenarios 与场景数不符")
        if meta.get("queued") != sum(len(scenario.get("queued") or []) for scenario in scenarios):
            errors.append("transfer_workflow/workflow.json 的 meta.queued 与入队任务数不符")
        for scenario in scenarios:
            if "result" not in scenario or "fileitem" not in scenario:
                errors.append(f"transfer_workflow/workflow.json 中 {scenario.get('name')} 缺少结果或文件项")
        if not workflow.get("rows_after"):
            errors.append("transfer_workflow/workflow.json 缺少执行后的表行")
    return errors


def _check_transfer_scrape() -> list[str]:
    """transfer_scrape/：场景数与三类动作的计数和 meta 一致，每个场景都有整理历史且没有遗留的批次。"""
    path = ROOT / "transfer_scrape" / "transfer_scrape.json"
    if not path.parent.is_dir():
        return []
    if not path.is_file():
        return ["缺少 contracts/transfer_scrape/transfer_scrape.json"]
    errors: list[str] = []
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    scenarios = document.get("scenarios") or []
    if not scenarios or meta.get("scenarios") != len(scenarios):
        errors.append("transfer_scrape.json 的 meta.scenarios 与场景数不符")
    events = [event for scenario in scenarios for step in scenario.get("steps") or [] for event in step["events"]]
    for kind in ("notify", "release", "scrape"):
        count = sum(event.get("op") == kind for event in events)
        if not count or meta.get(kind) != count:
            errors.append(f"transfer_scrape.json 的 meta.{kind} 与记录数不符")
    fields = {"fileitem", "file_list", "meta", "mediainfo", "overwrite"}
    if any(set(event["payload"]) != fields for event in events if event.get("op") == "scrape"):
        errors.append("transfer_scrape.json 有字段不符的刮削事件载荷")
    for scenario in scenarios:
        if not scenario.get("steps") or "histories" not in scenario or scenario.get("left") != 0:
            errors.append(f"transfer_scrape.json 中 {scenario.get('name')} 缺少步骤、整理历史，或留有未结束的批次")
    return errors


def _check_transfer_api() -> list[str]:
    """transfer_api/：三份文件齐全，样例数、场景数、请求数与入队任务数与 meta 一致，每个请求都有响应、入队与识别记录。"""
    errors: list[str] = []
    base = ROOT / "transfer_api"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("anitopy", "recommend", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/transfer_api/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    anitopy = documents.get("anitopy")
    if anitopy is not None:
        cases = anitopy.get("cases") or []
        meta = anitopy.get("meta") or {}
        if not cases or meta.get("cases") != len(cases):
            errors.append("transfer_api/anitopy.json 的 meta.cases 与样例数不符")
        if meta.get("errors_or_hangs") != sum(1 for case in cases if isinstance(case.get("result"), str)):
            errors.append("transfer_api/anitopy.json 的 meta.errors_or_hangs 与异常样例数不符")
        if any("name" not in case or "result" not in case for case in cases):
            errors.append("transfer_api/anitopy.json 有缺少文件名或结果的样例")
    recommend = documents.get("recommend")
    if recommend is not None:
        cases = recommend.get("cases") or []
        meta = recommend.get("meta") or {}
        if not cases or meta.get("cases") != len(cases):
            errors.append("transfer_api/recommend.json 的 meta.cases 与样例数不符")
        if meta.get("recommended") != sum(1 for case in cases if (case.get("result") or {}).get("state")):
            errors.append("transfer_api/recommend.json 的 meta.recommended 与成功样例数不符")
        if not recommend.get("media_extensions"):
            errors.append("transfer_api/recommend.json 缺少扩展名配置")
    api = documents.get("api")
    if api is not None:
        meta = api.get("meta") or {}
        scenarios = api.get("scenarios") or []
        exchanges = [exchange for scenario in scenarios for exchange in scenario.get("exchanges") or []]
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append("transfer_api/api.json 的 meta.scenarios 与场景数不符")
        if meta.get("exchanges") != len(exchanges):
            errors.append("transfer_api/api.json 的 meta.exchanges 与请求数不符")
        if meta.get("queued") != sum(len(exchange.get("queued") or []) for exchange in exchanges):
            errors.append("transfer_api/api.json 的 meta.queued 与入队任务数不符")
        for exchange in exchanges:
            if not {"request", "response", "queued", "recognize_calls"} <= exchange.keys():
                errors.append(f"transfer_api/api.json 有缺少响应或记录的请求：{exchange.get('request')}")
                break
        for scenario in scenarios:
            if not {"seed", "tables", "tree"} <= scenario.keys():
                errors.append(f"transfer_api/api.json 中 {scenario.get('name')} 缺少种子、表行或目录树")
    return errors


def _check_download_tasks() -> list[str]:
    """download_tasks/：api.json 存在，画像数、请求数与模拟服务请求数与 meta 一致，每个请求都有响应与识别记录。"""
    errors: list[str] = []
    base = ROOT / "download_tasks"
    if not base.is_dir():
        return errors
    path = base / "api.json"
    if not path.is_file():
        return ["缺少 contracts/download_tasks/api.json"]
    api = json.loads(path.read_text(encoding="utf-8"))
    meta = api.get("meta") or {}
    profiles = api.get("profiles") or []
    if not profiles or meta.get("profiles") != len(profiles):
        errors.append("download_tasks/api.json 的 meta.profiles 与画像数不符")
    scenarios = [scenario for profile in profiles for scenario in profile.get("scenarios") or []]
    exchanges = [exchange for scenario in scenarios for exchange in scenario.get("exchanges") or []]
    if meta.get("exchanges") != len(exchanges):
        errors.append("download_tasks/api.json 的 meta.exchanges 与请求数不符")
    if meta.get("qbittorrent_requests") != sum(len(scenario.get("qbittorrent") or []) for scenario in scenarios):
        errors.append("download_tasks/api.json 的 meta.qbittorrent_requests 与模拟服务请求数不符")
    for exchange in exchanges:
        if not {"request", "response", "recognize_calls"} <= exchange.keys():
            errors.append(f"download_tasks/api.json 有缺少响应或记录的请求：{exchange.get('request')}")
            break
    for scenario in scenarios:
        if not {"history", "qbittorrent", "sleeps"} <= scenario.keys():
            errors.append(f"download_tasks/api.json 中 {scenario.get('name')} 缺少下载记录、模拟服务请求或等待记录")
    if (meta.get("normalization") or {}).get("credentials") != {"username": "admin", "password": "test-password"}:
        errors.append("download_tasks/api.json 未记录固定测试凭据")
    return errors


def _check_download_add() -> list[str]:
    """download_add/：api.json 存在，画像数、请求数与模拟服务请求数与 meta 一致，每个请求都有响应、识别与消息记录，
    每组场景都有表、即时投递、站点请求、模拟服务请求、等待与临时标签记录，并只用固定测试凭据。"""
    errors: list[str] = []
    base = ROOT / "download_add"
    if not base.is_dir():
        return errors
    path = base / "api.json"
    if not path.is_file():
        return ["缺少 contracts/download_add/api.json"]
    api = json.loads(path.read_text(encoding="utf-8"))
    meta = api.get("meta") or {}
    profiles = api.get("profiles") or []
    if not profiles or meta.get("profiles") != len(profiles):
        errors.append("download_add/api.json 的 meta.profiles 与画像数不符")
    scenarios = [scenario for profile in profiles for scenario in profile.get("scenarios") or []]
    exchanges = [exchange for scenario in scenarios for exchange in scenario.get("exchanges") or []]
    if meta.get("exchanges") != len(exchanges):
        errors.append("download_add/api.json 的 meta.exchanges 与请求数不符")
    if meta.get("qbittorrent_requests") != sum(len(scenario.get("qbittorrent") or []) for scenario in scenarios):
        errors.append("download_add/api.json 的 meta.qbittorrent_requests 与模拟服务请求数不符")
    for exchange in exchanges:
        if not {"request", "response", "recognize_calls", "messages"} <= exchange.keys():
            errors.append(f"download_add/api.json 有缺少响应或记录的请求：{exchange.get('request')}")
            break
    tables = {"downloadhistory", "downloadfiles", "downloadfailure", "downloadpending", "outboxmessage"}
    for scenario in scenarios:
        if not {"tables", "published", "site_requests", "qbittorrent", "sleeps", "tags"} <= scenario.keys():
            errors.append(f"download_add/api.json 中 {scenario.get('name')} 缺少表、投递、站点请求、模拟服务请求、等待或标签记录")
        elif set(scenario["tables"]) != tables:
            errors.append(f"download_add/api.json 中 {scenario.get('name')} 的表不完整")
    if not {"fixed_now", "timezone", "occurrence", "served", "recognized"} <= api.keys():
        errors.append("download_add/api.json 缺少固定时间、时区、事实标识、种子或识别结果")
    if (meta.get("normalization") or {}).get("credentials") != {"username": "admin", "password": "test-password"}:
        errors.append("download_add/api.json 未记录固定测试凭据")
    return errors


def _check_download_batch() -> list[str]:
    """download_batch/：batch.json 与 existence.json 存在，场景数与 meta 一致，每个场景都有事件与结果。"""
    base = ROOT / "download_batch"
    errors: list[str] = []
    for name, keys in (("batch.json", ("events", "downloaded", "remaining", "contexts_after")),
                       ("existence.json", ("events", "result"))):
        path = base / name
        if not path.is_file():
            errors.append(f"缺少 contracts/download_batch/{name}")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        scenarios = document.get("scenarios") or []
        if document.get("meta", {}).get("count") != len(scenarios) or not scenarios:
            errors.append(f"download_batch/{name} 的 meta.count 与场景数不符")
        for scenario in scenarios:
            if any(key not in scenario for key in keys):
                errors.append(f"download_batch/{name} 中 {scenario.get('name')} 缺少事件或结果")
    batch = base / "batch.json"
    if batch.is_file():
        document = json.loads(batch.read_text(encoding="utf-8"))
        submits = sum(1 for s in document.get("scenarios", []) for e in s.get("events", []) if e[0] == "submit")
        if document.get("meta", {}).get("submits") != submits:
            errors.append("download_batch/batch.json 的 meta.submits 与提交次数不符")
        if not document.get("video_extensions"):
            errors.append("download_batch/batch.json 缺少视频后缀")
    return errors


def _check_image() -> list[str]:
    """image/：三份产物存在，meta.items 与用例数一致，3 个接口都有请求，应答引用的图片都在样本里。"""
    base = ROOT / "image"
    errors: list[str] = []
    items = {"units.json": lambda d: sum(len(v) for k, v in d.items() if k not in ("meta", "secret", "dns")),
             "formats.json": lambda d: sum(1 + len(s.get("variants") or []) for s in d.get("samples") or []),
             "api.json": lambda d: sum(len(s.get("replies") or []) for s in d.get("scenarios") or [])}
    for name, count in items.items():
        path = base / name
        if not path.is_file():
            errors.append(f"缺少 contracts/image/{name}")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        if not count(document) or document.get("meta", {}).get("items") != count(document):
            errors.append(f"image/{name} 的 meta.items 与用例数不符")
        if name == "api.json":
            scenarios = document.get("scenarios") or []
            paths = {r["request"]["path"].rsplit("/", 1)[0 if "/img/" in r["request"]["path"] else -1]
                     for s in scenarios for r in s.get("replies") or []}
            if len(paths) != 3:
                errors.append(f"image/api.json 应覆盖 3 个接口，实际 {len(paths)}")
            bodies = {r["body"] for s in scenarios for q in s["remote"].values() for r in q if r and r.get("body")}
            if missing := bodies - set(document.get("samples") or {}):
                errors.append(f"image/api.json 缺少样本 {sorted(missing)}")
    return errors


def _check_maintenance() -> list[str]:
    """maintenance/：三份产物存在，meta.items 与用例数一致，4 个接口都有成功请求。"""
    base = ROOT / "maintenance"
    errors: list[str] = []
    items = {"backup.json": lambda d: sum(len(d.get(k) or []) for k in ("names", "available", "tools"))
             + sum(len(s.get("steps") or []) for s in d.get("service") or []),
             "cleanup.json": lambda d: len(d.get("scenarios") or []),
             "api.json": lambda d: sum(len(s.get("steps") or []) for s in d.get("scenarios") or [])}
    for name, count in items.items():
        path = base / name
        if not path.is_file():
            errors.append(f"缺少 contracts/maintenance/{name}")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        if not count(document) or document.get("meta", {}).get("items") != count(document):
            errors.append(f"maintenance/{name} 的 meta.items 与用例数不符")
        if name == "api.json":
            kinds = {(step["method"], step["path"].endswith("/verify"))
                     for s in document.get("scenarios") or [] for step in s.get("steps") or []
                     if step["status"] == 200}
            if len(kinds) != 4:
                errors.append(f"maintenance/api.json 应有 4 个接口的成功请求，实际 {len(kinds)}")
    return errors


def _check_mediaserver() -> list[str]:
    """mediaserver/：四份产物存在，meta.items 与用例数一致，同步与接口场景都有录制，8 个接口都有请求。"""
    base = ROOT / "mediaserver"
    errors: list[str] = []
    items = {"units.json": lambda d: sum(len(d.get(k) or []) for k in ("sign", "types", "schedules")),
             "sync.json": lambda d: sum(len(s.get("runs") or []) for s in d.get("scenarios") or []),
             "existence.json": lambda d: sum(len(s.get("calls") or []) for s in d.get("scenarios") or []),
             "api.json": lambda d: sum(len(s.get("replies") or []) for s in d.get("scenarios") or [])}
    for name, count in items.items():
        path = base / name
        if not path.is_file():
            errors.append(f"缺少 contracts/mediaserver/{name}")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        if not count(document) or document.get("meta", {}).get("items") != count(document):
            errors.append(f"mediaserver/{name} 的 meta.items 与用例数不符")
        for scenario in document.get("scenarios") or []:
            if "exchanges" not in scenario:
                errors.append(f"mediaserver/{name} 中 {scenario.get('name')} 缺少请求录制")
        if name == "api.json":
            paths = {r["request"]["path"] for s in document.get("scenarios") or [] for r in s.get("replies") or []}
            if len(paths) != 8:
                errors.append(f"mediaserver/api.json 应覆盖 8 个接口，实际 {len(paths)}")
    return errors


# 工单 #85 的 14 个接口：(方法, 路径模式)，固定路径在前。
_CONFIG_WRITE_ROUTES = (
    ("POST", r"/system/env"),
    ("POST", r"/system/setting/[^/]+"),
    ("POST", r"/system/settings"),
    ("GET", r"/system/identifiers"),
    ("POST", r"/system/identifiers"),
    ("GET", r"/rule/builtin"),
    ("POST", r"/rule/custom"),
    ("PUT", r"/rule/custom/reorder"),
    ("PUT", r"/rule/custom/(?!reorder$).+"),
    ("DELETE", r"/rule/custom/.+"),
    ("POST", r"/rule/groups"),
    ("PUT", r"/rule/groups/reorder"),
    ("PUT", r"/rule/groups/(?!reorder$).+"),
    ("DELETE", r"/rule/groups/.+"),
)


def _check_config_write() -> list[str]:
    """config_write/：三份产物存在且计数一致，14 个接口都有正常响应的记录。"""
    base = ROOT / "config_write"
    documents = {}
    for name in ("schema", "values", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"缺少 contracts/config_write/{name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    schema, values, api = documents["schema"], documents["values"], documents["api"]
    for section in ("builtin_rules", "requests", "settings"):
        if not schema.get(section) or schema["meta"].get(section) != len(schema[section]):
            errors.append(f"config_write/schema.json 的 {section} 计数不符")
    if not values.get("cases") or values["meta"].get("cases") != len(values["cases"]):
        errors.append("config_write/values.json 的用例数不符")
    exchanges = [e for s in api.get("scenarios") or [] for e in s.get("exchanges") or []]
    if api["meta"].get("scenarios") != len(api.get("scenarios") or []) or api["meta"].get("exchanges") != len(exchanges):
        errors.append("config_write/api.json 的场景或请求数不符")
    fields = {"request", "status", "json", "events", "env_file", "config", "subscribe_groups", "activities"}
    if any(not fields <= set(exchange) for exchange in exchanges):
        errors.append("config_write/api.json 有请求缺少响应、事件或保存结果")
    succeeded = {(e["request"]["method"], e["request"]["path"]) for e in exchanges if e.get("status") == 200}
    for method, pattern in _CONFIG_WRITE_ROUTES:
        if not any(m == method and re.fullmatch(pattern, path) for m, path in succeeded):
            errors.append(f"config_write/api.json 没有覆盖 {method} {pattern}")
    return errors


_MESSAGE_ROUTES = (
    ("GET", "/message/history"),
    ("GET", "/message/web"),
    ("GET", "/message/notification"),
    ("DELETE", "/message/notification"),
    ("POST", "/notification/config"),
    ("POST", "/notification/manage"),
)


def _check_message() -> list[str]:
    """message/：两份产物存在且计数一致，6 个接口都有正常响应与权限、校验错误的记录。"""
    documents = {}
    for name in ("units", "api"):
        path = ROOT / "message" / f"{name}.json"
        if not path.is_file():
            return [f"缺少 contracts/message/{name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    units, api = documents["units"], documents["api"]
    for section in ("renders", "schedules", "routes", "switches", "channels", "markdown", "systems"):
        if not units.get(section) or units["meta"].get(section) != len(units[section]):
            errors.append(f"message/units.json 的 {section} 计数不符")
    exchanges = [e for s in api.get("scenarios") or [] for e in s.get("exchanges") or []]
    if api["meta"].get("scenarios") != len(api.get("scenarios") or []) or api["meta"].get("exchanges") != len(exchanges):
        errors.append("message/api.json 的场景或请求数不符")
    fields = {"request", "status", "json", "events", "config", "states"}
    if any(not fields <= set(exchange) for exchange in exchanges):
        errors.append("message/api.json 有请求缺少响应、事件或保存结果")
    seen = {(e["request"]["method"], e["request"]["path"], e.get("status")) for e in exchanges}
    for method, path in _MESSAGE_ROUTES:
        expected = (200, 422) if method == "GET" else (200, 403, 422)
        if any((method, path, status) not in seen for status in expected):
            errors.append(f"message/api.json 没有完整覆盖 {method} {path}")
    return errors


_INTERACTION_ROUTES = (
    ("GET", "/message/", (200, 401)),
    ("POST", "/message/", (200, 401)),
    ("POST", "/message/web", (200,)),
    ("GET", "/message/commands", (200, 403, 422)),
    ("POST", "/message/commands/run", (200, 403, 422)),
    ("GET", "/webhook/", (200, 401)),
    ("POST", "/webhook/", (200, 401)),
)


def _check_interaction() -> list[str]:
    """interaction/：三份产物存在且计数一致，四个渠道都有对话，7 个接口都有正常响应与权限、校验错误的记录。"""
    documents = {}
    for name in ("dialogs", "titles", "api"):
        path = ROOT / "interaction" / f"{name}.json"
        if not path.is_file():
            return [f"缺少 contracts/interaction/{name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    dialogs, titles, api = documents["dialogs"], documents["titles"], documents["api"]
    cases = dialogs.get("dialogs") or []
    steps = [step for case in cases for step in case.get("steps") or []]
    if dialogs["meta"].get("count") != len(cases) or dialogs["meta"].get("steps") != len(steps) or not steps:
        errors.append("interaction/dialogs.json 的对话或步骤数不符")
    names = [case["name"] for case in cases]
    if len(names) != len(set(names)):
        errors.append("interaction/dialogs.json 有重复的对话名")
    if any("output" not in step for step in steps):
        errors.append("interaction/dialogs.json 有步骤缺少输出")
    if not {"Telegram", "微信", "微信ClawBot", "Web"} <= {case["channel"] for case in cases}:
        errors.append("interaction/dialogs.json 没有覆盖四个渠道")
    if titles["meta"].get("count") != len(titles.get("titles") or []) or titles["meta"].get("callbacks") != len(
        titles.get("callbacks") or []
    ):
        errors.append("interaction/titles.json 的条目数不符")
    if not titles.get("commands") or not titles.get("menu"):
        errors.append("interaction/titles.json 缺少命令清单或菜单")
    markers = (titles.get("restart") or {}).get("markers") or []
    if not markers or any(len(case["posts"][0]) != 1 or case["posts"][1] for case in markers):
        errors.append("interaction/titles.json 的重启记录缺失，或没有只通知一次")
    exchanges = api.get("exchanges") or []
    if api["meta"].get("count") != len(exchanges):
        errors.append("interaction/api.json 的请求数不符")
    seen = {(e["request"]["method"], e["request"]["path"], e.get("status")) for e in exchanges}
    for method, path, statuses in _INTERACTION_ROUTES:
        if any((method, path, status) not in seen for status in statuses):
            errors.append(f"interaction/api.json 没有完整覆盖 {method} {path}")
    return errors


_USER_ROUTES = (
    ("POST", r"/user/", (200, 403, 422)),
    ("PUT", r"/user/", (200, 403, 422)),
    ("PUT", r"/user/current", (200, 400, 422)),
    ("POST", r"/user/avatar/[^/]+", (200, 403, 422)),
    ("POST", r"/user/config/.+", (200,)),
    ("DELETE", r"/user/id/[^/]+", (200, 403, 422)),
    ("DELETE", r"/user/name/[^/]+", (200, 403)),
    ("POST", r"/authorization/binding", (200,)),
    ("GET", r"/authorization/", (200, 403)),
    ("PUT", r"/authorization/.+", (200, 403, 422)),
    ("POST", r"/authorization/", (200, 403, 422)),
)


def _check_user() -> list[str]:
    """user/：两份产物存在且计数一致，11 个接口都有正常响应与权限、校验错误的记录，不含哈希与关联码原文。"""
    documents = {}
    for name in ("schema", "api"):
        path = ROOT / "user" / f"{name}.json"
        if not path.is_file():
            return [f"缺少 contracts/user/{name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    schema, api = documents["schema"], documents["api"]
    if not schema.get("requests") or schema["meta"].get("requests") != len(schema["requests"]):
        errors.append("user/schema.json 的请求模型数不符")
    if any(not schema.get(section) for section in ("channels", "scopes", "operation_scopes", "public_operations")):
        errors.append("user/schema.json 缺少渠道、能力或操作清单")
    scenarios = api.get("scenarios") or []
    steps = [step for scenario in scenarios for step in scenario.get("steps") or []]
    requests = [step for step in steps if "http" in step]
    calls = [step for step in steps if "call" in step]
    if [api["meta"].get(key) for key in ("scenarios", "requests", "calls")] != [
        len(scenarios), len(requests), len(calls)
    ]:
        errors.append("user/api.json 的场景、请求或调用数不符")
    if any("result" not in step for step in requests + calls) or any("changes" not in step for step in steps):
        errors.append("user/api.json 有步骤缺少结果或数据表变化")
    seen = {(s["http"]["method"], s["http"]["path"].split("?")[0], s["result"]["status"]) for s in requests}
    for method, pattern, statuses in _USER_ROUTES:
        for status in statuses:
            if not any(m == method and code == status and re.fullmatch(pattern, path) for m, path, code in seen):
                errors.append(f"user/api.json 没有覆盖 {method} {pattern} 的 {status}")
    recorded = json.dumps([(step.get("result"), step["changes"]) for step in steps], ensure_ascii=False)
    if re.search(r"\$2[aby]\$|\"code\": \"(?!<code-)", recorded):
        errors.append("user/api.json 含有密码哈希或关联码原文")
    return errors


def _check_search_api() -> list[str]:
    """search_api/：四份产物存在，meta.items 与用例数一致，6 个接口都有请求，每步都有响应与调用记录。"""
    errors: list[str] = []
    for name in ("rules", "stream", "api", "supplement"):
        path = ROOT / "search_api" / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/search_api/{name}.json")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        items = document.get("meta", {}).get("items") or {}
        scenarios = document.get("scenarios") or []
        actual = {key: len(value) for key, value in document.items() if isinstance(value, list)}
        if name == "api":
            steps = [step for scenario in scenarios for step in scenario.get("steps") or []]
            steps += [inner for step in steps for inner in step.get("during") or []]
            actual["requests"] = len(steps)
            if any("response" not in step or "calls" not in step for step in steps):
                errors.append("search_api/api.json 有步骤缺少响应或调用记录")
            paths = {re.sub(r"^/search/media/[^/]+", "/search/media/{media_id}", step["path"]) for step in steps}
            if len(paths) != 6:
                errors.append(f"search_api/api.json 应覆盖 6 个接口，实际 {sorted(paths)}")
        elif name == "supplement":
            actual.update({key: sum(len(s.get(key) or []) for s in scenarios) for key in ("calls", "requests")})
        if not all(actual.values()) or items != actual:
            errors.append(f"search_api/{name}.json 的 meta.items 与用例数不符")
    return errors


def _check_download_pending() -> list[str]:
    """download_pending/：reconcile.json 存在，画像数、调用数与模拟服务请求数与 meta 一致，每次调用都有结果，
    每组场景都有种子行、表、即时投递、模拟服务请求与等待记录，并只用固定测试凭据。"""
    errors: list[str] = []
    base = ROOT / "download_pending"
    if not base.is_dir():
        return errors
    path = base / "reconcile.json"
    if not path.is_file():
        return ["缺少 contracts/download_pending/reconcile.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    profiles = document.get("profiles") or []
    if not profiles or meta.get("profiles") != len(profiles):
        errors.append("download_pending/reconcile.json 的 meta.profiles 与画像数不符")
    scenarios = [scenario for profile in profiles for scenario in profile.get("scenarios") or []]
    results = [item for scenario in scenarios for item in scenario.get("results") or []]
    if meta.get("calls") != len(results):
        errors.append("download_pending/reconcile.json 的 meta.calls 与调用数不符")
    if meta.get("qbittorrent_requests") != sum(len(scenario.get("qbittorrent") or []) for scenario in scenarios):
        errors.append("download_pending/reconcile.json 的 meta.qbittorrent_requests 与模拟服务请求数不符")
    if any(not {"call", "result"} <= item.keys() for item in results):
        errors.append("download_pending/reconcile.json 有缺少结果的调用")
    tables = {"downloadhistory", "downloadfiles", "downloadfailure", "downloadpending", "outboxmessage"}
    for scenario in scenarios:
        if not {"seed", "tables", "published", "qbittorrent", "sleeps"} <= scenario.keys():
            errors.append(f"download_pending/reconcile.json 中 {scenario.get('name')} 缺少种子、表、投递、模拟服务请求或等待记录")
        elif set(scenario["tables"]) != tables:
            errors.append(f"download_pending/reconcile.json 中 {scenario.get('name')} 的表不完整")
    if not {"fixed_now", "timezone", "occurrence", "downloaders"} <= document.keys():
        errors.append("download_pending/reconcile.json 缺少固定时间、时区、事实标识或下载器配置")
    if (meta.get("normalization") or {}).get("credentials") != {"username": "admin", "password": "test-password"}:
        errors.append("download_pending/reconcile.json 未记录固定测试凭据")
    return errors


def _check_download_transfer() -> list[str]:
    """download_transfer/：transfer.json 存在，画像数、步骤数与模拟服务请求数与 meta 一致，每步都有结果，
    每组场景都有目录树、种子行、请求、通知、整理历史与模拟服务请求记录，并只用固定测试凭据。"""
    errors: list[str] = []
    base = ROOT / "download_transfer"
    if not base.is_dir():
        return errors
    path = base / "transfer.json"
    if not path.is_file():
        return ["缺少 contracts/download_transfer/transfer.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    profiles = document.get("profiles") or []
    if len(profiles) != 3 or meta.get("profiles") != len(profiles):
        errors.append("download_transfer/transfer.json 的 meta.profiles 与画像数不符")
    scenarios = [scenario for profile in profiles for scenario in profile.get("scenarios") or []]
    results = [item for scenario in scenarios for item in scenario.get("results") or []]
    if meta.get("steps") != len(results):
        errors.append("download_transfer/transfer.json 的 meta.steps 与步骤数不符")
    if meta.get("qbittorrent_requests") != sum(len(scenario.get("qbittorrent") or []) for scenario in scenarios):
        errors.append("download_transfer/transfer.json 的 meta.qbittorrent_requests 与模拟服务请求数不符")
    if any(not {"step", "result"} <= item.keys() for item in results):
        errors.append("download_transfer/transfer.json 有缺少结果的步骤")
    required = {"tree", "tree_after", "seed", "requests", "notices", "transferhistory", "qbittorrent", "sleeps"}
    for scenario in scenarios:
        if not required <= scenario.keys():
            errors.append(f"download_transfer/transfer.json 中 {scenario.get('name')} 缺少记录项")
    if not {"directories", "downloaders", "recognized", "storages", "torrent_tag"} <= document.keys():
        errors.append("download_transfer/transfer.json 缺少目录、下载器、识别结果、存储或种子标签配置")
    if (meta.get("normalization") or {}).get("credentials") != {"username": "admin", "password": "test-password"}:
        errors.append("download_transfer/transfer.json 未记录固定测试凭据")
    return errors


def _check_download_submit() -> list[str]:
    """download_submit/：module.json 存在，场景数、请求数与 meta 一致，三个画像齐全，每步有结果或异常，每个场景都有
    请求、临时标签与等待记录，并只用固定测试凭据。"""
    errors: list[str] = []
    base = ROOT / "download_submit"
    if not base.is_dir():
        return errors
    path = base / "module.json"
    if not path.is_file():
        return ["缺少 contracts/download_submit/module.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    scenarios = document.get("scenarios") or []
    if not scenarios or meta.get("count") != len(scenarios):
        errors.append("download_submit/module.json 的 meta.count 与场景数不符")
    if meta.get("exchanges") != sum(len(scenario.get("exchanges") or []) for scenario in scenarios):
        errors.append("download_submit/module.json 的 meta.exchanges 与请求数不符")
    profiles = sorted({str(scenario.get("id", "")).split("/", 1)[0] for scenario in scenarios})
    if profiles != sorted(meta.get("profiles") or []) or len(profiles) != 3:
        errors.append("download_submit/module.json 的画像与 meta.profiles 不符")
    for scenario in scenarios:
        if not {"configs", "steps", "exchanges", "tags", "sleeps", "media_extensions"} <= scenario.keys():
            errors.append(f"download_submit/module.json 中 {scenario.get('id')} 缺少请求、标签或等待记录")
            continue
        for step in scenario["steps"]:
            if ("result" in step) == ("raised" in step):
                errors.append(f"download_submit/module.json 中 {scenario.get('id')} 有步骤缺少结果或异常")
                break
    if (meta.get("normalization") or {}).get("credentials") != {"username": "admin", "password": "test-password"}:
        errors.append("download_submit/module.json 未记录固定测试凭据")
    return errors


def _check_monitor() -> list[str]:
    """monitor/：五个文件齐全，单元各节条目数与 meta.counts 一致，场景数、步骤数与 meta 一致且每步都有结果。"""
    errors: list[str] = []
    base = ROOT / "monitor"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("units", "dispatcher", "poller", "watcher", "monitor"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/monitor/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    units = documents.get("units")
    if units is not None:
        counts = (units.get("meta") or {}).get("counts") or {}
        if not counts:
            errors.append("monitor/units.json 缺少 meta.counts")
        for key, count in counts.items():
            if not units.get(key) or count != len(units.get(key) or []):
                errors.append(f"monitor/units.json 的 meta.counts.{key} 与条目数不符")
    for name in ("dispatcher", "poller", "watcher", "monitor"):
        document = documents.get(name)
        if document is None:
            continue
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append(f"monitor/{name}.json 的 meta.scenarios 与场景数不符")
        if meta.get("steps") != sum(len(scenario.get("steps") or []) for scenario in scenarios):
            errors.append(f"monitor/{name}.json 的 meta.steps 与步骤数不符")
        # 门面场景的第一条结果是启动（init），其余与步骤一一对应
        extra = 1 if name == "monitor" else 0
        for scenario in scenarios:
            if len(scenario.get("results") or []) != len(scenario.get("steps") or []) + extra:
                errors.append(f"monitor/{name}.json 中 {scenario.get('name')} 的步骤数与结果数不符")
            if name == "watcher" and "tree" not in scenario:
                errors.append(f"monitor/watcher.json 中 {scenario.get('name')} 缺少最终目录树")
    watcher = documents.get("watcher")
    if watcher is not None:
        runs = watcher.get("runs") or []
        if not runs or (watcher.get("meta") or {}).get("runs") != len(runs):
            errors.append("monitor/watcher.json 的 meta.runs 与退避场景数不符")
    return errors


def _check_zhconv() -> list[str]:
    """zhconv/：条目数与 meta.count 一致，目标为 zh-hans，每条都有原文与结果。"""
    errors: list[str] = []
    path = ROOT / "zhconv" / "cases.json"
    if not path.is_file():
        return errors
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    cases = document.get("cases") or []
    if not cases or meta.get("count") != len(cases):
        errors.append("zhconv/cases.json 的 meta.count 与条目数不符")
    if meta.get("target") != "zh-hans":
        errors.append("zhconv/cases.json 的转换目标不是 zh-hans")
    for case in cases:
        if not isinstance(case.get("text"), str) or not isinstance(case.get("result"), str):
            errors.append("zhconv/cases.json 有缺少原文或结果的条目")
            break
    return errors


TORRENT_RULE_SECTIONS = (
    "parse_cases",
    "hash_text_cases",
    "identity_cases",
    "expiring_cases",
    "cooldown_cases",
    "rate_limit_cases",
    "confirmation_cases",
    "user_agent_cases",
    "origin_cases",
    "indirect_key_cases",
    "episode_selection_cases",
    "select_cases",
    "episode_file_cases",
    "note_cases",
    "record_ops",
    "decision_cases",
    "target_cases",
)


def _check_torrent() -> list[str]:
    """torrent/（工单 #53）：规则各节条目数与 meta.counts 一致；下载场景名唯一、每个请求都有记录且只访问假站点。"""
    errors: list[str] = []
    base = ROOT / "torrent"
    if not base.is_dir():
        return errors
    rules_file = base / "rules.json"
    download_file = base / "download.json"
    if not rules_file.is_file() or not download_file.is_file():
        return ["contracts/torrent 缺少 rules.json 或 download.json"]
    rules = json.loads(rules_file.read_text(encoding="utf-8"))
    counts = (rules.get("meta") or {}).get("counts") or {}
    for section in TORRENT_RULE_SECTIONS:
        if not rules.get(section) or counts.get(section) != len(rules.get(section) or []):
            errors.append(f"torrent/rules.json 缺少 {section} 样例或计数不符")
    download = json.loads(download_file.read_text(encoding="utf-8"))
    scenarios = download.get("scenarios") or []
    if not scenarios or ((download.get("meta") or {}).get("counts") or {}).get("scenarios") != len(scenarios):
        errors.append("torrent/download.json 的 meta.counts.scenarios 与场景数不符")
    names = [scenario.get("name") for scenario in scenarios]
    if len(set(names)) != len(names):
        errors.append("torrent/download.json 有重复场景名")
    for scenario in scenarios:
        requests = scenario.get("requests") or []
        script = scenario.get("script") or []
        if len(requests) != len(script) or "result" not in scenario:
            errors.append(f"torrent/download.json 的场景 {scenario.get('name')} 请求数与脚本响应数不符或缺少结果")
            break
        hosts = {re.sub(r"^https?://([^/?#]+).*$", r"\1", request.get("url", "")) for request in requests}
        if hosts - {"pt.example", "cdn.example", "cdn2.example"}:
            errors.append(f"torrent/download.json 的场景 {scenario.get('name')} 访问了非模拟站点：{sorted(hosts)}")
            break
    return errors


def _check_subscribe() -> list[str]:
    """subscribe/（工单 #72）：三份文件齐全，条目数与 meta 一致，场景名唯一，每步与每个请求都有结果和四张表的快照。"""
    base = ROOT / "subscribe"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("rules", "repository", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    rules = documents["rules"]
    counts = rules.get("meta") or {}
    references = len(rules.get("references") or []) + len(rules.get("reference_payloads") or [])
    actual = {"snapshots": len(rules.get("priority") or []), "references": references, "views": len(rules.get("views") or [])}
    for section, count in actual.items():
        if not count or counts.get(section) != count:
            errors.append(f"subscribe/rules.json 的 meta.{section} 与实际条目数不符")
    tables = {"subscribe", "subscribehistory", "subscribeactivity", "outboxmessage"}
    for name, key, required in (("repository", "steps", {"result", "events"}), ("api", "exchanges", {"request", "response", "events"})):
        meta = documents[name].get("meta") or {}
        scenarios = documents[name].get("scenarios") or []
        entries = sum(len(scenario.get(key) or []) for scenario in scenarios)
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get(key) != entries:
            errors.append(f"subscribe/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"subscribe/{name}.json 有重复场景名")
        for scenario in scenarios:
            if set(scenario.get("tables") or {}) != tables or not scenario.get(key):
                errors.append(f"subscribe/{name}.json 的场景 {scenario.get('name')} 缺少记录或四张表的快照")
            elif any(not required <= entry.keys() for entry in scenario[key]):
                errors.append(f"subscribe/{name}.json 的场景 {scenario.get('name')} 有不完整的记录")
    return errors


def _check_subscribe_create() -> list[str]:
    """subscribe_create/（工单 #79）：两份文件齐全，条目数与 meta 一致，场景名唯一，每步与每个请求都有结果、调用和四张表的快照。"""
    base = ROOT / "subscribe_create"
    if not base.is_dir():
        return []
    errors: list[str] = []
    tables = {"subscribe", "subscribehistory", "subscribeactivity", "outboxmessage"}
    for name, key, required in (("chain", "steps", {"op", "args", "outcome", "calls"}), ("api", "exchanges", {"request", "response", "calls"})):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_create 缺少 {name}.json"]
        document = json.loads(path.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        entries = sum(len(scenario.get(key) or []) for scenario in scenarios)
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get(key) != entries:
            errors.append(f"subscribe_create/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"subscribe_create/{name}.json 有重复场景名")
        for scenario in scenarios:
            if set(scenario.get("tables") or {}) != tables or not scenario.get(key):
                errors.append(f"subscribe_create/{name}.json 的场景 {scenario.get('name')} 缺少记录或四张表的快照")
            elif any(not required <= entry.keys() for entry in scenario[key]):
                errors.append(f"subscribe_create/{name}.json 的场景 {scenario.get('name')} 有不完整的记录")
    return errors


def _check_subscribe_completion() -> list[str]:
    """subscribe_completion/（工单 #80）：两份文件齐全，条目数与 meta 一致，场景名唯一，记录完整，有意差异都写明原因。"""
    base = ROOT / "subscribe_completion"
    if not base.is_dir():
        return []
    errors: list[str] = []
    tables = {"subscribe", "subscribehistory", "subscribeactivity", "outboxmessage"}
    for name, key, required in (("completion", "steps", {"op", "args", "outcome", "calls"}), ("files", "exchanges", {"request", "response", "calls"})):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_completion 缺少 {name}.json"]
        document = json.loads(path.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        entries = sum(len(scenario.get(key) or []) for scenario in scenarios)
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get(key) != entries:
            errors.append(f"subscribe_completion/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"subscribe_completion/{name}.json 有重复场景名")
        for scenario in scenarios:
            if not scenario.get(key) or any(not required <= entry.keys() for entry in scenario[key]):
                errors.append(f"subscribe_completion/{name}.json 的场景 {scenario.get('name')} 有不完整的记录")
            if name == "completion" and set(scenario.get("tables") or {}) != tables:
                errors.append(f"subscribe_completion/{name}.json 的场景 {scenario.get('name')} 缺少四张表的快照")
            if "deviation" in scenario and not scenario["deviation"]:
                errors.append(f"subscribe_completion/{name}.json 的场景 {scenario.get('name')} 没有写明差异")
    return errors


def _check_subscribe_refresh() -> list[str]:
    """subscribe_refresh/（工单 #81）：四份文件齐全，条目数与 meta 一致，场景名唯一，记录完整，有意差异都写明原因。"""
    base = ROOT / "subscribe_refresh"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("schedule", "rules", "match", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_refresh 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    schedule, rules, match, api = (documents[name] for name in ("schedule", "rules", "match", "api"))
    steps = [step for run in schedule.get("runs") or [] for step in run.get("steps") or []]
    scenarios = match.get("scenarios") or []
    kinds = ("routes", "selections", "reparse", "same_media", "sites", "params")
    counts = {
        "schedule": {"slots": len(schedule.get("slots") or []), "restored": len(schedule.get("restored") or []), "steps": len(steps)},
        "rules": {"cases": sum(len(rules.get(kind) or []) for kind in kinds)},
        "match": {"scenarios": len(scenarios), "steps": sum(len(scenario.get("steps") or []) for scenario in scenarios)},
        "api": {"exchanges": len(api.get("exchanges") or [])},
    }
    for name, expected in counts.items():
        meta = documents[name].get("meta") or {}
        if not all(expected.values()) or any(meta.get(key) != count for key, count in expected.items()):
            errors.append(f"subscribe_refresh/{name}.json 的 meta 计数与记录不符")
    if any(not {"op", "result", "snapshot", "next_due"} <= step.keys() for step in steps):
        errors.append("subscribe_refresh/schedule.json 有不完整的记录")
    if any(not {"request", "response", "calls"} <= exchange.keys() for exchange in api.get("exchanges") or []):
        errors.append("subscribe_refresh/api.json 有不完整的记录")
    names = [scenario.get("name") for scenario in scenarios]
    if len(set(names)) != len(names):
        errors.append("subscribe_refresh/match.json 有重复场景名")
    tables = {"subscribe", "subscribehistory", "subscribeactivity", "outboxmessage"}
    for scenario in scenarios:
        name = scenario.get("name")
        if not scenario.get("steps") or any(not {"op", "args", "error", "calls"} <= step.keys() for step in scenario["steps"]):
            errors.append(f"subscribe_refresh/match.json 的场景 {name} 有不完整的记录")
        if set(scenario.get("tables") or {}) != tables:
            errors.append(f"subscribe_refresh/match.json 的场景 {name} 缺少四张表的快照")
        if "deviation" in scenario and not scenario["deviation"]:
            errors.append(f"subscribe_refresh/match.json 的场景 {name} 没有写明差异")
    return errors


def _check_subscribe_search() -> list[str]:
    """subscribe_search/（工单 #82）：三份文件齐全，条目数与 meta 一致，场景名唯一，记录完整，有意差异都写明原因。"""
    base = ROOT / "subscribe_search"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("scan", "flow", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_search 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    scans = documents["scan"].get("scans") or []
    flows = documents["flow"].get("scenarios") or []
    apis = documents["api"].get("scenarios") or []
    rounds = [item for scan in scans for item in scan.get("rounds") or []]
    results = [item.get("result") or {} for item in rounds]
    steps = [step for flow in flows for step in flow.get("steps") or []]
    exchanges = [exchange for case in apis for exchange in case.get("exchanges") or []]
    counts = {
        "scan": {
            "scans": len(scans),
            "rounds": len(rounds),
            "checkpoints": sum(len(result.get("checkpoints") or []) for result in results),
            "batches": sum(len(result.get("batches") or []) for result in results),
        },
        "flow": {"scenarios": len(flows), "steps": len(steps)},
        "api": {"scenarios": len(apis), "exchanges": len(exchanges)},
    }
    for name, expected in counts.items():
        items = (documents[name].get("meta") or {}).get("items") or {}
        if not all(expected.values()) or items != expected:
            errors.append(f"subscribe_search/{name}.json 的 meta 计数与记录不符")
    complete = {
        "scan": (results, {"checkpoints", "batches", "end", "remaining", "submitted", "calls"}),
        "flow": (steps, {"op", "args", "result", "calls", "logs", "changed"}),
        "api": (exchanges, {"request", "started", "response"}),
    }
    for name, (records, keys) in complete.items():
        if any(not keys <= record.keys() for record in records):
            errors.append(f"subscribe_search/{name}.json 有不完整的记录")
    for name, cases in (("scan", scans), ("flow", flows), ("api", apis)):
        names = [case.get("name") for case in cases]
        if len(set(names)) != len(names):
            errors.append(f"subscribe_search/{name}.json 有重复场景名")
        errors.extend(
            f"subscribe_search/{name}.json 的场景 {case.get('name')} 没有写明差异"
            for case in cases
            if "deviation" in case and not case["deviation"]
        )
    return errors


def _check_media_api() -> list[str]:
    """media_api/（工单 #77）：五份文件齐全，计数与 meta 一致，场景名唯一，记录完整，外部请求都有对应的应答。"""
    base = ROOT / "media_api"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("query", "status", "mapping", "convert", "client"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/media_api 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    entries = {name: documents[name].get("exchanges") or [] for name in ("status", "mapping")}
    for name, key in (("query", "exchanges"), ("convert", "calls"), ("client", "steps")):
        meta = documents[name].get("meta") or {}
        scenarios = documents[name].get("scenarios") or []
        entries[name] = [entry for scenario in scenarios for entry in scenario.get(key) or []]
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get(key) != len(entries[name]):
            errors.append(f"media_api/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"media_api/{name}.json 有重复场景名")
    required = {
        "query": {"request", "requests", "response", "module_errors"},
        "status": {"request", "response", "port"},
        "mapping": {"request", "response", "port", "matches"},
        "convert": {"op", "result", "requests", "port", "module_errors"},
        "client": {"op"},
    }
    for name, fields in required.items():
        if any(not fields <= entry.keys() for entry in entries[name]):
            errors.append(f"media_api/{name}.json 有不完整的记录")
    for name in ("status", "mapping"):
        if not entries[name] or (documents[name].get("meta") or {}).get("exchanges") != len(entries[name]):
            errors.append(f"media_api/{name}.json 的 meta.exchanges 与实际条目数不符")
    for name in ("query", "convert"):
        if any(request.get("route") is None and not request.get("dropped") for entry in entries[name] for request in entry.get("requests") or []):
            errors.append(f"media_api/{name}.json 有没有应答的外部请求")
        environment = documents[name].get("environment") or {}
        if not re.fullmatch(r"(\d)\1{31}", environment.get("fake_key") or ""):
            errors.append(f"media_api/{name}.json 的 environment.fake_key 不是固定假值")
    return errors


def _check_media_recognize() -> list[str]:
    """media_recognize/（工单 #90）：三份文件齐全，计数与 meta 一致，场景名唯一，记录完整，外部请求都有对应的应答。"""
    base = ROOT / "media_recognize"
    if not base.is_dir():
        return []
    errors: list[str] = []
    for name in ("recognize", "scrape", "ruletest"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"contracts/media_recognize 缺少 {name}.json")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        meta, scenarios = document.get("meta") or {}, document.get("scenarios") or []
        entries = [entry for scenario in scenarios for entry in scenario.get("exchanges") or []]
        if not entries or meta.get("scenarios") != len(scenarios) or meta.get("exchanges") != len(entries):
            errors.append(f"media_recognize/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"media_recognize/{name}.json 有重复场景名")
        fields = {"request", "requests", "response", "module_errors"} | ({"final_tree"} if name == "scrape" else set())
        if any(not fields <= entry.keys() for entry in entries):
            errors.append(f"media_recognize/{name}.json 有不完整的记录")
        if any(request.get("route") is None and not request.get("dropped") for entry in entries for request in entry.get("requests") or []):
            errors.append(f"media_recognize/{name}.json 有没有应答的外部请求")
        if any(not (scenario.get("deviation") or {"reason": True}).get("reason") for scenario in scenarios):
            errors.append(f"media_recognize/{name}.json 的有意差异没有写明理由")
        if not re.fullmatch(r"(\d)\1{31}", (document.get("environment") or {}).get("fake_key") or ""):
            errors.append(f"media_recognize/{name}.json 的 environment.fake_key 不是固定假值")
    return errors


def _check_media_details() -> list[str]:
    """media_details/（工单 #89）：两份文件齐全，计数与 meta 一致，场景名唯一，记录完整，外部请求都有对应的应答。"""
    base = ROOT / "media_details"
    if not base.is_dir():
        return []
    errors: list[str] = []
    for name in ("details", "cache"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"contracts/media_details 缺少 {name}.json")
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        meta, scenarios = document.get("meta") or {}, document.get("scenarios") or []
        entries = [entry for scenario in scenarios for entry in scenario.get("exchanges") or []]
        if not entries or meta.get("scenarios") != len(scenarios) or meta.get("exchanges") != len(entries):
            errors.append(f"media_details/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"media_details/{name}.json 有重复场景名")
        fields = {"request", "requests", "response", "module_errors"} | ({"keys"} if name == "cache" else set())
        if any(not fields <= entry.keys() for entry in entries):
            errors.append(f"media_details/{name}.json 有不完整的记录")
        if any(request.get("route") is None and not request.get("dropped") for entry in entries for request in entry.get("requests") or []):
            errors.append(f"media_details/{name}.json 有没有应答的外部请求")
        for scenario in scenarios:
            deviation = scenario.get("deviation")
            if deviation is None:
                continue
            count = len(deviation.get("paths") or [])
            if not deviation.get("reason") or not (deviation.get("connections") or count == len(scenario["exchanges"])):
                errors.append(f"media_details/{name}.json 的有意差异没有写明理由、请求路径或连接次数")
        if not re.fullmatch(r"(\d)\1{31}", (document.get("environment") or {}).get("fake_key") or ""):
            errors.append(f"media_details/{name}.json 的 environment.fake_key 不是固定假值")
    return errors


def _check_subscribe_execution() -> list[str]:
    """subscribe_execution/（工单 #75）：三份文件齐全，条目数与 meta 一致，场景名唯一，每步与每个请求都有结果和表的快照。"""
    base = ROOT / "subscribe_execution"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("rules", "repository", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_execution 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    rules = documents["rules"]
    sections = {key: value for key, value in rules.items() if key != "meta"}
    expected = {"admission", "batch_status", "checkpoints", "deferrals", "delays", "failures", "messages", "task_status", "torrents", "urls"}
    if set(sections) != expected or not all(sections.values()):
        errors.append("subscribe_execution/rules.json 的分节不完整")
    if (rules.get("meta") or {}).get("cases") != sum(len(section) for section in sections.values()):
        errors.append("subscribe_execution/rules.json 的 meta.cases 与实际条目数不符")
    tables = {"subscriptionsearchbatch", "subscriptionsearchtask", "subscriptionsitebudget", "searchsession"}
    if set(documents["repository"].get("columns") or {}) != tables:
        errors.append("subscribe_execution/repository.json 缺少四张表的列名")
    for name, key, required in (("repository", "steps", {"op", "result", "changed"}), ("api", "exchanges", {"request", "response"})):
        meta = documents[name].get("meta") or {}
        scenarios = documents[name].get("scenarios") or []
        entries = sum(len(scenario.get(key) or []) for scenario in scenarios)
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get(key) != entries:
            errors.append(f"subscribe_execution/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"subscribe_execution/{name}.json 有重复场景名")
        for scenario in scenarios:
            if not scenario.get(key) or any(not required <= entry.keys() for entry in scenario[key]):
                errors.append(f"subscribe_execution/{name}.json 的场景 {scenario.get('name')} 有不完整的记录")
            if name == "api" and set(scenario.get("tables") or {}) != tables:
                errors.append(f"subscribe_execution/api.json 的场景 {scenario.get('name')} 缺少四张表的快照")
            if any(not set(entry.get("changed") or {}) <= tables for entry in scenario.get(key) or []):
                errors.append(f"subscribe_execution/{name}.json 的场景 {scenario.get('name')} 记录了无关的表")
    return errors


def _check_subscribe_activity() -> list[str]:
    """subscribe_activity/（工单 #78）：三份文件齐全，条目数与 meta 一致，场景名唯一，每步都有结果；素材里只有合成域名。"""
    base = ROOT / "subscribe_activity"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("rules", "repository", "api"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/subscribe_activity 缺少 {name}.json"]
        text = path.read_text(encoding="utf-8")
        if set(re.findall(r"https?://([^/\"?\\]+)", text)) - {"a.example"}:
            errors.append(f"subscribe_activity/{name}.json 含有合成站点以外的地址")
        documents[name] = json.loads(text)
    rules = documents["rules"]
    sections = {key: value for key, value in rules.items() if key != "meta"}
    if set(sections) != {"datetimes", "inline", "matches", "progress", "searches", "settled"} or not all(sections.values()):
        errors.append("subscribe_activity/rules.json 的分节不完整")
    if (rules.get("meta") or {}).get("cases") != sum(len(section) for section in sections.values()):
        errors.append("subscribe_activity/rules.json 的 meta.cases 与实际条目数不符")
    if "event_id" not in (documents["repository"].get("columns") or []):
        errors.append("subscribe_activity/repository.json 缺少活动表的列名")
    for name in ("repository", "api"):
        meta = documents[name].get("meta") or {}
        scenarios = documents[name].get("scenarios") or []
        steps = sum(len(scenario.get("steps") or []) for scenario in scenarios)
        if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get("steps") != steps:
            errors.append(f"subscribe_activity/{name}.json 的 meta 计数与场景不符")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"subscribe_activity/{name}.json 有重复场景名")
        for scenario in scenarios:
            for step in scenario.get("steps") or []:
                if name == "repository":
                    complete = ("rows" in step) == step.get("changed") and ("result" in step or step.get("op") not in ("round", "returned"))
                elif "stream" in step:
                    complete = len((step.get("response") or {}).get("segments") or []) == len(step.get("actions") or []) + 1
                else:
                    complete = "file" in step or {"request", "response"} <= step.keys()
                if not complete:
                    errors.append(f"subscribe_activity/{name}.json 的场景 {scenario.get('name')} 有不完整的记录")
    return errors


def _check_system_ops() -> list[str]:
    """system_ops/（工单 #92）：三份文件齐全，条目数与 meta 一致，名称唯一，每步都有结果；进程信息不含命令行参数，请求地址只有合成密钥。"""
    base = ROOT / "system_ops"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("logs", "host", "modules"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/system_ops 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    logs, host, modules = documents["logs"], documents["host"], documents["modules"]
    counts = {
        "logs": {"scenarios": len(logs["scenarios"]), "steps": sum(len(item["steps"]) for item in logs["scenarios"])},
        "host": {"processes": len(host["processes"]), "network": len(host["network"])},
        "modules": {"scenarios": len(modules["scenarios"])},
    }
    for name, expected in counts.items():
        if any(not count or documents[name]["meta"].get(key) != count for key, count in expected.items()):
            errors.append(f"system_ops/{name}.json 的 meta 计数与内容不符")
    for name, items in (
        ("logs", logs["scenarios"]), ("host", host["processes"]), ("host", host["network"]), ("modules", modules["scenarios"]),
    ):
        names = [item.get("name") for item in items]
        if len(set(names)) != len(names):
            errors.append(f"system_ops/{name}.json 有重复名称")
    for scenario in logs["scenarios"]:
        for step in scenario["steps"]:
            if "actions" in step:
                complete = len((step.get("response") or {}).get("segments") or []) == len(step["actions"]) + 1
            else:
                complete = "file" in step or "control" in step or {"request", "response"} <= step.keys()
            if not complete:
                errors.append(f"system_ops/logs.json 的场景 {scenario['name']} 有不完整的记录")
    if any("response" not in item for item in (*host["processes"], *host["network"], *modules["scenarios"])):
        errors.append("system_ops 有没有响应的样例")
    if any(host["secret"] in json.dumps(item["response"]) for item in host["processes"]):
        errors.append("system_ops/host.json 的响应含有命令行参数或环境变量")
    urls = {request["url"] for item in modules["scenarios"] for request in item["requests"]}
    if urls - {
        "https://movie.douban.com/", "https://webservice.fanart.tv", "https://api.tmdb.example/3/movie/550?api_key=synthetic-key",
    }:
        errors.append("system_ops/modules.json 有预期之外的请求地址")
    return errors


def _check_precheck() -> list[str]:
    """precheck/（工单 #109）：条目数与 meta 一致，组内名称唯一，每个例子都有完整的 Python 结果。"""
    base = ROOT / "precheck"
    if not base.is_dir():
        return []
    path = base / "rules.json"
    if not path.is_file():
        return ["contracts/precheck 缺少 rules.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    for group in ("words", "filters", "naming", "notices"):
        cases = document[group]
        if not cases or document["meta"].get(group) != len(cases):
            errors.append(f"precheck/rules.json 的 meta 计数与 {group} 不符")
        if len({case["name"] for case in cases}) != len(cases):
            errors.append(f"precheck/rules.json 的 {group} 有重复名称")
    titles = len(document["titles"])
    for case in document["words"]:
        if not case.get("ignored") and ("errored" not in case or len(case["results"]) != titles):
            errors.append(f"precheck/rules.json 的识别词 {case['name']} 没有完整结果")
    for case in document["filters"]:
        if len(case["results"]) != (0 if case["errored"] else titles):
            errors.append(f"precheck/rules.json 的过滤规则 {case['name']} 没有完整结果")
    for case in document["naming"] + document["notices"]:
        if set(case["results"]) != {"movie", "tv"}:
            errors.append(f"precheck/rules.json 的模板 {case['name']} 没有完整结果")
    return errors


def _check_diagnosis() -> list[str]:
    """diagnosis/（工单 #93）：两份文件齐全，条目数与 meta 一致，组内名称唯一，只有合成密钥，自检结果不含测试口令。"""
    base = ROOT / "diagnosis"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("nettest", "doctor"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/diagnosis 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    nettest, doctor = documents["nettest"], documents["doctor"]
    counts = {
        "nettest": {key: len(nettest[key]) for key in ("catalogues", "addresses", "redirects", "runs", "wire")},
        "doctor": {**{key: len(cases) for key, cases in doctor["groups"].items()}, "reports": len(doctor["reports"])},
    }
    for name, expected in counts.items():
        if any(not count or documents[name]["meta"].get(key) != count for key, count in expected.items()):
            errors.append(f"diagnosis/{name}.json 的 meta 计数与内容不符")
    for name, items in (("nettest", nettest["catalogues"]), ("nettest", nettest["runs"]), *(("doctor", cases) for cases in doctor["groups"].values())):
        names = [item["name"] for item in items]
        if len(set(names)) != len(names):
            errors.append(f"diagnosis/{name}.json 有重复名称")
    keys = {key for item in nettest["catalogues"] for rule in item["rules"] for key in re.findall(r"api_key=([^&]*)", rule["url"])}
    if keys != {"synthetic-tmdb-key"}:
        errors.append("diagnosis/nettest.json 含有合成密钥以外的 TMDB 密钥")
    if any("requests" not in item or "result" not in item for item in nettest["runs"]):
        errors.append("diagnosis/nettest.json 有不完整的样例")
    if any("findings" not in item for cases in doctor["groups"].values() for item in cases):
        errors.append("diagnosis/doctor.json 有不完整的样例")
    return errors


def _check_api_docs() -> list[str]:
    """api_docs/（工单 #96）：文件齐全，条目数与 meta 一致，接口与 openapi/routes.json 相同，每条无效请求都有结果。"""
    base = ROOT / "api_docs"
    if not base.is_dir():
        return []
    errors: list[str] = []
    documents = {}
    for name in ("pages", "document", "requests", "schema"):
        path = base / f"{name}.json"
        if not path.is_file():
            return [f"contracts/api_docs 缺少 {name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    pages, document, requests, schema = (documents[name] for name in ("pages", "document", "requests", "schema"))
    operations = {f"{method.upper()} {path}" for path, item in document["document"]["paths"].items() for method in item}
    cases = [case for item in requests["operations"].values() for case in item["cases"]]
    for name, key, count in (
        ("pages", "scenarios", len(pages["scenarios"])), ("document", "operations", len(operations)),
        ("requests", "operations", len(requests["operations"])), ("requests", "cases", len(cases)),
        ("schema", "requests", len(schema["requests"])),
    ):
        if not count or documents[name]["meta"].get(key) != count:
            errors.append(f"api_docs/{name}.json 的 meta 计数与内容不符")
    text = json.dumps(document["document"], ensure_ascii=False, separators=(",", ":"))
    if hashlib.sha256(text.encode()).hexdigest() != document["meta"].get("sha256"):
        errors.append("api_docs/document.json 的摘要与内容不符")
    if any(key.startswith("x-") for key in document["document"]):
        errors.append("api_docs/document.json 含有导出信息")
    routes = json.loads((ROOT / "openapi" / "routes.json").read_text(encoding="utf-8"))["routes"]
    expected = {f"{route['method']} {route['path'].replace(':path}', '}')}" for route in routes if route["in_openapi"]}
    if operations != expected or set(requests["operations"]) != expected:
        errors.append("api_docs 的接口与 openapi/routes.json 不符，需要一起更新")
    if any(case["status"] < 400 or not (case.get("issues") or case.get("body") or case.get("unavailable")) for case in cases):
        errors.append("api_docs/requests.json 有不完整的样例")
    return errors


def _check_media() -> list[str]:
    """tmdb/、fanart/：场景数与 meta.count 一致，每个调用都有结果，引用的素材都已收录，录制里只有假密钥。"""
    errors: list[str] = []
    fake_key = re.compile(r"(\d)\1{31}")
    for group in ("tmdb", "fanart"):
        path = ROOT / group / "scenarios.json"
        if not path.is_file():
            continue
        document = json.loads(path.read_text(encoding="utf-8"))
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        materials = document.get("materials") or {}
        if meta.get("count") != len(scenarios):
            errors.append(f"{group}/scenarios.json 的 meta.count 与场景数不符")
        if not fake_key.fullmatch(meta.get("fake_api_key") or ""):
            errors.append(f"{group}/scenarios.json 的 meta.fake_api_key 不是固定假值")
        names = [scenario.get("name") for scenario in scenarios]
        if len(set(names)) != len(names):
            errors.append(f"{group}/scenarios.json 有重复场景名")
        for scenario in scenarios:
            name = scenario.get("name")
            if len(scenario.get("calls") or []) != len(scenario.get("results") or []):
                errors.append(f"{group}/scenarios.json 中 {name} 的调用数与结果数不符")
            for route in scenario.get("routes") or []:
                for response in route.get("responses") or []:
                    material = response.get("material")
                    if material and material not in materials:
                        errors.append(f"{group}/scenarios.json 中 {name} 引用了未收录的素材 {material}")
            for request in scenario.get("requests") or []:
                for key in re.findall(r"(?:^|&)api_key=([^&]*)", request.get("query") or ""):
                    if key and not fake_key.fullmatch(key):
                        errors.append(f"{group}/scenarios.json 中 {name} 的请求带了非测试密钥")
    units_file = ROOT / "tmdb" / "units.json"
    if units_file.is_file():
        document = json.loads(units_file.read_text(encoding="utf-8"))
        total = sum(len(value) for value in document.values() if isinstance(value, list))
        if document.get("meta", {}).get("count") != total:
            errors.append("tmdb/units.json 的 meta.count 与样例总数不符")
        if not document.get("constants"):
            errors.append("tmdb/units.json 缺少常量表")
    return errors


def _check_douban() -> list[str]:
    """douban/：场景数与 meta.count 一致、场景名唯一、每个调用都有结果、引用的素材已收录；
    录制的查询参数 apiKey 与表单 apikey 都是假值，Python 源码里的公开应用标识不出现在契约与素材中。"""
    errors: list[str] = []
    base = ROOT / "douban"
    path = base / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/douban/scenarios.json"]
    fake_key = re.compile(r"(\d)\1{31}")
    public_keys = ("0dad551ec0f84ed02907ff5c42e8ec70", "0ab215a8b1977939201640fa14c66bab")
    text = path.read_text(encoding="utf-8")
    document = json.loads(text)
    meta = document.get("meta") or {}
    scenarios = document.get("scenarios") or []
    materials = document.get("materials") or {}
    if meta.get("generator") != "scripts/export_douban_contract.py":
        errors.append("douban/scenarios.json 的 meta.generator 不是 scripts/export_douban_contract.py")
    if not scenarios or meta.get("count") != len(scenarios):
        errors.append("douban/scenarios.json 的 meta.count 与场景数不符或为空")
    for field in ("fake_api_key", "fake_api_key2"):
        if not fake_key.fullmatch(meta.get(field) or ""):
            errors.append(f"douban/scenarios.json 的 meta.{field} 不是固定假值")
    if not meta.get("load_ts") or not meta.get("call_ts"):
        errors.append("douban/scenarios.json 缺少固定时间戳 meta.load_ts/call_ts")
    names = [scenario.get("name") for scenario in scenarios]
    if len(set(names)) != len(names):
        errors.append("douban/scenarios.json 有重复场景名")
    for scenario in scenarios:
        name = scenario.get("name")
        if len(scenario.get("calls") or []) != len(scenario.get("results") or []):
            errors.append(f"douban/scenarios.json 中 {name} 的调用数与结果数不符")
        for route in scenario.get("routes") or []:
            for response in route.get("responses") or []:
                material = response.get("material")
                if material and material not in materials:
                    errors.append(f"douban/scenarios.json 中 {name} 引用了未收录的素材 {material}")
        for request in scenario.get("requests") or []:
            if request.get("dropped"):
                continue
            keys = re.findall(r"(?:^|&)apiKey=([^&]*)", request.get("query") or "")
            keys += re.findall(r"(?:^|&)apikey=([^&]*)", request.get("body") or "")
            if request.get("method") == "GET" and not keys:
                if request.get("connect", "").startswith("frodo."):
                    errors.append(f"douban/scenarios.json 中 {name} 的 Frodo 请求缺少 apiKey")
            for key in keys:
                if not fake_key.fullmatch(key):
                    errors.append(f"douban/scenarios.json 中 {name} 的请求带了非测试密钥")
    units_file = base / "units.json"
    if not units_file.is_file():
        errors.append("缺少 contracts/douban/units.json")
        units_text = ""
    else:
        units_text = units_file.read_text(encoding="utf-8")
        units = json.loads(units_text)
        total = sum(len(value) for value in units.values() if isinstance(value, list))
        if units.get("meta", {}).get("count") != total:
            errors.append("douban/units.json 的 meta.count 与样例总数不符")
        if not units.get("constants"):
            errors.append("douban/units.json 缺少常量表")
        for section in ("sign", "prepare_get", "handle_response", "process_search", "json_error", "zhconv"):
            if not units.get(section):
                errors.append(f"douban/units.json 缺少 {section} 样例")
    material_file = ROOT.parent / "scripts" / "fixtures" / "douban_material.json"
    material_text = material_file.read_text(encoding="utf-8") if material_file.is_file() else ""
    if not material_text:
        errors.append("缺少素材 scripts/fixtures/douban_material.json")
    for key in public_keys:
        for label, content in (("scenarios.json", text), ("units.json", units_text),
                               ("douban_material.json", material_text)):
            if key in content:
                errors.append(f"douban 的 {label} 含有真实应用标识（录制应使用假值）")
    return errors


RECOGNITION_HOSTS = (
    "api.themoviedb.org",
    "frodo.douban.com",
    "api.douban.com",
    "movie.douban.com",
    "mp-server.example",
    "share.example",
)


def _check_recognition() -> list[str]:
    """recognition/（工单 #36）：场景数、调用数、请求数与 meta 一致，场景名唯一，每个调用都有结果，
    引用的素材已收录，只连本地模拟的主机，密钥与用户标识都是固定假值，UA 已归一化。"""
    errors: list[str] = []
    path = ROOT / "recognition" / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/recognition/scenarios.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    meta = document.get("meta") or {}
    scenarios = document.get("scenarios") or []
    materials = document.get("materials") or {}
    fake_key = re.compile(r"(\d)\1{31}")
    if meta.get("generator") != "scripts/export_recognition_contract.py":
        errors.append("recognition/scenarios.json 的 meta.generator 不是 scripts/export_recognition_contract.py")
    if not scenarios or meta.get("count") != len(scenarios):
        errors.append("recognition/scenarios.json 的 meta.count 与场景数不符或为空")
    if meta.get("calls") != sum(len(s.get("calls") or []) for s in scenarios):
        errors.append("recognition/scenarios.json 的 meta.calls 与调用总数不符")
    if meta.get("requests") != sum(len(s.get("requests") or []) for s in scenarios):
        errors.append("recognition/scenarios.json 的 meta.requests 与请求总数不符")
    for field in ("fake_api_key", "fake_api_key2"):
        if not fake_key.fullmatch(meta.get(field) or ""):
            errors.append(f"recognition/scenarios.json 的 meta.{field} 不是固定假值")
    uid = meta.get("fake_user_uid") or ""
    if not re.fullmatch(r"(.)\1{63}", uid):
        errors.append("recognition/scenarios.json 的 meta.fake_user_uid 不是固定假值")
    names = [scenario.get("name") for scenario in scenarios]
    if len(set(names)) != len(names):
        errors.append("recognition/scenarios.json 有重复场景名")
    for scenario in scenarios:
        name = scenario.get("name")
        if len(scenario.get("calls") or []) != len(scenario.get("results") or []):
            errors.append(f"recognition/scenarios.json 中 {name} 的调用数与结果数不符")
        for route in scenario.get("routes") or []:
            for response in route.get("responses") or []:
                material = response.get("material")
                if material and material not in materials:
                    errors.append(f"recognition/scenarios.json 中 {name} 引用了未收录的素材 {material}")
        for request in scenario.get("requests") or []:
            host = (request.get("connect") or "").rsplit(":", 1)[0]
            if host not in RECOGNITION_HOSTS:
                errors.append(f"recognition/scenarios.json 中 {name} 连接了未模拟的主机 {host}")
            if request.get("dropped"):
                continue
            if request.get("route") is None:
                errors.append(f"recognition/scenarios.json 中 {name} 有未匹配路由的请求")
            query = request.get("query") or ""
            keys = re.findall(r"(?:^|&)(?:api_key|apiKey)=([^&]*)", query)
            keys += re.findall(r"(?:^|&)apikey=([^&]*)", request.get("body") or "")
            for key in keys:
                if not fake_key.fullmatch(key):
                    errors.append(f"recognition/scenarios.json 中 {name} 的请求带了非测试密钥")
            headers = request.get("headers") or {}
            if "x-moviepilot-user-uid" in headers and headers["x-moviepilot-user-uid"] != uid:
                errors.append(f"recognition/scenarios.json 中 {name} 的共享请求带了非测试用户标识")
            agent = headers.get("user-agent") or ""
            if host in ("mp-server.example", "share.example") and agent not in ("", "<user_agent>", "<httpx-default>"):
                errors.append(f"recognition/scenarios.json 中 {name} 的共享请求 UA 未归一化")
    return errors


def _check_download_records() -> list[str]:
    """download_records/：三份文件齐全，场景、步骤与规则样例数和 meta 一致，每个场景都有执行后的表快照。"""
    errors: list[str] = []
    base = ROOT / "download_records"
    if not base.is_dir():
        return errors
    documents = {}
    for name in ("repository", "rules", "outbox"):
        path = base / f"{name}.json"
        if not path.is_file():
            errors.append(f"缺少 contracts/download_records/{name}.json")
            continue
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    for name in ("repository", "outbox"):
        document = documents.get(name)
        if document is None:
            continue
        meta = document.get("meta") or {}
        scenarios = document.get("scenarios") or []
        if not scenarios or meta.get("scenarios") != len(scenarios):
            errors.append(f"download_records/{name}.json 的 meta.scenarios 与场景数不符")
        for scenario in scenarios:
            if "tables" not in scenario:
                errors.append(f"download_records/{name}.json 中 {scenario.get('name')} 缺少执行后的表快照")
    repository = documents.get("repository")
    if repository is not None:
        scenarios = repository.get("scenarios") or []
        if (repository.get("meta") or {}).get("steps") != sum(len(item.get("steps") or []) for item in scenarios):
            errors.append("download_records/repository.json 的 meta.steps 与步骤数不符")
        for scenario in scenarios:
            if not scenario.get("steps") or any("result" not in step for step in scenario["steps"]):
                errors.append(f"download_records/repository.json 中 {scenario.get('name')} 缺少步骤或结果")
    outbox = documents.get("outbox")
    if outbox is not None:
        for scenario in outbox.get("scenarios") or []:
            if "result" not in scenario or "published" not in scenario:
                errors.append(f"download_records/outbox.json 中 {scenario.get('name')} 缺少结果或发布记录")
    rules = documents.get("rules")
    if rules is not None:
        counts: dict[str, int] = {}
        for case in rules.get("cases") or []:
            counts[case.get("fn")] = counts.get(case.get("fn"), 0) + 1
            if "output" not in case:
                errors.append(f"download_records/rules.json 中 {case.get('fn')} 有缺少输出的样例")
        if (rules.get("meta") or {}).get("counts") != counts:
            errors.append("download_records/rules.json 的 meta.counts 与样例数不符")
        if not rules.get("now") or not rules.get("timezone"):
            errors.append("download_records/rules.json 缺少固定时钟或时区")
    return errors


def _check_mcp() -> list[str]:
    """mcp/：产物齐全且计数一致，密钥管理与 MCP 的接口都有记录，操作目录与业务输入合同、随程序提供的资源对得上。"""
    documents = {}
    for name in ("keys_schema", "keys", "catalog", "api_schema", "core", "protocol", "database", "services", "resources"):
        path = ROOT / "mcp" / f"{name}.json"
        if not path.is_file():
            return [f"缺少 contracts/mcp/{name}.json"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    protocol, services, resources = documents["protocol"], documents["services"], documents["resources"]
    counts = {
        "keys_schema": {"requests": documents["keys_schema"]["requests"]},
        "keys": {"requests": [step for scene in documents["keys"]["scenarios"]
                              for step in scene["steps"] if "http" in step],
                 "scenarios": documents["keys"]["scenarios"]},
        "catalog": {"operations": documents["catalog"]["operations"], "tools": documents["catalog"]["tools"]},
        "protocol": {"rpc": [step for group in protocol["groups"] for step in group["steps"]],
                     "rest": [step for group in protocol["rest"] for step in group["steps"]]},
        "database": {"lexical": documents["database"]["lexical"], "steps": documents["database"]["steps"]},
        "services": {"downloader": services["downloader"], "mediaserver": services["mediaserver"]},
        "resources": {"resources": resources["resources"], "reads": resources["reads"]},
    }
    for name, parts in counts.items():
        for part, items in parts.items():
            if not items or documents[name]["meta"].get(part) != len(items):
                errors.append(f"mcp/{name}.json 的 {part} 计数不符")
    operations = {item["operation_id"] for item in documents["catalog"]["operations"]}
    branches = {branch["properties"]["operation_id"]["const"] for branch in documents["api_schema"]["schema"]["oneOf"]}
    if operations != branches:
        errors.append(f"mcp/ 的操作目录与输入合同不一致：{sorted(operations ^ branches)}")
    seen = {(step["request"]["method"], step["request"]["path"].split("?")[0])
            for group in protocol["rest"] for step in group["steps"] if step["result"]["status"] in (200, 204)}
    for method, pattern in _MCP_ROUTES:
        if not any(method == found and re.fullmatch(pattern, path) for found, path in seen):
            errors.append(f"mcp/protocol.json 没有 {method} {pattern} 的成功请求")
    served = ROOT.parent / "crates/mp-mcp/resources"
    files = {f"moviepilot://{path.relative_to(served).as_posix()}": path.stat().st_size
             for path in served.rglob("*") if path.is_file()}
    if files != {item["uri"]: item["size"] for item in resources["resources"]}:
        errors.append("mcp/resources.json 与 crates/mp-mcp/resources 的文件不一致")
    return errors


def _check_plugin() -> list[str]:
    """plugin/（工单 #98）：场景与步数同 meta 一致，22 个接口都有请求，每一步都有结果，只有合成凭据。"""
    path = ROOT / "plugin" / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/plugin/scenarios.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    scenarios = document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if not scenarios or document["meta"].get("scenarios") != len(scenarios) or document["meta"].get("steps") != len(steps):
        errors.append("plugin/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("plugin/scenarios.json 有重复名称")
    if any("result" not in step for step in steps):
        errors.append("plugin/scenarios.json 有没有结果的步骤")
    seen = {(step["step"]["method"], step["step"]["path"]) for step in steps
            if step["step"]["kind"] == "http" and step["result"]["status"] == 200}
    for method, pattern in _PLUGIN_ROUTES:
        if not any(method == found and re.fullmatch(f"/plugin/{pattern}", path) for found, path in seen):
            errors.append(f"plugin/scenarios.json 没有 {method} /plugin/{pattern} 的成功请求")
    cookies = {value for scene in scenarios for item in scene["instances"]
               for key, value in (item["config"] or {}).items() if key == "cookie"}
    if not cookies <= {"contract-cookie"}:
        errors.append("plugin/scenarios.json 含有合成值以外的 Cookie")
    return errors


def _check_download_tag() -> list[str]:
    """download_tag/（工单 #99）：计数同 meta 一致，每种会改动下载器的请求都有样例，只有合成域名与 passkey。"""
    documents = {}
    for name in ("scenarios.json", "config.json"):
        path = ROOT / "download_tag" / name
        if not path.is_file():
            return [f"缺少 contracts/download_tag/{name}"]
        text = path.read_text(encoding="utf-8")
        documents[name] = (text, json.loads(text))
    errors: list[str] = []
    text, document = documents["scenarios.json"]
    scenarios = document["scenarios"]
    requests = [item for scene in scenarios for part in [scene["init"], *scene["steps"]] for item in part["requests"]]
    if document["meta"].get("scenarios") != len(scenarios) or document["meta"].get("requests") != len(requests):
        errors.append("download_tag/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("download_tag/scenarios.json 有重复名称")
    for path in ("addTags", "removeTags", "deleteTags", "setCategory", "createCategory"):
        if not any(item["path"] == f"torrents/{path}" for item in requests):
            errors.append(f"download_tag/scenarios.json 没有 torrents/{path} 的样例")
    if set(re.findall(r"passkey=([^\"&]*)", text)) - {"contract-passkey"}:
        errors.append("download_tag/scenarios.json 含有合成值以外的 passkey")
    _, document = documents["config.json"]
    for key in ("attributes", "configs", "mappings", "cache_keys", "form"):
        if not document.get(key):
            errors.append(f"download_tag/config.json 没有 {key}")
    return errors


def _check_downloader_helper() -> list[str]:
    """downloader_helper/（工单 #102）：计数同 meta 一致，每种请求与触发方式都有样例，写明插件来源，只有合成的 passkey 与路径。"""
    documents = {}
    for name in ("scenarios.json", "config.json"):
        path = ROOT / "downloader_helper" / name
        if not path.is_file():
            return [f"缺少 contracts/downloader_helper/{name}"]
        text = path.read_text(encoding="utf-8")
        documents[name] = json.loads(text)
        if set(re.findall(r"passkey=([^\"&]*)", text)) - {"contract-passkey"} or "contract-password" in text:
            return [f"downloader_helper/{name} 含有不该有的凭据"]
    errors: list[str] = []
    document = documents["scenarios.json"]
    meta, scenarios = document["meta"], document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    writes = [item for step in steps for item in step["writes"]]
    if [meta.get(key) for key in ("scenarios", "steps", "writes")] != [len(scenarios), len(steps), len(writes)]:
        errors.append("downloader_helper/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("downloader_helper/scenarios.json 有重复名称")
    if {item["path"] for item in writes} != {"addTags", "removeTags", "start", "delete"}:
        errors.append("downloader_helper/scenarios.json 的请求种类不全")
    if {step["kind"] for step in steps} != {"service", "once", "added", "source", "deleted", "wait"}:
        errors.append("downloader_helper/scenarios.json 的触发方式不全")
    paths = [item[key] for scene in scenarios for client in scene["clients"] for item in client["torrents"] for key in ("save_path", "content_path")]
    if any(not path.startswith("{root}/") for path in paths):
        errors.append("downloader_helper/scenarios.json 含有临时目录以外的路径")
    document = documents["config.json"]
    for key in ("attributes", "configs", "mappings", "form", "form_without_downloaders", "dashboards"):
        if not document.get(key):
            errors.append(f"downloader_helper/config.json 没有 {key}")
    if not re.fullmatch("[0-9a-f]{40}", document["meta"].get("plugin", {}).get("sha", "")):
        errors.append("downloader_helper/config.json 没有写明插件的来源提交")
    return errors


def _check_episode_group() -> list[str]:
    """episode_group/（工单 #103）：计数同 meta 一致，写明插件来源，改写、传图、写目录与不写都有样例，密钥与本机路径不外露。"""
    documents = {}
    for name in ("scenarios.json", "config.json"):
        path = ROOT / "episode_group" / name
        if not path.is_file():
            return [f"缺少 contracts/episode_group/{name}"]
        text = path.read_text(encoding="utf-8")
        documents[name] = (text, json.loads(text))
    errors: list[str] = []
    text, document = documents["scenarios.json"]
    meta, scenarios = document["meta"], document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if meta.get("scenarios") != len(scenarios) or meta.get("steps") != len(steps):
        errors.append("episode_group/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("episode_group/scenarios.json 有重复名称")
    if not re.fullmatch("[0-9a-f]{40}", meta.get("plugin", {}).get("sha", "")):
        errors.append("episode_group/scenarios.json 没有写明插件的来源提交")
    requests = [item["request"] for step in steps for item in step["requests"]]
    for label, found in (
        ("改写条目", any(re.fullmatch(r"POST /emby/Items/[^/]+", item) for item in requests)),
        ("上传图片", any(item.endswith("/Images/Primary") for item in requests)),
        ("写媒体目录", any(name.endswith(".jpg") for step in steps for name in step["files"])),
        ("什么都不写", any(step["requests"] and all(item["request"].startswith("GET ") for item in step["requests"]) for step in steps)),
    ):
        if not found:
            errors.append(f"episode_group/scenarios.json 没有{label}的样例")
    if "api_key" in text or "contract-emby-key" in text or re.search(r'"/(tmp|home|root|var)/', text):
        errors.append("episode_group/scenarios.json 含有密钥或本机路径")
    if set(re.findall(r"https?://([^/\"]+)", text)) - {"image.tmdb.org", "www.themoviedb.org", "movie.douban.com"}:
        errors.append("episode_group/scenarios.json 含有不该有的地址")
    _, document = documents["config.json"]
    for key in ("attributes", "apis", "configs", "migrations", "pages", "debounce", "form"):
        if not document.get(key):
            errors.append(f"episode_group/config.json 没有 {key}")
    return errors


def _check_plugin_identifiers() -> list[str]:
    """plugin_identifiers/（工单 #101）：场景与步数同 meta 一致，每一步都有结果，写明插件来源，地址与令牌都是合成的。"""
    path = ROOT / "plugin_identifiers" / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/plugin_identifiers/scenarios.json"]
    document = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    meta, scenarios = document["meta"], document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get("steps") != len(steps):
        errors.append("plugin_identifiers/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("plugin_identifiers/scenarios.json 有重复名称")
    if any("result" not in step for step in steps):
        errors.append("plugin_identifiers/scenarios.json 有没有结果的步骤")
    plugins = {"RemoteIdentifiers", "USyncIdentifiers"}
    sources = meta.get("plugins") or {}
    if set(sources) != plugins or any(not re.fullmatch("[0-9a-f]{40}", item.get("sha", "")) for item in sources.values()):
        errors.append("plugin_identifiers/scenarios.json 没有写明两件插件的来源提交")
    if set(document["plugins"]) != plugins or {scene["plugin"] for scene in scenarios} != plugins:
        errors.append("plugin_identifiers/scenarios.json 缺少插件")
    requests = [request for step in steps for request in step["result"]["requests"]]
    if not {request["authorization"] for request in requests} <= {None, f"Bearer {document['token']}"} or not document["token"].startswith("contract-"):
        errors.append("plugin_identifiers/scenarios.json 含有合成值以外的令牌")
    if any(not re.match(r"http://((words|pad)\.example|raw\.githubusercontent\.com/a/b)/", request["url"]) for request in requests):
        errors.append("plugin_identifiers/scenarios.json 含有合成值以外的地址")
    return errors


def _check_signin() -> list[str]:
    """signin/（工单 #105）：计数同 meta 一致，两份插件都写明来源，密钥、Cookie 与账号都是合成的，结果里没有账号密码。"""
    path = ROOT / "signin" / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/signin/scenarios.json"]
    text = path.read_text(encoding="utf-8")
    document = json.loads(text)
    errors: list[str] = []
    meta, scenarios, old = document["meta"], document["scenarios"], document["old"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get("steps") != len(steps):
        errors.append("signin/scenarios.json 的 meta 计数与内容不符")
    for group in (scenarios, old["scenarios"], old["rollback"]):
        if not group or len({scene["name"] for scene in group}) != len(group):
            errors.append("signin/scenarios.json 有空的一组或重复名称")
    for source in ("plugin", "old"):
        if not re.fullmatch("[0-9a-f]{40}", (meta.get(source) or {}).get("sha", "")):
            errors.append(f"signin/scenarios.json 没有写明 {source} 的来源提交")
    if not document["api_token"].startswith("contract-") or text.count(document["api_token"]) != 1:
        errors.append("signin/scenarios.json 的接口密钥不是合成值，或出现在结果里")
    everything = [*scenarios, *old["scenarios"], *old["rollback"]]
    if any(site["cookie"].strip() and "pass=contract-secret-" not in site["cookie"] for scene in everything for site in scene["sites"]):
        errors.append("signin/scenarios.json 含有合成值以外的 Cookie")
    logins = [login for step in steps for login in step["result"]["logins"]]
    if not logins or any(login["password"] != "half" and not login["password"].startswith("contract-pw") for login in logins):
        errors.append("signin/scenarios.json 没有登录的样例，或含有合成值以外的密码")
    shown = [[step["result"][key] for key in ("shown", "messages", "events", "data")] for scene in everything for step in scene["steps"]]
    if re.search("contract-(pw|secret|api-key)", json.dumps(shown, ensure_ascii=False)):
        errors.append("signin/scenarios.json 的通知、数据页或插件数据里有凭据")
    return errors


def _check_site_statistic() -> list[str]:
    """site_statistic/（工单 #104）：场景与步数同 meta 一致，每一步都有结果，写明插件来源，站点与密钥都是合成的。"""
    path = ROOT / "site_statistic" / "scenarios.json"
    if not path.is_file():
        return ["缺少 contracts/site_statistic/scenarios.json"]
    text = path.read_text(encoding="utf-8")
    document = json.loads(text)
    errors: list[str] = []
    meta, scenarios = document["meta"], document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if not scenarios or meta.get("scenarios") != len(scenarios) or meta.get("steps") != len(steps):
        errors.append("site_statistic/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("site_statistic/scenarios.json 有重复名称")
    if any("result" not in step for step in steps):
        errors.append("site_statistic/scenarios.json 有没有结果的步骤")
    if not re.fullmatch("[0-9a-f]{40}", (meta.get("plugin") or {}).get("sha", "")):
        errors.append("site_statistic/scenarios.json 没有写明插件的来源提交")
    if not document["api_token"].startswith("contract-") or text.count(document["api_token"]) != 1:
        errors.append("site_statistic/scenarios.json 的接口密钥不是合成值，或出现在结果里")
    domains = [item["domain"] for scene in scenarios for item in [*scene["sites"], *scene["rows"]]]
    if any(not domain.endswith(".example") for domain in domains):
        errors.append("site_statistic/scenarios.json 含有合成值以外的站点")
    return errors


def _check_subscribe_group() -> list[str]:
    """subscribe_group/（工单 #100）：计数同 meta 一致，八个字段都有写入的样例，两种事件都有不写的样例，只有合成域名。"""
    documents = {}
    for name in ("scenarios.json", "config.json"):
        path = ROOT / "subscribe_group" / name
        if not path.is_file():
            return [f"缺少 contracts/subscribe_group/{name}"]
        documents[name] = json.loads(path.read_text(encoding="utf-8"))
    errors: list[str] = []
    document = documents["scenarios.json"]
    scenarios = document["scenarios"]
    steps = [step for scene in scenarios for step in scene["steps"]]
    if document["meta"].get("scenarios") != len(scenarios) or document["meta"].get("steps") != len(steps):
        errors.append("subscribe_group/scenarios.json 的 meta 计数与内容不符")
    if len({scene["name"] for scene in scenarios}) != len(scenarios):
        errors.append("subscribe_group/scenarios.json 有重复名称")
    written = {field for step in steps for item in step["history"] for field in json.loads(item["content"])}
    for field in ("include", "exclude", "sites", "filter_groups", "resolution", "quality", "effect", "save_path"):
        if field not in written:
            errors.append(f"subscribe_group/scenarios.json 没有写入 {field} 的样例")
    for event in ("SubscribeAdded", "DownloadAdded"):
        if not any(step["event"] == event and not step["history"] for step in steps):
            errors.append(f"subscribe_group/scenarios.json 没有 {event} 不写入的样例")
    if any(not site["domain"].endswith(".example") for site in document["sites"]):
        errors.append("subscribe_group/scenarios.json 含有合成值以外的站点域名")
    for key in ("attributes", "configs", "texts", "pages", "form"):
        if not documents["config.json"].get(key):
            errors.append(f"subscribe_group/config.json 没有 {key}")
    return errors


_PLUGIN_ROUTES = (
    ("GET", ""), ("GET", "installed"), ("GET", "runtime"), ("GET", "sidebar_nav"), ("GET", "remotes"), ("GET", "dashboard/meta"),
    ("GET", "[A-Z][a-z]+"), ("PUT", "[A-Z][a-z]+"), ("GET", "form/[^/]+"), ("GET", "page/[^/]+"), ("GET", "dashboard/[A-Z][^/]+"),
    ("GET", "dashboard/[^/]+/[^/]+"), ("GET", "file/[^/]+/.+"), ("POST", "reload/[^/]+"), ("GET", "reset/[^/]+"),
    ("POST", "instance/[^/]+/enabled"), ("GET", "loglevel/[^/]+"), ("PUT", "loglevel/[^/]+/[^/]+"), ("DELETE", "loglevel/[^/]+/[^/]+"),
    ("GET", "runtime/capabilities"), ("GET", "runtime/[^/]+/data"), ("GET", "runtime/[^/]+/data/summary"),
)


_MCP_ROUTES = (
    ("DELETE", r"/mcp"),
    ("GET", r"/mcp/tools"),
    ("POST", r"/mcp/tools/call"),
    ("GET", r"/mcp/tools/[^/]+"),
    ("GET", r"/mcp/tools/[^/]+/schema"),
)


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

    errors.extend(_check_media())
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

    errors.extend(_check_notify())
    errors.extend(_check_douban())
    errors.extend(_check_recognition())
    errors.extend(_check_zhconv())
    errors.extend(_check_torrent())
    errors.extend(_check_storage())
    errors.extend(_check_naming())
    errors.extend(_check_classification())
    errors.extend(_check_scraping())
    errors.extend(_check_history())
    errors.extend(_check_download_records())
    errors.extend(_check_transfer())
    errors.extend(_check_transfer_execution())
    errors.extend(_check_monitor())
    errors.extend(_check_transfer_followup())
    errors.extend(_check_transfer_workflow())
    errors.extend(_check_transfer_scrape())
    errors.extend(_check_transfer_api())
    errors.extend(_check_download_tasks())
    errors.extend(_check_download_submit())
    errors.extend(_check_download_add())
    errors.extend(_check_download_pending())
    errors.extend(_check_download_batch())
    errors.extend(_check_download_transfer())
    errors.extend(_check_mediaserver())
    errors.extend(_check_image())
    errors.extend(_check_maintenance())
    errors.extend(_check_config_write())
    errors.extend(_check_system_ops())
    errors.extend(_check_diagnosis())
    errors.extend(_check_precheck())
    errors.extend(_check_api_docs())
    errors.extend(_check_message())
    errors.extend(_check_interaction())
    errors.extend(_check_mcp())
    errors.extend(_check_plugin())
    errors.extend(_check_download_tag())
    errors.extend(_check_downloader_helper())
    errors.extend(_check_episode_group())
    errors.extend(_check_plugin_identifiers())
    errors.extend(_check_signin())
    errors.extend(_check_site_statistic())
    errors.extend(_check_subscribe_group())
    errors.extend(_check_user())
    errors.extend(_check_subscribe())
    errors.extend(_check_subscribe_create())
    errors.extend(_check_subscribe_completion())
    errors.extend(_check_subscribe_refresh())
    errors.extend(_check_subscribe_search())
    errors.extend(_check_media_api())
    errors.extend(_check_media_recognize())
    errors.extend(_check_media_details())
    errors.extend(_check_search_api())
    errors.extend(_check_subscribe_execution())
    errors.extend(_check_subscribe_activity())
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
