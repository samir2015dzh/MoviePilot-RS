#!/usr/bin/env python3
"""
从 Python 版导出配置写入契约（工单 #85）：系统设置、识别词与过滤规则的写接口。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_config_write_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/config_write \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``schema.json``：允许通用写入的系统配置键（及 ``CustomIdentifiers``）和请求体模型的 pydantic 校验结构
  （``core_schema`` 的精简形式），以及内置过滤规则。Rust 在运行时按它校验，不是只供测试。
- ``values.json``：对每个键调用真实的 ``SystemSettingsService._prepare_systemconfig_value``，记录规范化结果或错误文本。
- ``api.json``：用 ``TestClient`` 调用真实端点，背后是启动组合根装配的 ``SystemService``、``FilterRuleService``、
  ``DirectoryAwareSystemConfigService`` 与真实 ``Settings``（配置目录是临时目录）。记录状态码、响应体、发布的配置变更
  事件，以及每次请求后的 ``app.env``、系统配置表与订阅的规则组引用。

pydantic 错误文本去掉 ``input_value``、``input_type`` 与文档链接：Rust 不回显输入值，避免带出密钥。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
GENERATOR = "scripts/export_config_write_contract.py"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    import importlib.util  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


site = _load("export_site_contract")
transfer = site.transfer

PINNED_ENV = {"TORRENT_TAG": "FROM_ENV"}
SECRET_FILES = {"OCR_HOST": "https://ocr.example.invalid"}
MANAGED_KEYS = ("CustomIdentifiers",)
ADMIN, MANAGER, USER = "admin", "manager", "user"
PRINCIPALS = {
    ADMIN: {"id": 1, "name": ADMIN, "is_superuser": True, "permissions": {}},
    MANAGER: {"id": 2, "name": MANAGER, "is_superuser": False, "permissions": {"manage": True}},
    USER: {"id": 3, "name": USER, "is_superuser": False, "permissions": {}},
}

# ---------------------------------------------------------------------------
# 校验结构
# ---------------------------------------------------------------------------
HOOKS = {
    "validate_sync_interval": "sync_interval",
    "_normalize_legacy_note": "note",
    "_normalize_empty_strings": "empty_strings",
    "_normalize_legacy_media_source": "legacy_source",
    "_normalize_category_compatibility": "category",
    "_validate_optional_media_identity": "identity",
    "_fill_completed_episode": "completed_episode",
}


def _label(node: dict[str, Any]) -> str:
    """联合类型里各分支在错误位置中的名字。"""
    kind = node["t"]
    if kind == "list":
        return f"list[{_label(node['s'])}]"
    if kind == "dict":
        return f"dict[{_label(node['k'])},{_label(node['v'])}]"
    if kind == "literal":
        return "literal[" + ",".join(repr(v) for v in node["v"]) + "]"
    if kind == "nullable":
        return f"nullable[{_label(node['s'])}]"
    if kind == "union":
        return "union[" + ",".join(choice["label"] for choice in node["s"]) + "]"
    return node["name"] if "name" in node else kind


def convert(node: dict[str, Any], defs: dict[str, Any] | None = None) -> dict[str, Any]:  # noqa: C901, PLR0911, PLR0912
    """把 ``core_schema`` 压成 Rust 校验器认识的几种节点；遇到不认识的结构直接失败。"""
    defs = defs or {}
    kind = node["type"]
    if kind == "definitions":
        return convert(node["schema"], {d["ref"]: d for d in node["definitions"]})
    if kind == "definition-ref":
        return convert(defs[node["schema_ref"]], defs)
    if kind == "default":
        return convert(node["schema"], defs)
    if kind == "nullable":
        return {"t": "nullable", "s": convert(node["schema"], defs)}
    if kind in {"any", "bool", "float"}:
        return {"t": kind}
    if kind == "int":
        return {"t": kind, **{k: node[k] for k in ("ge", "le") if k in node}}
    if kind == "str":
        return {"t": kind, **{k: node[k] for k in ("min_length", "max_length") if k in node}}
    if kind == "list":
        return {"t": kind, "s": convert(node["items_schema"], defs)}
    if kind == "tuple":
        assert "variadic_item_index" not in node
        return {"t": kind, "s": [convert(s, defs) for s in node["items_schema"]]}
    if kind == "dict":
        return {"t": kind, "k": convert(node["keys_schema"], defs) if "keys_schema" in node else {"t": "any"},
                "v": convert(node["values_schema"], defs) if "values_schema" in node else {"t": "any"}}
    if kind == "literal":
        return {"t": kind, "v": list(node["expected"])}
    if kind == "enum":
        assert node["cls"].__name__ == "MediaSource"
        return {"t": "media_source", "v": [m.value for m in node["members"]]}
    if kind == "union":
        choices = [convert(c if isinstance(c, dict) else c[0], defs) for c in node["choices"]]
        return {"t": kind, "s": [{"label": _label(c), "s": c} for c in choices]}
    if kind == "typed-dict":
        return {"t": "fields", "kind": "typed_dict", "name": node["config"]["title"], "extra": "ignore",
                "fields": [{"n": name, "req": f["required"], "s": convert(f["schema"], defs)}
                           for name, f in node["fields"].items()]}
    if kind in {"function-before", "function-after"}:
        return {"t": kind.removeprefix("function-"), "hook": HOOKS[node["function"]["function"].__name__],
                "s": convert(node["schema"], defs)}
    if kind == "model":
        extra = node["config"].get("extra_fields_behavior", "ignore")
        inner = convert(node["schema"], defs)
        return {"t": "model", "name": node["cls"].__name__, "extra": extra,
                "attributes": bool(node["config"].get("from_attributes")), "s": inner}
    if kind == "model-fields":
        return {"t": "fields", "kind": "model", "fields": [
            {"n": name, "req": f["schema"]["type"] != "default", "s": convert(f["schema"], defs)}
            for name, f in node["fields"].items()]}
    raise SystemExit(f"未支持的校验结构：{kind}")


def child_schema(payload: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from pydantic import TypeAdapter  # noqa: PLC0415

    from app.application.filtering import FilterRuleService  # noqa: PLC0415
    from app.application.settings.contract import SYSTEMCONFIG_SETTING_SPECS  # noqa: PLC0415
    from app.schemas import rule, system  # noqa: PLC0415

    settings = {}
    for spec in SYSTEMCONFIG_SETTING_SPECS.values():
        if spec.generic_write_allowed or spec.key in MANAGED_KEYS:
            adapter = TypeAdapter(spec.value_annotation)
            settings[spec.key] = {"title": adapter.validator.title, "schema": convert(adapter.core_schema)}
    requests = {model.__name__: convert(TypeAdapter(model).core_schema) for model in (
        system.SystemSettingsUpdateRequest, system.CustomIdentifiersUpdateRequest, rule.CustomFilterRuleCreateRequest,
        rule.CustomFilterRuleUpdateRequest, rule.CustomFilterRuleReorderRequest, rule.FilterRuleGroupCreateRequest,
        rule.FilterRuleGroupUpdateRequest, rule.FilterRuleGroupReorderRequest)}
    return {"settings": settings, "requests": requests, "builtin_rules": FilterRuleService.query_builtin()["rules"]}


# ---------------------------------------------------------------------------
# 取值样例
# ---------------------------------------------------------------------------
def dl(**extra: Any) -> dict[str, Any]:
    return {"name": "qb", "type": "qbittorrent", "enabled": True, "config": {"host": "http://qb.invalid"}, **extra}


SUB_FIELDS = {"quality": "WEB-DL", "filter_groups": ["组1"]}
VALUE_CASES: dict[str, list[Any]] = {
    "Downloaders": [
        None, [], [None], [dl()], [dl(default="yes", enabled=0, path_mapping=[["/a", "/b"]], unknown=1)],
        [{}], [{"name": 1}], [dl(enabled="maybe", config=[1])], [dl(path_mapping=[["/a"], ["/a", "/b", "/c"], "x", [1, 2]])],
        ["x"], {"name": "x"}, "text", [dl(default=2, enabled=[])], [dl(config=None)], [None, dl(), None]],
    "MediaServers": [
        [{"name": "emby", "type": "emby", "sync_interval": ""}], [{"name": "e", "sync_interval": " 6 "}],
        [{"name": "e", "sync_interval": "x"}], [{"name": "e", "sync_interval": 2.9}], [{"name": "e", "sync_interval": None}],
        [{"name": "e", "sync_interval": [1]}, {"name": "f", "sync_interval": True}],
        [{"name": "e", "sync_libraries": ["1", "2"]}], [{"name": "e", "sync_libraries": [1]}]],
    "Notifications": [
        [{"id": "a", "name": "n", "type": "telegram", "config": {"TOKEN": "t"}, "switchs": ["资源下载"]}], [{"name": "n"}],
        [{"switchs": "x"}]],
    "NotificationSwitchs": [[{"type": "资源下载", "action": "all"}], [{"action": None}], [{"type": "a"}, {"action": 1}]],
    "Directories": [[{"name": "d", "priority": "3", "notify": "off", "media_type": "电影"}], [{"priority": 1.5}],
                    [{"priority": "x", "storage": 1}], [{"priority": 2.0}], [{"priority": True, "extra": 1}]],
    "MountedLocalDiskDeleteEmptyDirs": [None, True, False, "true", "YES", 1, 0, 2, "x", [], 1.0, 0.5, 2.0, 2.5],
    "Storages": [[{"type": "local", "name": "本地"}], [{"id": "s1", "type": "alist", "name": "A", "config": {"token": "x"}, "more": 1}],
                 [{"type": "alist", "name": "A"}, {"type": "alist", "name": "B"}], [{"id": 1}], [{"id": "dup", "type": "a"}, {"id": "dup", "type": "b"}]],
    "IndexerSites": [[1, 2], ["3", 4.0, True], ["x"], [1.5], [None, 1], "1", {}, [[]], [" 7 "], ["1.0"], [1, "y", None, []]],
    "RssSites": [[1], []],
    "CustomReleaseGroups": [["a", "b"], "text", "", [], [1], 5, {"a": 1}, True, ["a", None]],
    "Customization": ["a;b", ["x"]],
    "ContentVariantRules": [["a => b"], 1],
    "EpisodeFormatRuleTable": [
        [{"id": "r", "name": "n", "pattern": "{ep}", "order": "2", "min_file_size_mb": 10}], [{"name": "n"}], [{}],
        [{"id": 1, "name": None, "pattern": [], "enabled": "x"}]],
    "TransferExcludeWords": [["a", ""], [1, "b"], "x"],
    "TorrentsPriority": [["torrent", "seeder"]],
    "SearchFilterRuleGroups": [["组1"], None],
    "SubscribeFilterRuleGroups": [["组1", "组1"]],
    "BestVersionFilterRuleGroups": [[""]],
    "SubscribeSearchStrategy": ["smart", "full", "single_page", "other", None, 1, ["smart"]],
    "SubscribeDefaultParams": [{}, {"quality": "WEB-DL", "min_seeders": "5", "unknown": 1}, {"quality": 1, "min_seeders": "x"},
                               {"include": None}, [], "x", None],
    "DefaultMovieSubscribeConfig": [
        {}, None, SUB_FIELDS, {"quality": "", "season": "", "save_path": "", "search_interval": "", "sites": ""},
        {"search_interval": 0}, {"search_interval": 9000}, {"search_interval": "24"}, {"sites": ["1", 2], "best_version": True},
        {"note": "[1, \"a\", 2]"}, {"note": "\"[3]\""}, {"note": "x"}, {"note": [1, "2"]}, {"note": {"a": 1}},
        {"media_source": "themoviedb", "media_id": " 12 "}, {"media_source": "themoviedb"}, {"media_id": "1"},
        {"media_source": "themoviedb", "media_id": "0"}, {"source": "douban", "media_id": "5"},
        {"source": "nope", "media_id": "5"}, {"media_source": "nope", "media_id": "5"}, {"media_source": "", "media_id": ""},
        {"media_source": " TMDB ", "media_id": "5"}, {"media_source": "plugin.x-Y_1", "media_id": "5"},
        {"media_source": "a b", "media_id": "5"}, {"media_source": 1, "media_id": "5"}, {"source": "", "media_id": "5"},
        {"source": "douban", "media_source": "imdb", "media_id": "5"}, {"media_source": "imdb", "media_id": "  "}, {"note": "[true, 1.0, 2]"},
        {"vote": "7.5", "episode_priority": {"1": "90"}}, {"vote": "x"}, {"vote": 8}, {"unknown": 1, "type": "电影"},
        {"episode_priority": {"1": "x"}}, [], "x", {"execution_status": {"state": "a"}},
        {"execution_status": {"state": "a", "phase": "b", "updated_at": "c", "can_cancel": 1}}],
    "DefaultTvSubscribeConfig": [
        {"type": "电视剧", "total_episode": 10, "lack_episode": 3}, {"type": "电视剧", "total_episode": "10", "best_version": 1, "current_priority": 100},
        {"type": "电视剧", "total_episode": 10, "completed_episode": 4}, {"filter_groups": "x"}, {"filter_groups": None}],
    "NotificationSendTime": [{"start": "08:00", "end": "23:00"}, [{"start": "08:00", "end": "23:00", "x": 1}], {"start": "08:00"}, [], [{}],
                             "x", {"start": 1, "end": 2}],
    "NotificationTemplates": [{"a": "b"}, {"a.b": 1, "c d": 2}, {"a": 1, "b": None}, []],
    "ScrapingSwitchs": [{"movie_nfo": True, "tv_nfo": "skip"}, {"a": "true"}, {"a": 1, "b": "always"}, {"a": "nope"}, {"a": None}, {"a": 0.0},
                        []],
    "CustomIdentifiers": [["a", "", None], [1], "x", []],
}
ERROR_INPUT = re.compile(r", input_value=(?:(?!, input_type=).)*, input_type=\w+\](?:\s+For further information visit https://\S+)?", re.DOTALL)


def clean(text: str) -> str:
    """去掉 pydantic 错误文本里的输入值与文档链接（统一响应会把换行折叠成空格）。"""
    return ERROR_INPUT.sub("]", text)


def _clean_all(value: Any) -> Any:
    if isinstance(value, str):
        return clean(value)
    if isinstance(value, dict):
        return {k: _clean_all(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_clean_all(v) for v in value]
    return value


def _fixed_uuids() -> None:
    """存储实例编号固定成按次序递增的值。"""
    import itertools  # noqa: PLC0415
    import uuid  # noqa: PLC0415

    counter = itertools.count(1)
    uuid.uuid4 = lambda: uuid.UUID(int=(next(counter) << 96) | (4 << 76) | (8 << 60))  # type: ignore[assignment]


def child_values(payload: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from app.application.settings.contract import ALL_SETTING_SPECS  # noqa: PLC0415
    from app.application.settings.service import SystemSettingsService  # noqa: PLC0415

    service = SystemSettingsService(None, None, None)  # type: ignore[arg-type]
    out = []
    for key, values in VALUE_CASES.items():
        for value in values:
            case: dict[str, Any] = {"key": key, "value": value}
            try:
                case["ok"] = service._prepare_systemconfig_value(  # noqa: SLF001
                    ALL_SETTING_SPECS[key], None, json.loads(json.dumps(value)), "replace", None, None, None)
            except ValueError as error:
                case["error"] = clean(str(error))
            out.append(case)
    return {"cases": out}


# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------
def req(method: str, path: str, body: Any = ..., user: str = ADMIN, **extra: Any) -> dict[str, Any]:
    return {"method": method, "path": path, "user": user, **({} if body is ... else {"body": body}), **extra}


def env(body: Any, **extra: Any) -> dict[str, Any]:
    return req("POST", "/system/env", body, **extra)


def one(key: str, *body: Any, **extra: Any) -> dict[str, Any]:
    return req("POST", f"/system/setting/{key}", *body, **extra)


def upd(key: str, value: Any = None, operation: str = "replace", **extra: Any) -> dict[str, Any]:
    return req("POST", "/system/settings", {"setting_key": key, "value": value, "operation": operation, **extra})


ENV_FILE = """# 我的配置
MY_UNKNOWN=keep me
SECRET_KEY='contract-secret-key-0123456789abcdef'
export APP_DOMAIN="mp.example.com" # 行尾注释

