#!/usr/bin/env python3
"""
从 Python 版导出只读接口用到的静态契约（工单 #28）：设置合同、宿主模块目录、内置媒体来源、
存储类型目录、默认分类策略、过滤规则语法，以及 JSON 输出格式与设置 revision 的对拍样例。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_api_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/api

导入 Python 版模块时 CONFIG_DIR 指向临时目录，并安装站点资源占位（与 openapi 快照相同），
不读取真实配置、数据库或网络。Rust 版在运行时读取这里的数据（``mp-api`` 的 ``catalog`` 模块），
测试再用对拍样例校验 Rust 侧的格式化、脱敏与摘要逻辑。
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_api_contract.py"

# JSON 浮点格式对拍输入（Python repr 文本，Rust 侧按 f64 解析）。
FLOAT_SAMPLES = [
    "0.0", "-0.0", "1.0", "-1.5", "0.1", "0.30000000000000004", "100.0", "1234567.0", "3.0",
    "1e-07", "1e-06", "1.5e-06", "9.99e-06", "1e-05", "1.234e-05", "0.0001", "0.001",
    "999999999999999.9", "1000000000000000.0", "9999000000000000.0", "1e+16", "1.2345e+16",
    "1e+17", "1e+21", "1e+22", "1.2345678901234568e+17", "5e-324", "1.7976931348623157e+308",
    "2.5e-10", "-2.5e+20", "123456789012345.6", "1.704541453606067", "42.0",
]

# 设置值摘要与 revision 对拍输入。
VALUE_SAMPLES: list[Any] = [
    None, True, False, 0, 42, -7, 3.5, 1e16, 1e-05, "", "themoviedb", "中文值", "x" * 205,
    [], [1, 2], [{"a": 1}], ["a", None], {}, {"b": 1, "a": [1, 2.5, None], "中": "文"},
    {f"k{i}": i for i in range(12)}, {"nested": {"z": True, "y": [{"b": 2, "a": 1}]}},
]

# 敏感字段名判定对拍输入。
SECRET_KEY_SAMPLES = [
    "password", "Password", "PASSWORD", "apikey", "apiKey", "ApiKey", "api_key", "API_KEY", "token",
    "access_token", "accessToken", "AccessToken", "refresh_token", "cookie", "Cookie", "cookies",
    "passkey", "passwd", "pwd", "secret", "client_secret", "clientSecret", "private_key", "auth_header",
    "authorization", "Authorization", "secret_key", "SECRET_KEY", "secret_access_key", "GITHUB_TOKEN",
    "REPO_GITHUB_TOKEN", "API_TOKEN", "TMDB_API_KEY", "token_count", "tokens", "max_tokens", "name",
    "host", "username", "cookiecloud_key", "COOKIECLOUD_KEY", "COOKIECLOUD_PASSWORD", "ai_agent_knowledge",
    "AI_AGENT_KNOWLEDGE", "transfer_webhook_url", "TRANSFER_WEBHOOK_URL", "db_encrypt_key",
    "COOKIECLOUD_ENCRYPT_KEY", "HTTPProxyPassword", "XMLHttpToken", "ABCToken", "abcDEFToken", "a1Token",
    "my-api-key", "my api key", "x.token", "  token  ", "", "_", "__token__", "token_", "_token",
    "DB_POSTGRESQL_PASSWORD", "PROXY_HOST", "SUPERUSER", "SUPERUSER_PASSWORD", "RESOURCE_SECRET_KEY",
    "a" * 300 + "_token", "token" + "a" * 300, "PassKey", "passKey", "AuthHeader", "authHeader",
]


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in ("fastapi", "pydantic", "pydantic-core")},
    }


def _jsonable(value: Any) -> Any:
    """枚举、元组等转成 JSON 值（模型已在调用方转储）。"""
    from enum import Enum  # noqa: PLC0415

    if isinstance(value, Enum):
        return value.value
    if isinstance(value, dict):
        return {str(_jsonable(k)): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_jsonable(v) for v in value]
    return value


def export_versions() -> dict[str, Any]:
    from app.runtime.version import get_app_version  # noqa: PLC0415
    from version import FRONTEND_VERSION  # noqa: PLC0415

    return {"app": get_app_version(), "frontend": str(FRONTEND_VERSION)}


def export_settings() -> dict[str, Any]:
    """设置合同：分组、别名、每项的静态定义与完整 JSON Schema（与 ``describe`` 输出一致）。"""
    from app.application.settings import service  # noqa: PLC0415
    from app.application.settings.contract import (  # noqa: PLC0415
        ALL_SETTING_SPECS,
        SETTING_GROUPS,
        build_value_schema,
    )

    specs = []
    for spec in ALL_SETTING_SPECS.values():
        schema = build_value_schema(spec)
        specs.append({
            "key": spec.key,
            "source": spec.source,
            "systemconfig_key": spec.systemconfig_key.value if spec.systemconfig_key else None,
            "group": spec.group,
            "label": spec.label,
            "description": spec.description,
            "declared_type": spec.declared_type,
            "sensitive": spec.sensitive,
            "generic_write_allowed": spec.generic_write_allowed,
            "update_operations": list(spec.update_operations),
            "default_match_field": spec.default_match_field,
            "preferred_operation_ids": list(spec.preferred_operation_ids),
            "dependencies": list(spec.dependencies),
            "conflicts": list(spec.conflicts),
            "apply_mode": spec.apply_mode,
            "unit": spec.unit,
            "examples": _jsonable(list(spec.examples)),
            "source_file": spec.source_file,
            "nullable": service._schema_allows_null(schema),
            "value_schema": _jsonable(schema),
        })
    return {
        "groups": sorted(SETTING_GROUPS),
        "group_aliases": service.GROUP_ALIASES,
        "key_aliases": service.SETTING_KEY_ALIASES,
        "single_key_group_aliases": {k: v for k, v in service.SINGLE_KEY_GROUP_ALIASES.items() if v},
        "specs": specs,
    }


def export_secret_keys() -> dict[str, Any]:
    from app.application.security import secrets  # noqa: PLC0415

    return {
        "field_names": sorted(secrets._SECRET_FIELD_NAMES),
        "setting_names": sorted(secrets._SECRET_SETTING_NAMES),
        "setting_endings": list(secrets._SECRET_SETTING_ENDINGS),
        "max_field_name_chars": secrets._MAX_FIELD_NAME_CHARS,
        "cases": [[name, secrets.is_secret_setting_key(name)] for name in SECRET_KEY_SAMPLES],
    }


def export_value_cases() -> list[dict[str, Any]]:
    """设置 revision、值摘要与脱敏（``redact_secret_value``）对拍样例。"""
    from app.application.settings import service  # noqa: PLC0415

    cases = []
    for value in VALUE_SAMPLES:
        cases.append({
            "value": value,
            "revision": service.build_setting_revision(value),
            "summary": service._summarize_setting_value(value),
            "summary_redacted": service._summarize_setting_value(value, redacted=True),
        })
    redact_inputs = [
        {"name": "qb", "config": {"host": "h", "password": "p", "apikey": "k", "list": [{"token": "t"}]}},
        [{"type": "x", "cookie": "c", "nested": {"Authorization": "b", "ok": 1}}],
        "plain", 1, None,
    ]
    for value in redact_inputs:
        cases.append({
            "value": value,
            "redact": service.redact_secret_value(value),
            "redact_scalar": service.redact_secret_value(value, redact_scalar=True),
            "contains_secret": service._contains_secret_field(value),
        })
    return cases


def export_json_floats() -> list[list[str]]:
    """浮点数在 pydantic（统一响应）与 ``json.dumps``（兼容分页重写、revision）下的输出。"""
    import pydantic_core  # noqa: PLC0415

    rows = []
    for text in FLOAT_SAMPLES:
        value = float(text)
        rows.append([text, pydantic_core.to_json(value).decode(), json.dumps(value)])
    return rows


def export_modules() -> dict[str, Any]:
    """宿主模块目录：静态声明、selector、开关属性与界面文案（``module.py`` 的投影）。"""
    from app.api.endpoints import module as module_endpoint  # noqa: PLC0415
    from app.runtime.capabilities.model import ActivationPolicy  # noqa: PLC0415
    from app.runtime.extensions.module.adapter import (  # noqa: PLC0415
        NON_SWITCHABLE_HOST_MODULE_IDS,
        build_host_module_registry,
    )
    from app.runtime.localization import LocaleHelper  # noqa: PLC0415

    modules = []
    # 与 ModuleManager 一致：按模块包目录名稳定排序（pkgutil 的既有发现顺序）。
    specs = sorted(build_host_module_registry().list_specs(), key=lambda item: item.source.parent.name)
    for spec in specs:
        name = str(spec.metadata["name"])
        selector = spec.selector
        modules.append({
            "id": spec.id,
            "name": name,
            "name_i18n": LocaleHelper.translate(f"system.modules.{spec.id}.name", default=name),
            "description_i18n": module_endpoint._module_description(spec.id, name, str(spec.metadata.get("type", ""))),
            "type": str(spec.metadata["type"]),
            "subtype": str(spec.metadata["subtype"]),
            "activation": spec.activation.name.lower(),
            "selector": None if selector is None else {"kind": selector.kind, "config": _jsonable(dict(selector.config))},
            "switchable": spec.activation is ActivationPolicy.BOOTSTRAP
            and spec.id not in NON_SWITCHABLE_HOST_MODULE_IDS,
            "non_switchable": spec.id in NON_SWITCHABLE_HOST_MODULE_IDS,
        })
    return {"modules": modules}


def export_media() -> dict[str, Any]:
    from app.api.endpoints import media as media_endpoint  # noqa: PLC0415

    return {
        "builtin_sources": [source.model_dump(mode="json") for source in media_endpoint._BUILTIN_MEDIA_SOURCES],
        "builtin_source_modules": _jsonable(media_endpoint._BUILTIN_MEDIA_SOURCE_MODULES),
    }


def export_storage() -> dict[str, Any]:
    from app.api.endpoints import storage as storage_endpoint  # noqa: PLC0415
    from app.application import storage  # noqa: PLC0415

    catalog = [
        {"type": key, "name": name, "icon": icon, "remote": remote}
        for key, (name, icon, remote) in storage_endpoint._STORAGE_CATALOG_META.items()
    ]
    legacy_ids = [
        [storage_type, ordinal, storage._legacy_storage_id(storage_type, ordinal)]
        for storage_type in ("local", "alipan", "u115", "rclone", "smb")
        for ordinal in range(3)
    ]
    return {"catalog": catalog, "legacy_ids": legacy_ids}


def export_classification() -> dict[str, Any]:
    from app.application.classification.configuration import build_default_classification_policy  # noqa: PLC0415

    return {"default_policy": build_default_classification_policy().model_dump(mode="json")}


def export_rules() -> dict[str, Any]:
    from app.application import filtering  # noqa: PLC0415

    return {
        "rule_string_syntax": filtering.RULE_STRING_SYNTAX,
        "rule_group_usage_default": filtering.default_rule_group_usage(),
    }


def export_system() -> dict[str, Any]:
    from app.api.endpoints import system as system_endpoint  # noqa: PLC0415
    from app.schemas.types import SystemConfigKey  # noqa: PLC0415

    return {
        "system_config_keys": [[item.name, item.value] for item in SystemConfigKey],
        "public_system_config_keys": list(system_endpoint._PUBLIC_SYSTEM_CONFIG_KEYS),
        "public_settings_keys": sorted(system_endpoint._PUBLIC_SETTINGS_KEYS),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir", required=True)
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    output = Path(args.output_dir).resolve()
    output.mkdir(parents=True, exist_ok=True)

    tmp = tempfile.mkdtemp(prefix="mpapi-")
    try:
        os.mkdir(tmp + "/config")
        os.environ.update({"HOME": tmp, "CONFIG_DIR": tmp + "/config", "MOVIEPILOT_SECRETS_DIR": "false"})
        for name in ("GITHUB_TOKEN", "API_TOKEN", "SUPERUSER"):
            os.environ.pop(name, None)
        sys.path.insert(0, python_repo)
        os.chdir(tmp)
        from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

        ensure_sites_stub()
        document = {
            "meta": _meta(python_repo),
            "versions": export_versions(),
            "settings": export_settings(),
            "secret_keys": export_secret_keys(),
            "value_cases": export_value_cases(),
            "json_floats": export_json_floats(),
            "modules": export_modules(),
            "media": export_media(),
            "storage": export_storage(),
            "classification": export_classification(),
            "rules": export_rules(),
            "system": export_system(),
        }
    finally:
        shutil.rmtree(tmp)
    path = output / "static.json"
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"只读接口静态契约输出到 {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
