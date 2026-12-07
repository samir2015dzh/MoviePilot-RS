#!/usr/bin/env python3
"""
从 Python 版导出配置契约（工单 #24）：字段全集、加载与回写场景、转换细节。

必须用 Python 仓的虚拟环境运行（需要 pydantic-settings 与 python-dotenv），只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_config_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/config

每个场景在独立子进程里导入 ``app.runtime.config``（导入时就会构造 settings），环境变量、
``app.env`` 与 secrets 目录都放在临时目录，输出里的临时路径替换成 ``<tmp>``。
``secrets.token_urlsafe`` 被替换成返回 ``<token_urlsafe:N>`` 的确定值，随机默认值与
API_TOKEN 自动生成因此可以逐字节比对。上游内置的第三方接口密钥默认值不进仓库，
输出中替换为 ``<redacted-default>``，字段表只记录其 sha256。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_config_contract.py"
REDACTED = "<redacted-default>"
# 上游内置的第三方接口密钥默认值，不写入本仓库。
REDACTED_FIELDS = ("TMDB_API_KEY", "FANART_API_KEY")
BASE_PATH = "/usr/bin:/bin"

# ---------------------------------------------------------------------------
# 场景定义
# ---------------------------------------------------------------------------

# 加载场景：env 为子进程环境变量（会与基础变量合并），app_env 为 app.env 原文（None 表示不存在），
# secrets 为 secrets 目录文件（None 表示关闭 secrets 来源），updates 为加载后依次调用 update_setting。
LOAD_CASES: list[dict[str, Any]] = [
    {"id": "defaults"},
    {
        "id": "priority_init_env_dotenv_secrets",
        "init": {"PORT": "4"},
        "env": {"PORT": "1", "NGINX_PORT": "11"},
        "app_env": "PORT=2\nNGINX_PORT=12\nTZ=Europe/Paris\n",
        "secrets": {"PORT": "3", "NGINX_PORT": "13", "TZ": "Asia/Tokyo", "HOST": "127.0.0.2"},
    },
    {
        "id": "priority_env_over_dotenv_over_secrets",
        "env": {"PORT": "1"},
        "app_env": "PORT=2\nNGINX_PORT=12\n",
        "secrets": {"PORT": "3", "NGINX_PORT": "13", "API_V1_STR": "/api/v9"},
    },
    {
        "id": "bool_conversions_dotenv",
        "app_env": (
            "DEBUG=1\nDEV=yes\nMOVIEPILOT_SAFE_MODE=maybe\nBTRFS_FSID_DEDUP=TRUE\nDB_ECHO=off\n"
            "GLOBAL_IMAGE_CACHE=\nFANART_ENABLE=No\nSITE_MESSAGE=0\nSUBSCRIBE_SEARCH=On\n"
        ),
    },
    {
        "id": "int_conversions_dotenv",
        "app_env": (
            "PORT=03001\nNGINX_PORT=abc\nLOG_MAX_FILE_SIZE=1_0\nTEMP_FILE_DAYS=' 5 '\n"
            "MEMORY_GC_INTERVAL=1.0\nDB_POOL_RECYCLE=+7\nDB_POOL_TIMEOUT=\nLOG_BACKUP_COUNT=-3\n"
            "BATCH_WRITE_SIZE=_1\nASYNC_FILE_QUEUE_SIZE=1__0\n"
        ),
    },
    {
        "id": "float_conversions_dotenv",
        "app_env": "WRITE_TIMEOUT=1\nENCODING_DETECTION_MIN_CONFIDENCE=abc\n",
    },
    {
        "id": "float_exponent_dotenv",
        "app_env": "WRITE_TIMEOUT=1e-5\nENCODING_DETECTION_MIN_CONFIDENCE=1_0.5\n",
    },
    {
        "id": "float_large_dotenv",
        "app_env": "WRITE_TIMEOUT=12345678901234567890\nENCODING_DETECTION_MIN_CONFIDENCE=.5\n",
    },
    {
        "id": "str_conversions_dotenv",
        "app_env": "HOST='  127.0.0.1 '\nTZ=\"Asia/Shanghai \"\nPROJECT_NAME=Movie Pilot\nAPP_DOMAIN=\n",
    },
    {
        "id": "optional_conversions_dotenv",
        "app_env": (
            "PROXY_HOST=\nDEFAULT_SUB=\nGITHUB_PROXY=\nAUTO_DOWNLOAD_USER=' a,b '\n"
            "COOKIECLOUD_ENABLE_LOCAL=y\nCOOKIECLOUD_INTERVAL=\nCOOKIECLOUD_KEY=fake-key\n"
        ),
    },
    {
        "id": "optional_int_lax_env",
        "env": {"COOKIECLOUD_INTERVAL": " 1_000 ", "COOKIECLOUD_ENABLE_LOCAL": "Off"},
    },
    {
        "id": "optional_int_decimal_dotenv",
        "app_env": "COOKIECLOUD_INTERVAL=' 2.0 '\n",
    },
    {"id": "optional_bool_invalid_is_error", "env": {"COOKIECLOUD_ENABLE_LOCAL": "maybe"}},
    {"id": "optional_int_invalid_is_error", "app_env": "COOKIECLOUD_INTERVAL=1.5\n"},
    {"id": "constraint_ge_is_error", "env": {"API_WORKERS": "0"}},
    {
        "id": "constraint_error_after_writeback",
        "app_env": "DEBUG=1\nPLUGIN_RELEASE_TIMEOUT=301\nCLOAKBROWSER_MAX_CONCURRENCY=0\n",
    },
    {
        "id": "lists_json",
        "app_env": (
            "RMT_SUBEXT=[\".srt\", \".ASS\"]\nANIME_GENREIDS=[\"16\", 7, 8.0, true]\n"
            "DOWNLOAD_TMPEXT='[]'\nSECURITY_IMAGE_DOMAINS=[\"例子.cn\"]\n"
        ),
    },
    {"id": "list_comma_env_is_error", "env": {"RMT_SUBEXT": ".a,.b"}},
    {"id": "list_empty_env_is_error", "env": {"ALLOWED_HOSTS": ""}},
    {"id": "list_comma_dotenv_is_error", "app_env": "DEBUG=1\nRMT_SUBEXT=.a\n"},
    {"id": "list_item_type_is_error", "app_env": "ALLOWED_HOSTS=[1]\n"},
    {"id": "list_not_array_is_error", "env": {"ALLOWED_HOSTS": "\"*\""}},
    {"id": "env_error_before_dotenv_error", "env": {"RMT_AUDIOEXT": "x"}, "app_env": "RMT_SUBEXT=x\n"},
    {
        "id": "dicts_deep_merge",
        "env": {
            "MODULE_ENABLE": "{\"a\": true, \"c\": \"yes\"}",
            "DB_CONNECT_ARGS": "{\"x\": {\"y\": 1}, \"n\": null}",
        },
        "app_env": (
            "MODULE_ENABLE={\"b\": false, \"a\": false}\n"
            "DB_CONNECT_ARGS={\"x\": {\"z\": 2}, \"w\": 3.5}\n"
        ),
    },
    {"id": "dict_value_type_is_error", "app_env": "MODULE_ENABLE={\"a\": 2}\n"},
    {
        "id": "media_sources_dotenv",
        "app_env": "SEARCH_SOURCE=bangumi, douban ,IMDB\nRECOGNIZE_SOURCE=tvdb\nSCRAP_SOURCE=themoviedb\n",
    },
    {"id": "api_token_short_dotenv", "app_env": "API_TOKEN=short\n"},
    {"id": "api_token_strip_dotenv", "app_env": "API_TOKEN=' fake-token-abcdefghijkl '\n"},
    {"id": "api_token_empty_dotenv", "app_env": "API_TOKEN=\n"},
    {"id": "api_token_short_env", "env": {"API_TOKEN": "short"}},
    {
        "id": "env_invalid_falls_back_without_write",
        "env": {"PORT": "abc", "DEBUG": "maybe", "HOST": " 0.0.0.0 "},
        "app_env": "TZ=UTC\n",
    },
    {
        "id": "secrets_values",
        "secrets": {
            "PORT": "4000\n",
            "DEBUG": "yes",
            "TZ": "  Europe/Berlin  ",
            "RMT_SUBEXT": "[\".x\"]",
            "COOKIECLOUD_INTERVAL": "1_0",
            "DB_CONNECT_ARGS": "{\"a\": 1}",
            "SECRET_KEY": "\ufefffake-secret-key-from-file\r\n",
            "API_TOKEN": "fake-api-token-0123456789",
            "debug": "true",
            "UNKNOWN_FIELD": "1",
        },
    },
    {
        "id": "secrets_invalid_are_skipped",
        "secrets": {
            "DEBUG": "maybe",
            "PORT": "",
            "API_TOKEN": "short",
            "MODULE_ENABLE": "notjson",
            "API_WORKERS": "0",
            "ALLOWED_HOSTS": "[1]",
            "HOST": "   ",
            "NGINX_PORT": "1.5",
        },
    },
    {
        "id": "secrets_shadowed_and_protected",
        "app_env": "DEBUG=1\nSUPERUSER=from-env-file\nPORT=03002\n",
        "secrets": {"DEBUG": "false", "SUPERUSER": "from-secret", "PORT": "abc"},
    },
    {
        "id": "secrets_subdirectory_entry",
        "secrets": {"PORT/": None, "HOST": "127.0.0.3"},
    },
    {"id": "secrets_dir_is_file", "secrets_file": True},
    {"id": "secrets_dir_missing", "env": {"MOVIEPILOT_SECRETS_DIR": "<tmp>/missing"}},
    {"id": "secrets_disabled_empty", "env": {"MOVIEPILOT_SECRETS_DIR": "", "SECRETS_DIR": "<tmp>/secrets"},
     "secrets": {"PORT": "4000"}},
    {"id": "secrets_fallback_dir", "env": {"MOVIEPILOT_SECRETS_DIR": None, "SECRETS_DIR": " <tmp>/secrets "},
     "secrets": {"PORT": "4000"}},
    {"id": "secrets_disabled_off", "env": {"MOVIEPILOT_SECRETS_DIR": " OFF "}, "secrets": {"PORT": "4000"}},
    {"id": "secrets_tilde_dir", "env": {"MOVIEPILOT_SECRETS_DIR": "~/sec"}, "home_secrets": {"PORT": "4001"}},
    {
        "id": "dotenv_syntax",
        "env": {"FAKE_BASE": "/srv"},
        "app_env": (
            "# comment\n"
            "export TZ=${FAKE_BASE}/x\n"
            "PROJECT_NAME='${FAKE_BASE}'\n"
            "APP_DOMAIN=\"a\\nb\\t\\\"c\\\"\" # trailing\n"
            "TMDB_LOCALE=en # comment\n"
            "SUPERUSER=a#b\n"
            "AUTH_SITE='it\\'s \\\\ ok'\n"
            "badline\n"
            "LOG_LEVEL\n"
            "  'FRONTEND_PATH' = /web \n"
            "OCR_HOST=${MISSING:-http://fallback}\n"
            "MP_SERVER_HOST=${TMDB_LOCALE}/${MISSING}\n"
            "TORRENT_TAG=\"multi\nline\"\n"
            "FANART_LANG=x\n"
            "FANART_LANG=y\n"
        ),
    },
    {"id": "dotenv_bom_crlf_rewritten", "app_env": "\ufeffDEBUG=1\r\nHOST=a\rTZ=b\r\n"},
    {"id": "dotenv_unknown_keys_ignored", "app_env": "FOO=1\nport=9\nDB_TYPE=postgresql\n"},
    {"id": "db_type_env_sqlite", "env": {"DB_TYPE": " SQLite "}},
    {"id": "db_type_env_postgresql", "env": {"DB_TYPE": " PostgreSQL "}},
    {"id": "db_type_env_empty_overrides_file", "env": {"DB_TYPE": ""}, "app_env": "DB_TYPE=sqlite\n"},
    {"id": "db_type_file_sqlite", "app_env": "DB_TYPE=sqlite\n"},
    {"id": "db_type_file_without_value", "app_env": "DB_TYPE\n"},
    {"id": "db_type_file_interpolated", "env": {"FAKE_DB": "MySQL"}, "app_env": "DB_TYPE=${FAKE_DB}\n"},
    {"id": "config_dir_from_dotenv", "app_env": "CONFIG_DIR=<tmp>/other\nDEBUG=1\n"},
    {
        "id": "update_basic",
        "app_env": "# keep me\nTZ=UTC\nPORT=3005 # inline\nexport HOST=127.0.0.1\n",
        "updates": [
            ["PORT", "8080"],
            ["PORT", 8080],
            ["PORT", "abc"],
            ["NGINX_PORT", 3000],
            ["DEBUG", True],
            ["DEV", "yes"],
            ["DB_ECHO", "maybe"],
            ["HOST", " 0.0.0.0 "],
            ["TZ", None],
            ["NOT_A_FIELD", 1],
            ["CONFIG_PATH", "/x"],
            ["update_setting", 1],
            ["WRITE_TIMEOUT", 2],
            ["ENCODING_DETECTION_MIN_CONFIDENCE", "1e-5"],
            ["TMDB_LOCALE", "a'b\\c"],
            ["COOKIECLOUD_INTERVAL", ""],
            ["COOKIECLOUD_INTERVAL", "5"],
            ["DEFAULT_SUB", None],
            ["PROXY_HOST", "http://127.0.0.1:7890"],
            ["PROXY_HOST", ""],
            ["SEARCH_SOURCE", "bangumi,douban"],
            ["RECOGNIZE_SOURCE", ""],
            ["RMT_SUBEXT", [".a", "é", "\u4e2d"]],
            ["MODULE_ENABLE", {"b": True, "a": False}],
            ["DB_CONNECT_ARGS", {"statement_cache_size": 0, "x": [1, 2.5, None]}],
            ["ANIME_GENREIDS", None],
            ["COOKIECLOUD_ENABLE_LOCAL", "true"],
            ["PORT", 3001.0],
            ["DEBUG", 1],
        ],
    },
    {
        "id": "update_api_token",
        "updates": [
            ["API_TOKEN", "short"],
            ["API_TOKEN", "fake-token-0123456789abcdef"],
            ["API_TOKEN", " fake-token-0123456789abcdef "],
            ["API_TOKEN", ""],
            ["API_TOKEN", None],
            ["API_TOKEN", 12345678901234567890],
        ],
    },
    {
        "id": "update_site_user_agent",
        "updates": [
            ["SITE_USER_AGENT", "Fake/1.0 (bad\u0001)"],
            ["SITE_USER_AGENT", "Fake/1.0 中文"],
            ["SITE_USER_AGENT", "Fake/1.0\t(ok)"],
            ["SITE_USER_AGENT", ""],
            ["RUST_ACCEL", False],
        ],
    },
    {
        "id": "update_blocked_by_env_and_secret",
        "env": {"PORT": "3001", "TZ": "UTC"},
        "secrets": {"HOST": "127.0.0.1", "NGINX_PORT": "3000"},
        "updates": [
            ["PORT", 9000],
            ["PORT", "abc"],
            ["HOST", "127.0.0.1"],
            ["HOST", "0.0.0.0"],
            ["NGINX_PORT", 3000.0],
            ["NGINX_PORT", "3000"],
            ["TZ", "UTC"],
        ],
    },
    {
        "id": "update_creates_file",
        "app_env": None,
        "updates": [["DEBUG", True], ["PROXY_HOST", None]],
    },
    {
        "id": "update_preserves_mode",
        "app_env": "TZ=UTC",
        "app_env_mode": 0o644,
        "updates": [["DEBUG", "on"], ["TZ", None]],
    },
    {
        "id": "update_settings_batch",
        "app_env": "DEBUG=true\n",
        "update_many": {"DEBUG": False, "PORT": "x", "MISSING": 1, "TZ": "UTC"},
    },
]

# 转换函数场景：直接调用 Settings.generic_type_converter(value, original, annotation, default, field)。
CONVERTER_CASES: list[list[Any]] = [
    ["DEBUG", "true", False], ["DEBUG", "TRUE", True], ["DEBUG", "1", "1"], ["DEBUG", " yes ", "yes"],
    ["DEBUG", "maybe", False], ["DEBUG", "", False], ["DEBUG", 2, False], ["DEBUG", 0.0, True],
    ["DEBUG", [1], False], ["DEBUG", None, False], ["DEBUG", None, None], ["DEBUG", True, "True"],
    ["PORT", "3001", 3001], ["PORT", "03001", 3001], ["PORT", " 12 ", 12], ["PORT", "1_000", 1000],
    ["PORT", "+5", 5], ["PORT", "-0", 0], ["PORT", "1.0", 1], ["PORT", "abc", 1], ["PORT", "", 1],
    ["PORT", 1.5, 1], ["PORT", True, 1], ["PORT", [1], 1], ["PORT", None, 3001], ["PORT", 7, "7"],
    ["PORT", "\u00a012\u2003", 12], ["PORT", "\u001c12", 12],
    ["WRITE_TIMEOUT", "1", 1], ["WRITE_TIMEOUT", 1, 1.0], ["WRITE_TIMEOUT", "1.0", 1.0],
    ["WRITE_TIMEOUT", "inf", 1.0], ["WRITE_TIMEOUT", "-Infinity", 1.0], ["WRITE_TIMEOUT", "1e16", 1.0],
    ["WRITE_TIMEOUT", "0.0001", 1.0], ["WRITE_TIMEOUT", "0.00001", 1.0], ["WRITE_TIMEOUT", "123456789.125", 1.0],
    ["WRITE_TIMEOUT", "1_0.5", 1.0], ["WRITE_TIMEOUT", "abc", 1.0], ["WRITE_TIMEOUT", True, 1.0],
    ["WRITE_TIMEOUT", "-0", 1.0], ["WRITE_TIMEOUT", "1.", 1.0], ["WRITE_TIMEOUT", "0x10", 1.0],
    ["HOST", " a ", "a"], ["HOST", "a", "a"], ["HOST", 5, "5"], ["HOST", True, "x"], ["HOST", 1.5, "x"],
    ["HOST", ["a", 1], "x"], ["HOST", {"k": "v"}, "x"], ["HOST", "", "x"], ["HOST", None, "x"],
    ["PROXY_HOST", "", None], ["PROXY_HOST", "", ""], ["PROXY_HOST", " p ", " p "], ["PROXY_HOST", None, None],
    ["DEFAULT_SUB", "", "zh-cn"], ["DEFAULT_SUB", "", ""], ["GITHUB_PROXY", "", ""],
    ["COOKIECLOUD_INTERVAL", "", 5], ["COOKIECLOUD_INTERVAL", " 7 ", 7], ["COOKIECLOUD_INTERVAL", 7, 7],
    ["COOKIECLOUD_ENABLE_LOCAL", "", True], ["COOKIECLOUD_ENABLE_LOCAL", "maybe", True],
    ["RMT_SUBEXT", [".a"], [".a"]], ["RMT_SUBEXT", [".a"], [".b"]], ["RMT_SUBEXT", ".a,.b", [".a"]],
    ["RMT_SUBEXT", None, [".a"]], ["ANIME_GENREIDS", None, [16]], ["ANIME_GENREIDS", [16], [16.0]],
    ["MODULE_ENABLE", {"a": True}, {"a": True}], ["MODULE_ENABLE", {"a": True, "b": False}, {"b": False, "a": True}],
    ["API_TOKEN", None, None], ["API_TOKEN", None, "x"], ["API_TOKEN", None, ""], ["API_TOKEN", "", "None"],
    ["API_TOKEN", "short", "x"], ["API_TOKEN", " fake-token-0123456789 ", "fake-token-0123456789"],
    ["API_TOKEN", ["fake-token-0123456789"], "x"], ["API_TOKEN", 12345678901234567, "x"],
    ["SEARCH_SOURCE", "bangumi, douban ,IMDB", "x"], ["SEARCH_SOURCE", "tvdb", "themoviedb"],
    ["SEARCH_SOURCE", None, "themoviedb"], ["SEARCH_SOURCE", 0, "themoviedb"], ["SEARCH_SOURCE", " , ", "x"],
    ["SEARCH_SOURCE", ["douban"], "x"], ["SCRAP_SOURCE", "themoviedb,douban", "themoviedb,douban"],
]

# pydantic 宽松校验场景：TypeAdapter(annotation).validate_python(value)。
LAX_CASES: dict[str, list[Any]] = {
    "bool": ["yes", " yes ", "Y", "T", "TRUE", "On", "f", "N", "2", 2, 1, 0, 1.0, 0.0, 0.5, "", None, "1.0", [True]],
    "int": [" 12 ", "1_000", "_1", "1__0", "1_", "1.0", "1.00", "1.", "1.5", "+5", "-0", "0012", True, False,
            1.0, 1.5, "", None, "1e3", "0x10", "\t7\n", [1], "1 2"],
    "float": [" 1.5 ", "1_0.5", "1e3", ".5", "5.", True, 3, "0x10", "", "1_000", None, "1e400", "abc"],
    "str": [1, True, 1.5, None, "x", " x ", [1]],
    "Optional[str]": [None, "", "x", 1],
    "Optional[bool]": ["", None, "no", "maybe"],
    "Optional[int]": [None, "", "3", "3.0"],
    "list[str]": [["a"], [1], "a", ["a", None], [], {"a": 1}],
    "list[int]": [["16"], [True], [1.0], [1.5], ["x"], [None]],
    "dict[str, bool]": [{"a": "yes"}, {"a": 2}, {"a": None}, [], {"a": 1.0}],
    "dict[str, Any]": [{"a": [1]}, [], "x", {}],
}

# python-dotenv 解析场景：dotenv_values(stream=...)，环境变量为 env。
DOTENV_PARSE_CASES: list[dict[str, Any]] = [
    {"text": "A=1\nB=2\n"},
    {"text": "A=1\r\nB='x\r\ny'\rC=3"},
    {"text": "\ufeffA=1\n"},
    {"text": "export A=1\nexport  B = 2 \nexportC=3\n"},
    {"text": "A = 'single ${HOME}'\nB=\"double ${HOME}\"\nC=${HOME}\nD=$HOME\n", "env": {"HOME": "/h"}},
    {"text": "A=${X:-def}\nB=${X:-}\nC=${A}${A}\nD=${}\nE=${X\nF=${X:-a}b}\n"},
    {"text": "A=x\nB=${A}\nA=y\nC=${A}\n", "env": {"A": "env"}},
    {"text": "A=\"esc \\n \\t \\\\ \\' \\\" \\a \\b \\f \\r \\v \\x41 \\u0041\"\n"},
    {"text": "A='esc \\n \\\\ \\' \\\"'\n"},
    {"text": "A=unquoted # comment\nB=unq#notcomment\nC=a  b  \nD=  \nE=\nF\n"},
    {"text": "A='unterminated\nB=2\n"},
    {"text": "A=\"multi\nline\" # c\nB=2\n"},
    {"text": "A='x' trailing\nB=2\n"},
    {"text": "=novalue\n  # indented comment\n\n\n  C=3\n"},
    {"text": "'Q K'=1\n\"DQ\"=2\nK-1.x=3\n"},
    {"text": "A=1 #c\nB=\"2\"#c\nC='3' #c\n"},
    {"text": "A=\t'tabbed'\nB=\\\nC=1\n"},
    {"text": "A=é\nB=\u4e2d\u6587\n"},
    {"text": "#only comment"},
    {"text": ""},
]

# set_key / unset_key 场景：原文、操作、结果原文。
DOTENV_WRITE_CASES: list[dict[str, Any]] = [
    {"text": None, "op": ["set", "A", "1"]},
    {"text": "", "op": ["set", "A", "1"]},
    {"text": "A=0\n", "op": ["set", "A", "1"]},
    {"text": "# c\nA=0 # inline\nB=2", "op": ["set", "A", "x'y\\z"]},
    {"text": "B=2", "op": ["set", "A", "1"]},
    {"text": "A=1\nA=2\n", "op": ["set", "A", "3"]},
    {"text": "export A=1\n", "op": ["set", "A", "3"]},
    {"text": "bad line\nA=1\r\n", "op": ["set", "C", "multi\nline"]},
    {"text": "A='unterminated\nB=2\n", "op": ["set", "B", "3"]},
    {"text": "A=1\nB=2\n", "op": ["unset", "A"]},
    {"text": "A=1\nB=2\nA=3", "op": ["unset", "A"]},
    {"text": "B=2\n", "op": ["unset", "A"]},
    {"text": None, "op": ["unset", "A"]},
    {"text": "\ufeffA=1\r\nB=2\r\n", "op": ["unset", "B"]},
]

# Python str()/json.dumps 场景。
PYSTR_CASES: list[Any] = [
    None, True, False, 0, -12, 1.0, -0.0, 0.1, 1e16, 1e15, 123456789012345678.0, 1e-4, 1e-5, 1.5e-7,
    2.5, 1 / 3, 1e22, 5e-324, "plain", "it's", 'say "hi"', "both ' \"", "tab\there\nnl\\", "\x00\x7f\x85",
    "é中😀", [], ["a", 1, None, True, 2.0], {"k": "v", "n": [1, {"x": False}]}, {},
]

# 派生属性场景：Settings.model_construct(**values) 后读取属性；is_docker/frozen 在子进程中替换。
PROPERTY_CASES: list[dict[str, Any]] = [
    {"id": "config_dir_set", "values": {"CONFIG_DIR": "/data/mp"}},
    {"id": "docker", "values": {}, "docker": True},
    {"id": "frozen", "values": {}, "frozen": True},
    {"id": "config_dir_empty_docker", "values": {"CONFIG_DIR": ""}, "docker": True},
    {
        "id": "paths_custom",
        "values": {"CONFIG_DIR": "/data/mp", "PACKAGE_CACHE_ROOT": "~/pkg", "DB_BACKUP_PATH": "bk/sub"},
        "env": {"HOME": "/home/fake"},
    },
    {
        "id": "paths_absolute",
        "values": {"CONFIG_DIR": "/data/mp", "PACKAGE_CACHE_ROOT": "  ", "DB_BACKUP_PATH": "/backup"},
    },
    {"id": "backup_tilde", "values": {"CONFIG_DIR": "/c", "DB_BACKUP_PATH": "~/bk"}, "env": {"HOME": "/home/fake"}},
    {"id": "big_memory", "values": {"CONFIG_DIR": "/c", "BIG_MEMORY_MODE": True, "META_CACHE_EXPIRE": 2}},
    {"id": "small_memory_default_meta", "values": {"CONFIG_DIR": "/c"}},
    {"id": "proxy_host", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": " http://u:p@Proxy.Local:7890/x "},
     "env": {"HTTPS_PROXY": "http://ignored"}},
    {"id": "proxy_env_https_only", "values": {"CONFIG_DIR": "/c"}, "env": {"https_proxy": " http://s:1 "}},
    {"id": "proxy_env_both", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": " "},
     "env": {"HTTP_PROXY": "http://h:1", "https_proxy": "http://s:2", "HTTPS_PROXY": " "}},
    {"id": "proxy_none", "values": {"CONFIG_DIR": "/c"}},
    {"id": "proxy_server_no_scheme", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": "localhost:7890"}},
    {"id": "proxy_server_plain", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": "127.0.0.1"}},
    {"id": "proxy_server_socks", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": "socks5://[::1]:1080"}},
    {"id": "proxy_server_bad_port", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": "http://h:99999"}},
    {"id": "proxy_server_userinfo", "values": {"CONFIG_DIR": "/c", "PROXY_HOST": "http://us%40er:p%3Aw@h"}},
    {"id": "db_default", "values": {"CONFIG_DIR": "/c"}},
    {
        "id": "db_quoted",
        "values": {"CONFIG_DIR": "/c", "DB_POSTGRESQL_USERNAME": "us er@x", "DB_POSTGRESQL_PASSWORD": "p@ss:/w~d",
                   "DB_POSTGRESQL_DATABASE": "d b", "DB_POSTGRESQL_PORT": ""},
    },
    {"id": "db_no_password", "values": {"CONFIG_DIR": "/c", "DB_POSTGRESQL_PASSWORD": ""}},
    {"id": "db_socket", "values": {"CONFIG_DIR": "/c", "DB_POSTGRESQL_HOST": " /var/run/postgresql"}},
    {"id": "db_socket_no_port", "values": {"CONFIG_DIR": "/c", "DB_POSTGRESQL_HOST": "/tmp/pg sock",
                                           "DB_POSTGRESQL_PORT": ""}},
    {
        "id": "github",
        "values": {"CONFIG_DIR": "/c", "GITHUB_TOKEN": "fake-gh-token",
                   "REPO_GITHUB_TOKEN": "u1/r1:fake-a, u2/r2 : fake-b ,bad,u3/r3:,:x,a:b:c"},
    },
    {"id": "github_none", "values": {"CONFIG_DIR": "/c", "REPO_GITHUB_TOKEN": "u1/r1:fake-a"}},
    {
        "id": "rename_and_images",
        "values": {"CONFIG_DIR": "/c", "TV_RENAME_FORMAT": "\\\\a//b\\c/", "MOVIE_RENAME_FORMAT": "//x///y//",
                   "TMDB_IMAGE_DOMAIN": "img.example"},
    },
]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------


def _child_setup(python_repo: str) -> Any:
    """替换随机令牌并导入配置模块。"""
    import secrets

    secrets.token_urlsafe = lambda nbytes=None: f"<token_urlsafe:{nbytes}>"  # type: ignore[assignment]
    sys.path.insert(0, python_repo)
    import logging

    logging.disable(logging.CRITICAL)
    import app.runtime.config as config  # noqa: PLC0415

    return config


def _jsonable(value: Any) -> Any:
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, dict):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable(v) for v in value]
    if isinstance(value, float) and (value != value or value in (float("inf"), float("-inf"))):
        return {"$float": repr(value)}
    return value


def _field_values(config: Any, settings: Any) -> dict[str, Any]:
    return {name: _jsonable(getattr(settings, name)) for name in config.Settings.model_fields}


def _error_info(error: BaseException) -> dict[str, Any]:
    name = type(error).__name__
    info: dict[str, Any] = {"kind": name}
    if name == "SettingsError":
        message = str(error)
        info["field"] = message.split('"')[1]
        info["source"] = message.split('"')[3]
    elif name == "ValidationError":
        info["fields"] = sorted({str(item["loc"][0]) for item in error.errors()})  # type: ignore[attr-defined]
    else:
        info["message"] = str(error)
    return info


def child_load(python_repo: str, case: dict[str, Any]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    try:
        config = _child_setup(python_repo)
    except Exception as error:  # noqa: BLE001
        return {"error": _error_info(error)}
    settings = config.settings
    if case.get("init"):
        settings = config.Settings(**case["init"])
    result["values"] = _field_values(config, settings)
    result["secret_fields"] = sorted(settings._secret_fields)
    if case.get("updates"):
        outcomes = []
        for key, value in case["updates"]:
            success, message = settings.update_setting(key, value)
            outcomes.append({"key": key, "value": value, "success": success, "message": message})
        result["updates"] = outcomes
        result["values_after_update"] = _field_values(config, settings)
    if case.get("update_many"):
        outcome = settings.update_settings(case["update_many"])
        result["update_many"] = {k: {"success": v[0], "message": v[1]} for k, v in outcome.items()}
        result["values_after_update"] = _field_values(config, settings)
    return result


def child_units(python_repo: str) -> dict[str, Any]:
    config = _child_setup(python_repo)
    from dotenv import dotenv_values, set_key, unset_key  # noqa: PLC0415
    from pydantic import TypeAdapter  # noqa: PLC0415
    from typing import Any as AnyType, Dict, List, Optional  # noqa: PLC0415

    settings_cls = config.Settings
    converter = []
    for field_name, value, original in CONVERTER_CASES:
        field = settings_cls.model_fields[field_name]
        default = field.default
        if field.default_factory is not None:
            default = "<PydanticUndefined>"
        converted, needs_update = settings_cls.generic_type_converter(
            value, original, field.annotation, field.default, field_name
        )
        if repr(converted) == "PydanticUndefined":
            converted = "<PydanticUndefined>"
        converter.append({
            "field": field_name, "value": _jsonable(value), "original": _jsonable(original),
            "converted": _jsonable(converted), "needs_update": needs_update,
            "str_converted": str(converted), "default_is_factory": default == "<PydanticUndefined>",
        })

    annotations = {
        "bool": bool, "int": int, "float": float, "str": str, "Optional[str]": Optional[str],
        "Optional[bool]": Optional[bool], "Optional[int]": Optional[int], "list[str]": list[str],
        "list[int]": List[int], "dict[str, bool]": Dict[str, bool], "dict[str, Any]": dict[str, AnyType],
    }
    lax = []
    for type_name, values in LAX_CASES.items():
        adapter = TypeAdapter(annotations[type_name])
        for value in values:
            try:
                output: Any = {"ok": _jsonable(adapter.validate_python(value))}
            except Exception:  # noqa: BLE001
                output = {"error": True}
            lax.append({"type": type_name, "value": _jsonable(value), **output})

    parse = []
    parse_dir = Path(tempfile.mkdtemp())
    for index, case in enumerate(DOTENV_PARSE_CASES):
        # 与读取 app.env 相同：按文件读取（换行统一为 \n），插值使用 os.environ。
        path = parse_dir / f"case{index}.env"
        path.write_bytes(case["text"].encode("utf-8"))
        saved = dict(os.environ)
        os.environ.clear()
        os.environ.update(case.get("env", {}))
        try:
            values = dotenv_values(path, encoding="utf-8")
        finally:
            os.environ.clear()
            os.environ.update(saved)
        parse.append({"text": case["text"], "env": case.get("env", {}), "values": [[k, v] for k, v in values.items()]})

    shutil.rmtree(parse_dir)

    write = []
    tmp = Path(tempfile.mkdtemp())
    for index, case in enumerate(DOTENV_WRITE_CASES):
        path = tmp / f"case{index}.env"
        if case["text"] is not None:
            path.write_bytes(case["text"].encode("utf-8"))
        op = case["op"]
        if op[0] == "set":
            set_key(path, op[1], op[2], quote_mode="always")
        else:
            unset_key(path, op[1])
        after = path.read_bytes().decode("utf-8") if path.exists() else None
        write.append({"text": case["text"], "op": op, "after": after})
    shutil.rmtree(tmp)

    pystr = []
    for value in PYSTR_CASES:
        pystr.append({"value": _jsonable(value), "str": str(value), "repr": repr(value), "json": json.dumps(value)})

    properties = []
    from app.schemas.types import MediaType  # noqa: PLC0415

    for case in PROPERTY_CASES:
        saved_env = dict(os.environ)
        saved_exe = sys.executable
        os.environ.clear()
        os.environ.update(case.get("env", {}))
        config.is_docker = lambda: bool(case.get("docker"))
        config.is_frozen = lambda: bool(case.get("frozen"))
        sys.executable = "/opt/moviepilot/moviepilot"
        try:
            s = settings_cls.model_construct(**case["values"])
            props = {
                "VERSION_FLAG": s.VERSION_FLAG,
                "RESOURCE_VERSION_FLAG": s.RESOURCE_VERSION_FLAG,
                "NORMAL_USER_AGENT": s.NORMAL_USER_AGENT,
                "CONFIG_PATH": str(s.CONFIG_PATH),
                "TEMP_PATH": str(s.TEMP_PATH),
                "CACHE_PATH": str(s.CACHE_PATH),
                "PACKAGE_CACHE_PATH": str(s.PACKAGE_CACHE_PATH),
                "PLUGIN_DATA_PATH": str(s.PLUGIN_DATA_PATH),
                "DATABASE_BACKUP_PATH": str(s.DATABASE_BACKUP_PATH),
                "LOG_PATH": str(s.LOG_PATH),
                "COOKIE_PATH": str(s.COOKIE_PATH),
                "CONF": s.CONF.model_dump(),
                "PROXY": s.PROXY,
                "PROXY_SERVER": s.PROXY_SERVER,
                "DB_POSTGRESQL_SOCKET_MODE": s.DB_POSTGRESQL_SOCKET_MODE,
                "DB_POSTGRESQL_TARGET": s.DB_POSTGRESQL_TARGET,
                "DB_POSTGRESQL_URL": s.DB_POSTGRESQL_URL(),
                "DB_POSTGRESQL_URL(asyncpg)": s.DB_POSTGRESQL_URL("asyncpg"),
                "GITHUB_HEADERS": s.GITHUB_HEADERS,
                "REPO_GITHUB_HEADERS(None)": s.REPO_GITHUB_HEADERS(None),
                "REPO_GITHUB_HEADERS(u1/r1)": s.REPO_GITHUB_HEADERS("u1/r1"),
                "REPO_GITHUB_HEADERS(u2/r2)": s.REPO_GITHUB_HEADERS("u2/r2"),
                "REPO_GITHUB_HEADERS(u3/r3)": s.REPO_GITHUB_HEADERS("u3/r3"),
                "RENAME_FORMAT(TV)": s.RENAME_FORMAT(MediaType.TV),
                "RENAME_FORMAT(MOVIE)": s.RENAME_FORMAT(MediaType.MOVIE),
                "TMDB_IMAGE_URL(None)": s.TMDB_IMAGE_URL(None),
                "TMDB_IMAGE_URL(/a.jpg)": s.TMDB_IMAGE_URL("/a.jpg"),
                "TMDB_IMAGE_URL(b.jpg,w500)": s.TMDB_IMAGE_URL("b.jpg", "w500"),
                "LOG_MAX_FILE_SIZE_BYTES": s.LOG_MAX_FILE_SIZE_BYTES,
            }
        finally:
            os.environ.clear()
            os.environ.update(saved_env)
            sys.executable = saved_exe
        properties.append({**{k: v for k, v in case.items()}, "properties": _jsonable(props)})

    return {
        "converter": converter,
        "lax": lax,
        "dotenv_parse": parse,
        "dotenv_write": write,
        "pystr": pystr,
        "properties": properties,
    }


def child_fields(python_repo: str) -> dict[str, Any]:
    config = _child_setup(python_repo)
    import annotated_types  # noqa: PLC0415

    type_names = {
        "<class 'str'>": "str", "str | None": "Optional[str]", "<class 'bool'>": "bool",
        "bool | None": "Optional[bool]", "<class 'int'>": "int", "int | None": "Optional[int]",
        "<class 'float'>": "float", "list[str]": "list[str]", "typing.List[int]": "list[int]",
        "typing.Dict[str, bool]": "dict[str, bool]", "dict[str, typing.Any]": "dict[str, Any]",
    }
    fields = []
    for name, field in config.Settings.model_fields.items():
        annotation = repr(field.annotation)
        if annotation not in type_names:
            raise SystemExit(f"未知字段类型 {name}: {annotation}")
        entry: dict[str, Any] = {"name": name, "type": type_names[annotation]}
        default = field.default_factory() if field.default_factory is not None else field.default
        entry["default_factory"] = field.default_factory is not None
        if name in REDACTED_FIELDS:
            entry["default"] = REDACTED
            entry["default_sha256"] = hashlib.sha256(str(default).encode()).hexdigest()
        else:
            entry["default"] = _jsonable(default)
        for item in field.metadata:
            if isinstance(item, annotated_types.Ge):
                entry["ge"] = item.ge
            elif isinstance(item, annotated_types.Le):
                entry["le"] = item.le
            elif isinstance(item, config.SettingPolicy):
                entry["policy"] = {
                    "converter": item.converter.__name__ if item.converter else None,
                    "validate": item.validate.__name__ if item.validate else None,
                    "sensitive": item.sensitive,
                }
            else:
                raise SystemExit(f"未知字段元数据 {name}: {item!r}")
        entry["description"] = field.description or ""
        fields.append(entry)
    members = []
    for attr, value in vars(config.Settings).items():
        if attr.isupper() and (isinstance(value, property) or callable(value)):
            members.append({"name": attr, "kind": "property" if isinstance(value, property) else "method"})
    for attr, value in vars(config.LogConfigModel).items():
        if attr.isupper() and isinstance(value, property):
            members.append({"name": attr, "kind": "property"})
    return {"fields": fields, "derived": sorted(members, key=lambda m: m["name"])}


# ---------------------------------------------------------------------------
# 父进程
# ---------------------------------------------------------------------------


def _placeholder(value: Any, tmp: str, redacted: list[str]) -> Any:
    if isinstance(value, str):
        out = value.replace(tmp, "<tmp>")
        return REDACTED if out in redacted else out
    if isinstance(value, dict):
        return {k: _placeholder(v, tmp, redacted) for k, v in value.items()}
    if isinstance(value, list):
        return [_placeholder(v, tmp, redacted) for v in value]
    return value


def _run_child(mode: str, python_repo: str, payload: dict[str, Any], env: dict[str, str], cwd: str) -> Any:
    full_env = {"PATH": BASE_PATH, **env}
    process = subprocess.run(
        [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
         "--python-repo", python_repo],
        input=json.dumps(payload), env=full_env, cwd=cwd, capture_output=True, text=True, check=False,
    )
    if process.returncode != 0:
        raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
    # 被导入的代码可能向标准输出打印提示，结果固定在最后一行。
    return json.loads(process.stdout.rstrip("\n").split("\n")[-1])


def _snapshot_tree(root: Path) -> list[str]:
    return sorted(str(p.relative_to(root)) + ("/" if p.is_dir() else "") for p in root.rglob("*"))


def run_load_case(python_repo: str, case: dict[str, Any], redacted: list[str]) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix="mpcfg-")).resolve()
    try:
        home = tmp / "home"
        config_dir = tmp / "config"
        home.mkdir()
        config_dir.mkdir()
        env: dict[str, str] = {"HOME": str(home), "CONFIG_DIR": str(config_dir), "MOVIEPILOT_SECRETS_DIR": "false"}
        secrets_files = case.get("secrets")
        if secrets_files is not None:
            env["MOVIEPILOT_SECRETS_DIR"] = str(tmp / "secrets")
            (tmp / "secrets").mkdir()
            for name, content in secrets_files.items():
                if content is None:
                    (tmp / "secrets" / name.rstrip("/")).mkdir()
                else:
                    (tmp / "secrets" / name).write_bytes(content.encode("utf-8"))
        if case.get("secrets_file"):
            env["MOVIEPILOT_SECRETS_DIR"] = str(tmp / "secrets")
            (tmp / "secrets").write_text("not a directory")
        if case.get("home_secrets"):
            (home / "sec").mkdir()
            for name, content in case["home_secrets"].items():
                (home / "sec" / name).write_text(content)
        for key, value in case.get("env", {}).items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = value.replace("<tmp>", str(tmp))
        app_env = case.get("app_env")
        if app_env is not None:
            path = config_dir / "app.env"
            path.write_bytes(app_env.replace("<tmp>", str(tmp)).encode("utf-8"))
            path.chmod(case.get("app_env_mode", 0o644))
        payload = {k: v for k, v in case.items() if k in ("init", "updates", "update_many")}
        before = set(_snapshot_tree(tmp))
        result = _run_child("load", python_repo, payload, env, str(tmp))
        after_path = config_dir / "app.env"
        if after_path.exists():
            result["app_env_after"] = after_path.read_bytes().decode("utf-8")
            result["app_env_mode_after"] = stat.S_IMODE(after_path.stat().st_mode)
        else:
            result["app_env_after"] = None
        result["created_paths"] = sorted(set(_snapshot_tree(tmp)) - before)
        recorded_env = {"PATH": BASE_PATH, **env}
        out = {"id": case["id"], "input": {**{k: v for k, v in case.items() if k != "id"}, "full_env": recorded_env}}
        out["output"] = result
        return _placeholder(out, str(tmp), redacted)
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in ("pydantic", "pydantic-settings", "python-dotenv")},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=["load", "units", "fields"])
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        handlers = {
            "load": lambda: child_load(python_repo, payload),
            "units": lambda: child_units(python_repo),
            "fields": lambda: child_fields(python_repo),
        }
        # 只用 ASCII 输出，避免 \x85、\u2028 等字符被当作换行。
        print(json.dumps(handlers[args.child]()))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)

    tmp = tempfile.mkdtemp(prefix="mpcfg-")
    try:
        base_env = {"HOME": tmp, "CONFIG_DIR": tmp + "/config", "MOVIEPILOT_SECRETS_DIR": "false"}
        os.mkdir(tmp + "/config")
        fields = _run_child("fields", python_repo, {}, base_env, tmp)
        units = _run_child("units", python_repo, {}, base_env, tmp)
    finally:
        shutil.rmtree(tmp)

    # 找出被隐去的默认值原文，只用于在输出中替换，不写入文件。
    redacted_values: list[str] = []
    probe = tempfile.mkdtemp(prefix="mpcfg-")
    try:
        os.mkdir(probe + "/config")
        values = _run_child("load", python_repo, {}, {"HOME": probe, "CONFIG_DIR": probe + "/config",
                                                       "MOVIEPILOT_SECRETS_DIR": "false"}, probe)["values"]
        redacted_values = [values[name] for name in REDACTED_FIELDS]
    finally:
        shutil.rmtree(probe)

    loads = [run_load_case(python_repo, case, redacted_values) for case in LOAD_CASES]
    # 除 defaults 外，字段值只记录与默认加载结果不同的项，缩小文件。
    defaults = loads[0]["output"]["values"]
    for case in loads[1:]:
        for key in ("values", "values_after_update"):
            if key in case["output"]:
                values = case["output"].pop(key)
                case["output"][key + "_diff"] = {k: v for k, v in values.items() if defaults[k] != v}
    units = _placeholder(units, "<no-temporary-path>", redacted_values)

    _write(output / "fields.json", {"meta": _meta(python_repo, {"count": len(fields["fields"])}), **fields})
    _write(output / "load_cases.json", {"meta": _meta(python_repo, {"count": len(loads)}), "cases": loads})
    _write(output / "units.json", {"meta": _meta(python_repo, {}), **units})
    print(f"字段 {len(fields['fields'])} 个，加载场景 {len(loads)} 个，单元样例 "
          f"{sum(len(v) for v in units.values())} 条，输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