TMDB_LOCALE=zh
坏行没有等号
LAST_KEY='last'
"""
RULES = [{"id": "R1", "name": "规则一", "include": "a"}, {"id": "R2", "name": "规则二", "size_range": "100-200"},
         {"id": "R11", "name": "规则三"}]
GROUPS = [{"name": "组1", "rule_string": "R1 & 4K > R11", "media_type": "电影"}, {"name": "组2", "rule_string": "!R2 | CNSUB"},
          {"name": "a/b", "rule_string": "4K"}]
RULE_CONFIG = {
    "CustomFilterRules": RULES, "UserFilterRuleGroups": GROUPS, "SearchFilterRuleGroups": ["组1", "组2", "悬空"],
    "SubscribeFilterRuleGroups": ["组2"], "BestVersionFilterRuleGroups": ["组1"],
    "DefaultMovieSubscribeConfig": {"quality": "x", "filter_groups": ["组1", "a/b"]}, "DefaultTvSubscribeConfig": {"quality": "y"},
}
SUBSCRIBES = [
    {"id": 1, "name": "甲", "season": None, "type": "电影", "username": "admin", "best_version": 0, "filter_groups": ["组1", "组2"],
     "activity_key": "a1"},
    {"id": 2, "name": "乙", "season": 2, "type": "电视剧", "username": "user", "best_version": 1, "filter_groups": ["a/b"],
     "activity_key": None},
    {"id": 3, "name": "丙", "season": 1, "type": "电视剧", "username": None, "best_version": None, "filter_groups": None,
     "activity_key": "a3"},
]
RULE_SEED = {"config": RULE_CONFIG, "subscribes": SUBSCRIBES}
STALE = "sha256:" + "0" * 64


def custom(body: Any, **extra: Any) -> dict[str, Any]:
    return req("POST", "/rule/custom", body, **extra)


def group(body: Any, **extra: Any) -> dict[str, Any]:
    return req("POST", "/rule/groups", body, **extra)


ENDPOINTS = [
    env({"APP_DOMAIN": "x"}), one("Downloaders", []), upd("Downloaders", []), req("GET", "/system/identifiers"),
    req("POST", "/system/identifiers", {"identifiers": ["x"]}), custom({"rule_id": "N", "name": "n"}),
    req("PUT", "/rule/custom/reorder", {"rule_ids": ["R1"]}), req("PUT", "/rule/custom/R1", {"name": "x"}),
    req("DELETE", "/rule/custom/R2"), group({"name": "n", "rule_string": "4K"}),
    req("PUT", "/rule/groups/reorder", {"group_names": ["组1"]}), req("PUT", "/rule/groups/组1", {"new_name": "x"}),
    req("DELETE", "/rule/groups/组1")]


def api_scenarios() -> list[dict[str, Any]]:
    return [
        {"name": "权限：写接口只给超级管理员", **RULE_SEED, "requests": [
            *({**r, "user": user} for user in (USER, MANAGER) for r in ENDPOINTS),
            req("GET", "/rule/builtin", user=USER)]},
        {"name": "部署设置：批量保存", "requests": [
            env({"APP_DOMAIN": "new.example.com", "NGINX_PORT": 3001, "MEDIASERVER_SYNC_INTERVAL": "12", "SUBSCRIBE_SEARCH": True}),
            env({"APP_DOMAIN": "new.example.com"}), env({}), env({"NOT_A_KEY": 1}),
            env({"TORRENT_TAG": "x", "TMDB_LOCALE": "en", "PROXY": "x"}), env({"OCR_HOST": "https://other.invalid"}),
            env({"OCR_HOST": SECRET_FILES["OCR_HOST"]}), env({"NGINX_PORT": " 3002 ", "COOKIECLOUD_BLACKLIST": "a.com,b.com"}),
            env({"RMT_MEDIAEXT": [".mkv", ".mp4"]}), env({"RUST_ACCEL": "false"}), env({"API_TOKEN": "0123456789abcdef-token"}),
            env({"PROXY_HOST": ""}), env({"PROXY_HOST": None})]},
        {"name": "部署设置：特殊字符不会注入出额外的键", "requests": [
            env({"APP_DOMAIN": "a\nEVIL=1"}), env({"APP_DOMAIN": "a'\nEVIL='1"}), env({"APP_DOMAIN": 'q"uo\'te # not a comment'}),
            env({"APP_DOMAIN": "back\\slash\\'"}), env({"APP_DOMAIN": "a\r\nEVIL=1\rX=2"}), env({"APP_DOMAIN": "空 格\t制表"}),
            env({"MOVIE_RENAME_FORMAT": "{{title}}{% if year %} ({{year}}){% endif %}/{{title}} # '\"\\n"})]},
        {"name": "部署设置：没有末尾换行与空文件", "env_file": "A=1\nTMDB_LOCALE=zh", "requests": [
            env({"APP_DOMAIN": "x"}), env({"TMDB_LOCALE": "en"})]},
        {"name": "部署设置：文件不存在", "env_file": None, "requests": [env({"APP_DOMAIN": "x"})]},
        {"name": "部署设置：数据库备份校验", "requests": [
            env({"DB_BACKUP_CRON": "bad", "APP_DOMAIN": "x"}), env({"DB_BACKUP_CRON": "0 25 * * *"}), env({"DB_BACKUP_CRON": 5}),
            env({"DB_BACKUP_CRON": " 0 3 * * * "}), env({"DB_BACKUP_CRON": ""}), env({"DB_BACKUP_PATH": 1}), env({"DB_BACKUP_PATH": ["x"]}),
            env({"DB_BACKUP_RETENTION_DAYS": True}), env({"DB_BACKUP_RETENTION_DAYS": -1}), env({"DB_BACKUP_RETENTION_DAYS": "7.5"}),
            env({"DB_BACKUP_RETENTION_DAYS": 7.0}), env({"DB_BACKUP_RETENTION_DAYS": None}), env({"DB_BACKUP_RETENTION_DAYS": " 7 "}),
            env({"DB_BACKUP_MAX_COUNT": "007"}), env({"DB_BACKUP_MAX_COUNT": "+7"}), env({"DB_BACKUP_MAX_COUNT": [1]}),
            env({"DB_BACKUP_MAX_COUNT": 0, "DB_BACKUP_ENABLE": True})]},
        {"name": "部署设置：更换 GitHub 令牌清除授权元数据", "config": {"GithubAuth": {"user": "old"}}, "requests": [
            env({"APP_DOMAIN": "y"}), env({"GITHUB_TOKEN": "ghp_contract"})]},
        {"name": "部署设置：请求体", "requests": [
            env([]), env(None), env("x"), req("POST", "/system/env"), req("POST", "/system/env", raw="{bad"),
            req("POST", "/system/env", raw="{}", content_type="text/plain")]},
        {"name": "单项设置：部署设置", "requests": [
            one("APP_DOMAIN", "one.example.com"), one("APP_DOMAIN", "one.example.com"), one("NGINX_PORT", 3005), one("DEV", True),
            one("NOT_EXIST", 1), one("PROXY", "x"), one("TORRENT_TAG", "x"), one("RMT_SUBEXT", [".srt"]), one("PROXY_HOST"),
            one("PROXY_HOST", None), one("app_domain", "x"), one("model_dump", 1)]},
        {"name": "单项设置：系统配置", "requests": [
            one("Downloaders", [dl(), None, {}, "", 0]), one("Downloaders", [dl()]), one("Downloaders", []), one("Downloaders", None),
            one("Downloaders"), one("Notifications", {"free": "form"}), one("Customization", "a\nb"), one("Customization", True),
            one("Customization", 5), one("Customization", 1.0), one("Customization", 2.0), one("Customization", 1.5),
            one("Customization", ""), one("MountedLocalDiskDeleteEmptyDirs", False), one("MediaRecognizeShareCount", 3),
            one("Customization", raw="x", content_type="text/plain"), one("Customization", raw="[1"),
            one("CustomIdentifiers", ["a => b", "", "c"]), one("IndexerSites", [1, 0, 2])]},
        {"name": "单项设置：规则组级联清理", **RULE_SEED, "requests": [
            one("UserFilterRuleGroups", [GROUPS[0], "x", GROUPS[2]]), one("UserFilterRuleGroups", [GROUPS[0], GROUPS[2]]),
            one("UserFilterRuleGroups", None), one("CustomFilterRules", [])]},
        {"name": "单项设置：存储", "requests": [
            one("Storages", [{"type": "local", "name": "本地"}, {"type": "alist", "name": "A", "config": {"url": "u"}}]),
            one("Storages", [{"type": "local", "name": "本地"}, {"type": "alist", "name": "A", "config": {"url": "u"}}]),
            one("Storages", [{"id": "dup", "type": "a", "name": "1"}, {"id": "dup", "type": "b", "name": "2"}]), one("Storages", "x"),
            one("Storages", ["x"]), upd("Storages", {"name": "B", "type": "rclone"}, "upsert_list_item"),
            upd("Storages", {"name": "A"}, "remove_list_item")]},
        {"name": "单项设置：目录", "policy": True, "requests": [
            one("Directories", [{"name": "d1", "download_path": "/d", "media_type": "tv", "x": 1}]),
            one("Directories", [{"name": "d1", "download_path": "/d", "media_type": "电视剧", "x": 1}]),
            one("Directories", [{"name": "d1", "media_type": "anime"}]), one("Directories", ["x"]), one("Directories", {"a": 1}),
            one("Directories", [{"priority": "x"}]), one("Directories", [{"media_type": 5}]),
            one("Directories", [{"name": "d", "media_type": "电影", "media_category": "a/../b"}]),
            one("Directories", [{"name": "d", "media_type": "电影", "media_category_id": "nope"}]),
            one("Directories", [{"name": "d", "media_type": "电影", "media_category": "旧/路径"}]),
            one("Directories", [{"name": "d", "media_type": "<movie>", "media_category_id": "<category>"}]),
            upd("Directories", {"name": "e", "media_type": "movie", "priority": 2}, "upsert_list_item"), one("Directories", [])]},
        {"name": "统一设置：部署设置", "requests": [
            upd("APP_DOMAIN", "s.example.com"), upd("app-domain", "s.example.com"), upd("NGINX_PORT", "3010"), upd("NOPE", 1), upd("", 1),
            upd("TORRENT_TAG", "x"), upd("GITHUB_TOKEN", "ghp_secret"), upd("APP_DOMAIN", "t", expected_revision=STALE),
            upd("APP_DOMAIN", "t", expected_revision="<current>"), upd("APP_DOMAIN", "x", "merge_dict"),
            upd("RMT_SUBEXT", ".zzz", "upsert_list_item"), upd("COOKIECLOUD_PASSWORD", " pad ")]},
        {"name": "统一设置：系统配置", "config": {"NotificationClearBefore": {"x": "1"}}, "requests": [
            upd("Downloaders", [dl(config={"host": "h", "password": "p1"})]), upd("Downloaders", [dl(config={"host": "h", "password": "p1"})]),
            upd("下载器", dl(config={"host": "h2", "password": "p2"}), "upsert_list_item"),
            upd("Downloaders", dl(name="qb2"), "upsert_list_item"), upd("Downloaders", {"name": "qb2"}, "remove_list_item"),
            upd("Downloaders", None, "remove_list_item", match_value="qb"), upd("Downloaders", {"type": "x"}, "upsert_list_item"),
            upd("Downloaders", None, "upsert_list_item"), upd("Downloaders", {}, "merge_dict"),
            upd("Downloaders", [{"name": 1}]), upd("Downloaders", [], expected_revision=STALE),
            upd("Downloaders", None, expected_revision="<current>"), upd("Downloaders", None, expected_revision="<current>"),
            upd("IndexerSites", 3, "upsert_list_item"), upd("IndexerSites", 4, "upsert_list_item"), upd("IndexerSites", 3, "remove_list_item"),
            upd("IndexerSites", {"a": 1}, "remove_list_item"), upd("ScrapingSwitchs", {"a": True, "b": "skip"}, "merge_dict"),
            upd("ScrapingSwitchs", {"c": "always"}, "merge_dict", remove_keys=["a", "zz"]), upd("ScrapingSwitchs", [1], "merge_dict"),
            upd("ScrapingSwitchs", {"a": True}, "upsert_list_item"), upd("DefaultMovieSubscribeConfig", SUB_FIELDS),
            upd("DefaultMovieSubscribeConfig", {"quality": ""}, "merge_dict"), upd("CustomFilterRules", []), upd("CustomIdentifiers", []),
            upd("NotificationClearBefore", {}), upd("MediaServers", [{"name": "e", "config": {"apikey": "k"}}]),
            upd("Notifications", [{"id": "1", "name": "n", "config": {"TELEGRAM_TOKEN": "t"}}])]},
        {"name": "统一设置：请求体", "requests": [
            req("POST", "/system/settings", {}), req("POST", "/system/settings", []), req("POST", "/system/settings"),
            req("POST", "/system/settings", {"setting_key": 1, "operation": "x", "remove_keys": [1], "match_field": 1, "expected_revision": ""}),
            req("POST", "/system/settings", {"setting_key": "a", "remove_keys": None, "expected_revision": "x" * 129}),
            req("POST", "/system/settings", raw="{bad")]},
        {"name": "识别词", "config": {"CustomIdentifiers": ["a", 1, None, "b"]}, "requests": [
            req("GET", "/system/identifiers"), req("POST", "/system/identifiers", {"identifiers": ["x"], "expected_identifiers": ["a"]}),
            req("POST", "/system/identifiers", {"identifiers": ["x => y", ""], "expected_identifiers": ["a", "b"]}),
            req("POST", "/system/identifiers", {"identifiers": ["x => y", ""], "expected_identifiers": ["x => y", ""]}),
            req("POST", "/system/identifiers", {"identifiers": ["z"]}), req("POST", "/system/identifiers", {"identifiers": ["z"]}),
            req("POST", "/system/identifiers", {}), req("GET", "/system/identifiers"),
            req("POST", "/system/identifiers", {"identifiers": ["n"], "expected_identifiers": []}),
            req("POST", "/system/identifiers", {"identifiers": [1], "expected_identifiers": "x"}), req("POST", "/system/identifiers", []),
            req("POST", "/system/identifiers")]},
        {"name": "内置规则", "requests": [
            req("GET", "/rule/builtin"), req("GET", "/rule/builtin", query="rule_ids=HDR&rule_ids=4K&rule_ids=none")]},
        {"name": "自定义规则：新增", **RULE_SEED, "requests": [
            custom({"rule_id": " N1 ", "name": " 新规则 ", "include": " x ", "exclude": "", "size_range": "1-2.5", "seeders": "5",
                    "publish_time": "60"}),
            custom({"rule_id": "R1", "name": "别的"}), custom({"rule_id": "R9", "name": "规则一"}), custom({"rule_id": "4K", "name": "x"}),
            custom({"rule_id": "中文", "name": "x"}), custom({"rule_id": " ", "name": "x"}), custom({"rule_id": "A", "name": " "}),
            custom({"rule_id": "A", "name": "x", "size_range": "a"}), custom({"rule_id": "A", "name": "x", "size_range": "5-1"}),
            custom({"rule_id": "A", "name": "x", "publish_time": ">5"}), custom({"rule_id": "A", "name": "x", "seeders": "-1"}),
            custom({"rule_id": "A", "name": "x", "seeders": "٣"}), custom({"rule_id": "B", "name": "y", "size_range": "１-２"}),
            custom({"rule_id": 1}), custom([]), custom({"rule_id": "C", "name": "z", "seeders": 5})]},
        {"name": "自定义规则：修改与删除", **RULE_SEED, "requests": [
            req("PUT", "/rule/custom/R2", {"name": "改名", "size_range": ""}), req("PUT", "/rule/custom/R2", {}),
            req("PUT", "/rule/custom/R1", {"new_rule_id": "RX"}), req("PUT", "/rule/custom/RX", {"new_rule_id": "R2"}),
            req("PUT", "/rule/custom/RX", {"new_rule_id": "HDR"}), req("PUT", "/rule/custom/none", {"name": "x"}),
            req("PUT", "/rule/custom/RX", {"seeders": "x"}), req("DELETE", "/rule/custom/RX"), req("DELETE", "/rule/custom/none"),
            custom({"rule_id": "FREE1", "name": "可删"}), req("DELETE", "/rule/custom/FREE1"), req("PUT", "/rule/custom/RX", {"name": 1})]},
        {"name": "自定义规则：排序", **RULE_SEED, "requests": [
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R11", "R1", "R2"], "expected_rule_ids": ["R1", "R2", "R11"]}),
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R1", "R2", "R11"], "expected_rule_ids": ["R1", "R2", "R11"]}),
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R1", "R1", "R2"]}), req("PUT", "/rule/custom/reorder", {"rule_ids": ["R1"]}),
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R1", " ", "R2"]}), req("PUT", "/rule/custom/reorder", {}),
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R11", "R1", "R2"]}),
            req("PUT", "/rule/custom/reorder", {"rule_ids": ["R11", "R1", "R2"], "expected_rule_ids": ["R1"]})]},
        {"name": "损坏的规则配置", "config": {"CustomFilterRules": [{"name": "缺编号"}], "UserFilterRuleGroups": [{"rule_string": "4K"}]}, "requests": [
            req("PUT", "/rule/custom/reorder", {"rule_ids": []}), req("PUT", "/rule/groups/reorder", {"group_names": []}),
            group({"name": "n", "rule_string": "4K"})]},
        {"name": "带空值或未知字段的规则配置", "config": {
            "CustomFilterRules": [{"id": "R1", "name": "一", "include": None}], "UserFilterRuleGroups": [{"name": "组", "rule_string": "4K", "x": 1}]},
         "requests": [
            custom({"rule_id": "R2", "name": "二"}), group({"name": "n", "rule_string": "4K"}), req("DELETE", "/rule/groups/组"),
            one("UserFilterRuleGroups", [{"name": "组", "rule_string": "4K", "category": None}]),
            group({"name": "n", "rule_string": "4K"}), one("CustomFilterRules", [{"id": "R1", "name": "一"}]),
            one("UserFilterRuleGroups", [{"name": "组", "rule_string": "4K"}]), custom({"rule_id": "R2", "name": "二"})]},
        {"name": "类型错误的规则配置", "config": {"CustomFilterRules": [{"id": 1}], "UserFilterRuleGroups": ["x"]}, "requests": [
            custom({"rule_id": "R2", "name": "二"}), group({"name": "n", "rule_string": "4K"})]},
        {"name": "规则组：新增", **RULE_SEED, "requests": [
            group({"name": " 新组 ", "rule_string": "R1&4K>!BLU", "media_type": "TV", "category": " 国产 "}),
            group({"name": "组1", "rule_string": "4K"}), group({"name": " ", "rule_string": "4K"}), group({"name": "x", "rule_string": ""}),
            group({"name": "x", "rule_string": "4K > "}), group({"name": "x", "rule_string": "UNKNOWN & ABC & 4K"}),
            group({"name": "x", "rule_string": "4K", "category": "c"}), group({"name": "x", "rule_string": "4K", "media_type": "anime"}),
            group({"name": "x"}), group({"name": "y", "rule_string": "4K", "media_type": ""})]},
        {"name": "规则组：改名与删除级联", **RULE_SEED, "requests": [
            req("PUT", "/rule/groups/组1", {"new_name": "新名", "media_type": "tv"}), req("PUT", "/rule/groups/新名", {"rule_string": "4K"}),
            req("PUT", "/rule/groups/新名", {"new_name": "组2"}), req("PUT", "/rule/groups/none", {"new_name": "x"}),
            req("PUT", "/rule/groups/a/b", {"new_name": "c/d/e"}), req("DELETE", "/rule/groups/c/d/e"), req("DELETE", "/rule/groups/新名"),
            req("DELETE", "/rule/groups/none"), req("PUT", "/rule/groups/组2", {"media_type": "", "category": ""}),
            req("DELETE", "/rule/groups/组2")]},
        {"name": "规则组：排序", **RULE_SEED, "requests": [
            req("PUT", "/rule/groups/reorder", {"group_names": ["a/b", "组1", "组2"], "expected_group_names": ["组1", "组2", "a/b"]}),
            req("PUT", "/rule/groups/reorder", {"group_names": ["组1", "组2", "a/b"], "expected_group_names": ["x"]}),
            req("PUT", "/rule/groups/reorder", {"group_names": ["组1"]}), req("PUT", "/rule/groups/reorder", {"group_names": "x"})]},
        {"name": "规则组：没有任何配置", "requests": [
            group({"name": "首个", "rule_string": "4K"}), custom({"rule_id": "A", "name": "a"}), req("DELETE", "/rule/groups/首个")]},
    ]


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    os.environ.update(PINNED_ENV)
    secrets = Path(os.environ["HOME"]) / "secrets"
    secrets.mkdir()
    for name, value in SECRET_FILES.items():
        (secrets / name).write_text(value, encoding="utf-8")
    os.environ["MOVIEPILOT_SECRETS_DIR"] = str(secrets)
    env_path = Path(os.environ["CONFIG_DIR"]) / "app.env"
    env_path.parent.mkdir(exist_ok=True)
    env_path.write_text(ENV_FILE, encoding="utf-8")
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    _fixed_uuids()
    import asyncio  # noqa: PLC0415
    import copy  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.context import get_host_runtime  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import identifier, rule  # noqa: PLC0415
    from app.api.endpoints import settings as settings_endpoint  # noqa: PLC0415
    from app.api.endpoints import system as system_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.classification.configuration import build_default_classification_policy  # noqa: PLC0415
    from app.application.settings.service import build_setting_revision, resolve_setting_spec  # noqa: PLC0415
    from app.db.adapters.subscription import TransactionalSubscriptionRepository  # noqa: PLC0415
    from app.db.session import AsyncSessionFactory, SessionFactory, async_session_scope  # noqa: PLC0415
    from app.db.adapters.transaction import TransactionalWriteRunner  # noqa: PLC0415
    from app.db.uow import configure_transaction_runners  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.category import ClassificationPolicyState  # noqa: PLC0415
    from app.startup.composition import configuration as composition  # noqa: PLC0415
    from app.startup.composition import subscription as subscription_composition  # noqa: PLC0415
    from app.startup.composition import system as system_composition  # noqa: PLC0415

    assert settings.CONFIG_PATH == env_path.parent, settings.CONFIG_PATH
    policy = build_default_classification_policy()
    state = json.loads(ClassificationPolicyState(active=policy.model_copy(update={"revision": 1})).model_dump_json())
    movie = next(c for c in policy.categories if str(getattr(c.media_type, "value", c.media_type)) == "电影" and c.enabled)

    runner = TransactionalWriteRunner(sync_session=SessionFactory, async_session=async_session_scope)
    configure_transaction_runners(sync=runner.sync, async_=runner.async_)

    class Executor:
        async def run(self, func: Any, *args: Any) -> Any:
            return await asyncio.to_thread(func, *args)

    composed = asyncio.run(composition.compose_configuration(executor=Executor(), settings=settings))
    composition.publish_configuration(composed, settings)
    events: list[dict[str, Any]] = []

    async def record(etype: Any, data: Any, handler_id: str | None = None, **_: Any) -> None:
        assert etype.name == "ConfigChanged"
        events.append({"key": sorted(data.key), "value": copy.deepcopy(data.value), "change_type": data.change_type, "handler": handler_id})

    system_composition.eventmanager.async_send_event_strict = record  # type: ignore[method-assign]

    def mutation_scope() -> Any:
        return subscription_composition.async_rule_group_mutation_scope(composed.system_config.publish_many)

    system_service = system_composition.compose_system_service(
        settings=composed.settings, system_config=composed.system_service, rule_group_mutation=mutation_scope)
    runtime = SimpleNamespace(system=system_service, subscription=SimpleNamespace(
        standalone=TransactionalSubscriptionRepository(SessionFactory, AsyncSessionFactory),
        async_rule_group_mutation_scope=mutation_scope))

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return SimpleNamespace(is_active=True, **PRINCIPALS[request.headers["x-contract-user"]])

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    for router in (system_endpoint.router, settings_endpoint.router, identifier.router):
        app.include_router(router, prefix="/api/v1/system")
    app.include_router(rule.router, prefix="/api/v1/rule")
    app.dependency_overrides.update({
        auth_deps.get_current_user: principal, auth_deps.get_current_user_async: principal, get_host_runtime: lambda: runtime})
    client = TestClient(app, raise_server_exceptions=False)

    def tables() -> dict[str, Any]:
        with SessionFactory() as db:
            config = {k: json.loads(v) if v is not None else None for k, v in db.execute(text(
                "SELECT key, value::text FROM systemconfig WHERE key <> 'MediaClassificationPolicy' ORDER BY key"))}
            groups = [[i, json.loads(g) if g is not None else None] for i, g in db.execute(text(
                "SELECT id, filter_groups::text FROM subscribe ORDER BY id"))]
            activities = [[key, kind, source, json.loads(details)] for key, kind, source, details in db.execute(text(
                "SELECT activity_key, kind, source, details::text FROM subscribeactivity ORDER BY id"))]
        return {"config": config, "subscribe_groups": groups, "activities": activities}

    initial = {name: copy.deepcopy(getattr(settings, name)) for name in type(settings).model_fields}
    scenarios = []
    for scenario in api_scenarios():
        env_file = scenario.get("env_file", ENV_FILE)
        if env_file is None:
            env_path.unlink(missing_ok=True)
        else:
            env_path.write_text(env_file, encoding="utf-8")
        for name, value in initial.items():
            settings.__dict__[name] = copy.deepcopy(value)
        config = dict(scenario.get("config", {}))
        if scenario.get("policy"):
            config["MediaClassificationPolicy"] = state
        with SessionFactory() as db:
            db.execute(text("TRUNCATE systemconfig, subscribe, subscribeactivity RESTART IDENTITY"))
            for key, value in config.items():
                db.execute(text("INSERT INTO systemconfig (key, value) VALUES (:k, CAST(:v AS json))"),
                           {"k": key, "v": json.dumps(value, ensure_ascii=False)})
            for row in scenario.get("subscribes", []):
                values = {**row, "filter_groups": json.dumps(row["filter_groups"], ensure_ascii=False) if row["filter_groups"] else None}
                db.execute(text("INSERT INTO subscribe (id, name, season, type, username, best_version, filter_groups, activity_key, state) VALUES "
                                "(:id, :name, :season, :type, :username, :best_version, CAST(:filter_groups AS json), :activity_key, 'R')"), values)
            db.commit()
        composed.system_config.load_snapshot()
        exchanges = []
        for request in scenario["requests"]:
            # 键按契约文件里的顺序（排序后）发送，两侧看到相同的键顺序。
            request = json.loads(json.dumps(request, ensure_ascii=False, sort_keys=True).replace("<movie>", "电影").replace("<category>", movie.id))  # noqa: PLW2901
            body = request.get("body")
            if isinstance(body, dict) and body.get("expected_revision") == "<current>":
                spec = resolve_setting_spec(body["setting_key"])
                source = composed.settings if spec.source == "settings" else composed.system_service
                body["expected_revision"] = build_setting_revision(source.get(spec.key))
            events.clear()
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "raw" in request or "body" in request:
                kwargs["content"] = (request["raw"] if "raw" in request else json.dumps(body, ensure_ascii=False)).encode()
                kwargs["headers"]["content-type"] = request.get("content_type", "application/json")
            url = "/api/v1" + request["path"] + ("?" + request["query"] if "query" in request else "")
            response = client.request(request["method"], url, **kwargs)
            exchanges.append({"request": request, "status": response.status_code, "json": _clean_all(response.json()),
                              "events": copy.deepcopy(events),
                              "env_file": env_path.read_bytes().decode("utf-8") if env_path.exists() else None, **tables()})
        scenarios.append({"name": scenario["name"], "env_file": env_file, "config": config,
                          "subscribes": scenario.get("subscribes", []), "exchanges": exchanges})
    return {"environment": PINNED_ENV, "secret_files": SECRET_FILES, "scenarios": scenarios}


CHILDREN = {"schema": child_schema, "values": child_values, "api": child_api}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t85")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001

    schema = transfer._run_child("schema", python_repo)  # noqa: SLF001
    transfer._write(output / "schema.json", {"meta": meta({  # noqa: SLF001
        "settings": len(schema["settings"]), "requests": len(schema["requests"]), "builtin_rules": len(schema["builtin_rules"])}), **schema})
    values = transfer._run_child("values", python_repo)  # noqa: SLF001
    transfer._write(output / "values.json", {"meta": meta({"cases": len(values["cases"])}), **values})  # noqa: SLF001
    api = site._with_database(args.pg_url, args.pg_prefix, lambda url, extra: transfer._run_child(  # noqa: SLF001
        "api", python_repo, {"db_url": url}, extra))
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(api["scenarios"]), "exchanges": exchanges,
        "normalization": {"error": "pydantic 错误文本去掉 input_value、input_type 与文档链接", "uuid": "uuid4 换成按次序递增的固定值"}}), **api})
    print(f"schema {len(schema['settings'])} 个键，values {len(values['cases'])} 例，api {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
