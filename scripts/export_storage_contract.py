#!/usr/bin/env python3
"""
从 Python 版导出本地存储与整理方式契约（工单 #41）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_storage_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/storage

输出：

- ``local.json``：在临时目录树上驱动真实的 ``LocalStorage``/``StorageBase``（文件代理开启与关闭两种模式各跑一遍），
  记录每步结果与执行后的目录树（类型、权限、内容、修改时间、链接数、链接目标）。覆盖列举（隐藏目录、``@eaDir``、
  非 UTF-8 文件名、符号链接、悬空链接）、查询、建目录、删除、改名、下载、上传、原子复制（已有目标、过期中间文件
  清理、取消、超长文件名与 ``ENAMETOOLONG`` 回退、极小文件名上限）、移动（同盘、跨盘降级、源目标相同、失败保留源）、
  硬链接、软链接（含悬空链接修复）、引用链接（不支持时失败、模拟成功）与目录快照（深度上限、增量复用与删除）。
- ``units.json``：纯函数样例：中间文件命名（``_scoped_temp_path``/``_compact_temp_path``）、整理方式、
  ``FileURI.split_uri``/``from_uri``、存储配置规范化与 ``StorageSnapshot``、子名称校验、自然排序与通配过滤、
  传输进度回调、目录快照算法（模拟存储：严格/宽松查询、目录时间跳过、增量删除、查询失败）、
  ``mimetypes`` 内置表与文件响应头。
- ``api.json``：用 ``TestClient`` 驱动只挂载 ``/api/v1/storage`` 路由的 FastAPI 应用（异常处理器与生产相同，
  鉴权依赖替换为固定身份，系统配置为内存实现，文件代理关闭），记录 12 个存储接口的请求与响应。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项，``umask`` 022），时钟与随机标识
（``uuid.uuid4``）全部注入固定值；临时目录写成 ``<root>``，不写入输出。设备号、inode、状态变化时间
与目录修改时间不确定，结果中分别写成 ``<fileid>``、``<ctime>``、``<mtime>``。非 UTF-8 字符串写成
``{"fs_hex": 原始字节十六进制}``。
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

GENERATOR = "scripts/export_storage_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
R = "<root>"

# 固定时钟（Unix 秒）：过期中间文件判定以此为“现在”。
FIXED_NOW = 1_800_000_000.0
# 默认文件修改时间（纳秒）。
FILE_MTIME_NS = 1_700_000_000_123_456_789
DIR_MTIME_NS = 1_600_000_000_000_000_000


def fs(raw: bytes) -> dict[str, str]:
    """非 UTF-8 文件名：给出原始字节的十六进制（可含 ``<root>`` 占位）。"""
    return {"fs_hex": raw.hex()}


# ---------------------------------------------------------------------------
# 本地存储场景
# ---------------------------------------------------------------------------
# 目录树条目：path 相对根目录（字符串或 fs_hex），type 为 dir/file/symlink；文件可带 content、mode、mtime_ns，
# 目录可带 mode、mtime_ns（建树完成后由深到浅设置），符号链接带 target（可含 <root>）。
BASE_TREE: list[dict[str, Any]] = [
    {"path": "media", "type": "dir"},
    {"path": "media/movies", "type": "dir"},
    {"path": "media/movies/Movie (2024).mkv", "type": "file", "content": "movie-bytes", "mode": 0o640},
    {"path": "media/movies/Movie (2024).nfo", "type": "file", "content": "<nfo/>"},
    {"path": "media/movies/.hidden-file", "type": "file", "content": "h"},
    {"path": "media/movies/.hidden-dir", "type": "dir"},
    {"path": "media/movies/@eaDir", "type": "dir"},
    {"path": "media/movies/Extras", "type": "dir"},
    {"path": "media/movies/Extras/trailer.mp4", "type": "file", "content": "trailer"},
    {"path": "media/movies/dir-link", "type": "symlink", "target": "Extras"},
    {"path": "media/movies/file-link.mkv", "type": "symlink", "target": "Movie (2024).mkv"},
    {"path": "media/movies/dangling", "type": "symlink", "target": "missing-target"},
    {"path": fs(b"media/movies/\xffname.mkv"), "type": "file", "content": "non-utf8"},
    {"path": "media/movies/中文 名称.mkv", "type": "file", "content": "cjk", "mode": 0o600},
    {"path": "media/library", "type": "dir"},
]


def scenario(name: str, steps: list[dict[str, Any]], tree: list[dict[str, Any]] | None = None,
             **options: Any) -> dict[str, Any]:
    return {"name": name, "tree": BASE_TREE if tree is None else tree, "steps": steps, **options}


def step(op: str, **args: Any) -> dict[str, Any]:
    return {"op": op, "args": args}


def item(path: Any, **extra: Any) -> dict[str, Any]:
    """请求里的 FileItem（只给 path 及少数字段）。"""
    return {"path": path, **extra}


M = f"{R}/media/movies"
L = f"{R}/media/library"
LONG_NAME = "长" * 70 + ".mkv"  # 214 字节
LONG_ASCII = "a" * 240 + ".mkv"  # 244 字节

LOCAL_SCENARIOS: list[dict[str, Any]] = [
    scenario("list_directory", [
        step("list", fileitem=item(M)),
        step("list", fileitem=item(M + "/")),
        step("list", fileitem=item(f"{M}/Extras")),
        step("list", fileitem=item(f"{M}/dir-link")),
    ]),
    scenario("list_file_and_missing", [
        step("list", fileitem=item(f"{M}/Movie (2024).mkv")),
        step("list", fileitem=item(f"{M}/file-link.mkv")),
        step("list", fileitem=item(f"{M}/missing")),
        step("list", fileitem=item(f"{M}/Movie (2024).mkv/child")),
        step("list", fileitem=item(f"{M}/dangling")),
        step("list", fileitem=item("<relroot>/media/library")),
    ]),
    scenario("get_item_variants", [
        step("get_item", path=f"{M}/Movie (2024).mkv"),
        step("get_item", path=f"{M}/Extras"),
        step("get_item", path=f"{M}/Extras/"),
        step("get_item", path=f"{M}/missing"),
        step("get_item", path=f"{M}/Movie (2024).mkv/child"),
        step("get_item", path=f"{M}/dangling"),
        step("get_item", path=f"{M}/file-link.mkv"),
        step("get_item", path=f"{M}/dir-link"),
        step("get_item", path=fs(b"<root>/media/movies/\xffname.mkv")),
        step("get_item_strict", path=f"{M}/Movie (2024).mkv"),
        step("get_item_strict", path=f"{M}/missing"),
        step("get_item_strict", path=f"{M}/Movie (2024).mkv/child"),
        step("get_parent", fileitem=item(f"{M}/Extras/trailer.mp4")),
        step("get_parent", fileitem=item(None)),
        step("detail", fileitem=item(f"{M}/Movie (2024).nfo")),
        step("detail", fileitem=item(f"{M}/missing")),
        step("detail", fileitem=item("")),
        step("check"),
        step("support_transtype"),
        step("is_support_transtype", transtype="reflink"),
        step("is_support_transtype", transtype="rclone_copy"),
    ]),
    scenario("create_and_get_folder", [
        step("create_folder", fileitem=item(L), name="Season 1"),
        step("create_folder", fileitem=item(L), name="Season 1"),
        step("create_folder", fileitem=item(L), name="a/b/c"),
        step("create_folder", fileitem=item(f"{L}/"), name="中文"),
        step("create_folder", fileitem=item(""), name="x"),
        step("create_folder", fileitem=item(f"{M}/Movie (2024).mkv"), name="child"),
        step("get_folder", path=f"{L}/new/deep"),
        step("get_folder", path=f"{L}/new"),
        step("get_folder", path=f"{M}/Movie (2024).nfo"),
    ]),
    scenario("delete_variants", [
        step("delete", fileitem=item(f"{M}/Movie (2024).nfo")),
        step("delete", fileitem=item(f"{M}/Extras")),
        step("delete", fileitem=item(f"{M}/missing")),
        step("delete", fileitem=item("")),
        step("delete", fileitem=item(f"{M}/file-link.mkv")),
        step("delete", fileitem=item(f"{M}/dangling")),
        step("delete", fileitem=item(fs(b"<root>/media/movies/\xffname.mkv"))),
    ]),
    scenario("delete_dir_symlink", [
        step("delete", fileitem=item(f"{M}/dir-link")),
    ]),
    scenario("rename_variants", [
        step("rename", fileitem=item(f"{M}/Movie (2024).nfo"), name="movie.nfo"),
        step("rename", fileitem=item(f"{M}/missing"), name="x"),
        step("rename", fileitem=item(""), name="x"),
        step("rename", fileitem=item(f"{M}/movie.nfo"), name="Movie (2024).mkv"),
        step("rename", fileitem=item(f"{M}/Extras/"), name="Featurettes"),
        step("rename", fileitem=item(f"{M}/Featurettes"), name="@eaDir"),
        step("rename", fileitem=item(f"{M}/Featurettes"), name=".hidden-dir"),
        step("rename", fileitem=item(fs(b"<root>/media/movies/\xffname.mkv")), name="fixed.mkv"),
    ]),
    scenario("rename_onto_nonempty_dir", [
        step("create_folder", fileitem=item(M), name="Other/keep"),
        step("rename", fileitem=item(f"{M}/Extras"), name="Other"),
    ]),
    scenario("download_paths", [
        step("download", fileitem=item(f"{M}/Movie (2024).mkv")),
        step("download", fileitem=item(f"{M}/missing")),
        step("download", fileitem=item("")),
    ]),
    scenario("upload_moves_source", [
        step("upload", fileitem=item(L), path=f"{M}/Movie (2024).nfo"),
        step("upload", fileitem=item(L), path=f"{M}/Extras/trailer.mp4", new_name="trailer-new.mp4"),
        step("upload", fileitem=item(L), path=f"{M}/missing.mkv"),
        step("upload", fileitem=item(""), path=f"{M}/中文 名称.mkv"),
    ]),
    scenario("copy_new_and_overwrite", [
        step("copy", fileitem=item(f"{M}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name="Movie (2024).mkv"),
        step("copy", fileitem=item(f"{M}/中文 名称.mkv"), path=L, new_name="中文 名称.mkv", try_reflink=False),
        step("copy", fileitem=item(f"{M}/Extras/trailer.mp4"), path=L, new_name="t.mp4", try_reflink=True),
        step("copy", fileitem=item(fs(b"<root>/media/movies/\xffname.mkv")), path=L,
             new_name=fs(b"\xffname-copy.mkv")),
        step("copy", fileitem=item(f"{M}/missing.mkv"), path=L, new_name="missing.mkv"),
        step("copy", fileitem=item(f"{M}/Movie (2024).mkv"), path=f"{L}/no-such-dir", new_name="x.mkv"),
        step("copy", fileitem=item(""), path=L, new_name="x.mkv"),
        step("copy", fileitem=item(f"{M}/Extras"), path=L, new_name="Extras"),
        step("copy", fileitem=item(f"{M}/file-link.mkv"), path=L, new_name="via-link.mkv"),
    ]),
    scenario("copy_runtime_reflink_disabled", [
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name="a.nfo"),
    ], settings={"TRANSFER_COPY_TRY_REFLINK": False}),
    scenario("copy_cleans_stale_partials", [
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name="Movie (2024).nfo"),
    ], tree=BASE_TREE + [
        {"path": "media/library/.old.mkv.0123.mp-partial", "type": "file", "content": "stale",
         "mtime_ns": int((FIXED_NOW - 25 * 3600) * 1e9)},
        {"path": "media/library/.fresh.mkv.4567.mp-partial", "type": "file", "content": "fresh",
         "mtime_ns": int((FIXED_NOW - 3600) * 1e9)},
        {"path": "media/library/.mp-partial-dir.mp-partial", "type": "dir",
         "mtime_ns": int((FIXED_NOW - 25 * 3600) * 1e9)},
        {"path": "media/library/keep.mp-partial.txt", "type": "file", "content": "keep",
         "mtime_ns": int((FIXED_NOW - 25 * 3600) * 1e9)},
    ]),
    scenario("copy_cancelled_before_start", [
        step("stop_transfer", path=f"{M}/Movie (2024).mkv"),
        step("copy", fileitem=item(f"{M}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
        step("copy", fileitem=item(f"{M}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
    ]),
    scenario("copy_long_names", [
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name=LONG_NAME),
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name=LONG_ASCII),
    ]),
    scenario("copy_enametoolong_fallback", [
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name=LONG_ASCII),
        step("copy", fileitem=item(f"{M}/missing"), path=L, new_name="m.nfo"),
    ], name_max=1000),
    scenario("copy_tiny_name_max", [
        step("copy", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name="tiny.nfo"),
    ], name_max=20),
    scenario("move_same_device", [
        step("move", fileitem=item(f"{M}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
        step("move", fileitem=item(f"{M}/Movie (2024).nfo"), path=L, new_name="Movie (2024).mkv"),
        step("move", fileitem=item(f"{L}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
        step("move", fileitem=item(f"{M}/missing.mkv"), path=L, new_name="missing.mkv"),
        step("move", fileitem=item(""), path=L, new_name="x"),
        step("move", fileitem=item(f"{M}/Extras"), path=L, new_name="Extras"),
        step("move", fileitem=item(f"{M}/中文 名称.mkv"), path=f"{L}/no-such-dir", new_name="x.mkv"),
    ]),
    scenario("move_cross_device_fallback", [
        step("move", fileitem=item(f"{M}/Movie (2024).mkv"), path=L, new_name="Movie (2024).mkv"),
        step("move", fileitem=item(f"{M}/Movie (2024).nfo"), path=f"{L}/no-such-dir", new_name="x.nfo"),
    ], cross_device=True),
    scenario("hardlink_variants", [
        step("link", fileitem=item(f"{M}/Movie (2024).mkv"), target_file=f"{L}/Movie (2024).mkv"),
        step("link", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/Movie (2024).mkv"),
        step("link", fileitem=item(f"{M}/missing.mkv"), target_file=f"{L}/missing.mkv"),
        step("link", fileitem=item(""), target_file=f"{L}/x"),
        step("link", fileitem=item(f"{M}/中文 名称.mkv"), target_file=f"{L}/no-such-dir/x.mkv"),
        step("link", fileitem=item(f"{M}/Extras/trailer.mp4"), target_file=f"{L}"),
        step("link", fileitem=item(f"{M}/Extras/trailer.mp4"), target_file=f"{L}/noext"),
    ], tree=BASE_TREE + [{"path": "media/library/noext.mp", "type": "file", "content": "old-temp"}]),
    scenario("softlink_variants", [
        step("softlink", fileitem=item(f"{M}/Movie (2024).mkv"), target_file=f"{L}/Movie (2024).mkv"),
        step("softlink", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/Movie (2024).mkv"),
        step("softlink", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/stale.nfo"),
        step("softlink", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/plain.nfo"),
        step("softlink", fileitem=item(""), target_file=f"{L}/x"),
        step("softlink", fileitem=item(f"{M}/missing.mkv"), target_file=f"{L}/to-missing.mkv"),
        step("softlink", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/{'长' * 80}.nfo"),
    ], tree=BASE_TREE + [
        {"path": "media/library/stale.nfo", "type": "symlink", "target": f"{R}/media/movies/gone.nfo"},
        {"path": "media/library/plain.nfo", "type": "file", "content": "plain"},
        {"path": f"media/library/{'长' * 80}.nfo", "type": "symlink", "target": "gone"},
    ]),
    scenario("reflink_unsupported", [
        step("reflink", fileitem=item(f"{M}/Movie (2024).mkv"), target_file=f"{L}/Movie (2024).mkv"),
        step("reflink", fileitem=item(""), target_file=f"{L}/x"),
    ], reflink="unsupported"),
    scenario("reflink_supported", [
        step("reflink", fileitem=item(f"{M}/Movie (2024).mkv"), target_file=f"{L}/Movie (2024).mkv"),
        step("reflink", fileitem=item(f"{M}/Movie (2024).nfo"), target_file=f"{L}/Movie (2024).mkv"),
        step("reflink", fileitem=item(f"{M}/missing.mkv"), target_file=f"{L}/missing.mkv"),
        step("reflink", fileitem=item(f"{M}/Extras/trailer.mp4"), target_file=f"{L}/no-such-dir/t.mp4"),
        step("reflink", fileitem=item(f"{M}/Extras/trailer.mp4"), target_file=L),
    ], reflink="copy"),
    scenario("snapshot_local", [
        step("snapshot", path=f"{R}/media"),
        step("snapshot", path=f"{R}/media", max_depth=1),
        step("snapshot", path=f"{R}/media", max_depth=2),
        step("snapshot", path=f"{R}/media", max_depth=0),
        step("snapshot", path=f"{M}/Movie (2024).mkv"),
        step("snapshot", path=f"{R}/missing"),
        step("snapshot", path=f"{R}/media", last_snapshot_time=1_650_000_000.0,
             previous_snapshot={f"{R}/media/movies/old.mkv": {"size": 1, "modify_time": 1.0, "fileid": None,
                                                               "type": "file"},
                                f"{R}/other/kept.mkv": {"size": 2, "modify_time": 2.0, "fileid": None,
                                                         "type": "file"}}),
        step("snapshot", path=f"{R}/media", last_snapshot_time=1_550_000_000.0,
             previous_snapshot={f"{R}/media/movies/Extras/old.mkv": {"size": 1, "modify_time": 1.0,
                                                                      "fileid": "x", "type": "file"}}),
    ], tree=BASE_TREE + [
        {"path": "media/movies/Extras", "type": "dir", "mtime_ns": DIR_MTIME_NS},
        {"path": "media/movies", "type": "dir", "mtime_ns": DIR_MTIME_NS + 10**17},
    ]),
]


# ---------------------------------------------------------------------------
# 纯函数样例
# ---------------------------------------------------------------------------
TEMP_NAME_CASES: list[dict[str, Any]] = [
    {"name": "Movie (2024).mkv", "suffix": ".mp-partial", "name_max": 255},
    {"name": "Movie (2024).mkv", "suffix": ".mp", "name_max": 255},
    {"name": "a" * 210, "suffix": ".mp-partial", "name_max": 255},
    {"name": "a" * 211, "suffix": ".mp-partial", "name_max": 255},
    {"name": "长" * 70 + ".mkv", "suffix": ".mp-partial", "name_max": 255},
    {"name": "长" * 71, "suffix": ".mp-partial", "name_max": 255},
    {"name": fs(b"\xff" * 300), "suffix": ".mp-partial", "name_max": 255},
    {"name": fs("长".encode() * 60 + b"\xff" * 30), "suffix": ".mp-partial", "name_max": 255},
    {"name": "短名", "suffix": ".mp-partial", "name_max": 20},
    {"name": "abc", "suffix": ".mp-partial", "name_max": 46},
    {"name": "abc", "suffix": ".mp-partial", "name_max": 47},
    {"name": "长长", "suffix": ".mp-partial", "name_max": 48},
    {"name": "长长", "suffix": ".mp-partial", "name_max": 49},
    {"name": "x", "suffix": ".mp-partial", "name_max": 1},
    {"name": "x", "suffix": ".mp", "name_max": 12},
    {"name": "😀😀", "suffix": ".mp", "name_max": 41},
    {"name": "😀😀", "suffix": ".mp", "name_max": 42},
    {"name": "a.b", "suffix": ".mp-partial", "name_max": 4096},
]

URI_CASES = [
    "/media/movie", "my-nas:/media/movie", "Z:/media", "Z:\\media", "z:relative", "C:", "local:/x", "local:x",
    "u115:", "u115:/", "a1:/x", "1a:/x", "a_b.c-d:/x", "-a:/x", "storage-0123:/a/../b", "/a/b:c", "rclone:a:b",
    "", "relative/path", "中文:/x", "a:\n/b", "a :/x", "ab:", ":/x",
]

STORAGE_CONFIG_CASES: list[dict[str, Any]] = [
    {"value": None},
    {"value": []},
    {"value": "oops"},
    {"value": [1]},
    {"value": [{"type": "local", "name": "本地", "config": {}}]},
    {"value": [{"type": "local"}, {"type": "smb", "name": "NAS"}, {"type": "smb", "name": "NAS2"},
               {"type": "u115", "config": {"token": "t"}, "extra": 1}]},
    {"value": [{"type": "local"}, {"type": "local"}]},
    {"value": [{"id": "local", "type": "smb"}]},
    {"value": [{"id": "nas", "type": "local"}]},
    {"value": [{"id": "smb", "type": "smb"}]},
    {"value": [{"id": "x", "type": "smb"}]},
    {"value": [{"id": "../x", "type": "smb"}]},
    {"value": [{"id": "a" * 49, "type": "smb"}]},
    {"value": [{"id": "a" * 48, "type": "smb"}]},
    {"value": [{"id": "nas", "type": "smb"}, {"id": "nas", "type": "u115"}]},
    {"value": [{"id": 5, "type": "smb"}]},
    {"value": [{"id": "", "type": "smb"}]},
    {"value": [{"type": None}, {"type": None}]},
    {"value": [{"name": 1}]},
    {"value": [{"config": "x"}]},
    {"value": [{"id": "nas", "type": "smb", "name": "改名"}],
     "previous": [{"id": "nas", "type": "smb", "name": "旧", "config": {"host": "h"}, "plugin": {"k": 1}}]},
    {"value": [{"type": "smb", "name": "B"}, {"type": "smb", "name": "A"}],
     "previous": [{"id": "s-a", "type": "smb", "name": "A", "config": {"a": 1}},
                  {"id": "s-b", "type": "smb", "name": "B", "config": {"b": 1}}]},
    {"value": [{"type": "smb", "name": "C"}],
     "previous": [{"id": "s-a", "type": "smb", "name": "A"}, {"id": "s-b", "type": "smb", "name": "B"}]},
    {"value": [{"id": "s-a", "type": "u115"}], "previous": [{"id": "s-a", "type": "smb"}]},
    {"value": [{"type": "local", "name": "本地存储"}], "previous": [{"type": "local", "config": {"k": "v"}}]},
    {"value": [{"id": "local", "type": "local", "name": "L"}, {"id": "storage-x", "type": "smb", "name": "S"}],
     "previous": [{"type": "smb", "config": {"c": 1}}, {"type": "local"}]},
    {"value": [{"id": "a", "type": "smb"}], "previous": "bad"},
]

SNAPSHOT_STORAGES: list[list[dict[str, Any]]] = [
    [],
    [{"type": "local"}],
    [{"type": "local"}, {"type": "smb"}, {"type": "smb", "id": "nas-2"}, {"type": "u115"}],
    [{"id": "nas-1", "type": "smb"}, {"type": "smb"}],
    [{"id": "x", "type": None}, {"type": None}],
]

SNAPSHOT_PAYLOADS: list[Any] = [
    {"version": 1, "references": {"local": "local"}, "types": {"local": "local"}},
    {"version": 1, "references": {"nas": "nas", "smb": "nas"}, "types": {"nas": "smb", "smb": "smb"}},
    {"version": 2, "references": {}, "types": {}},
    {"version": True, "references": {}, "types": {}},
    {"version": 1, "references": [], "types": {}},
    {"version": 1, "references": {"a": 1}, "types": {"a": "smb"}},
    {"version": 1, "references": {"a": "a"}, "types": {}},
    {"version": 1, "references": {"nas": "nas"}, "types": {"nas": "smb"}},
    {"version": 1, "references": {"local": "x"}, "types": {"local": "local"}},
    {"version": 1, "references": {"x": "x", "local": "x"}, "types": {"x": "local", "local": "local"}},
    {"version": 1, "references": {"../x": "../x", "smb": "../x"}, "types": {"../x": "smb", "smb": "smb"}},
    {"version": 1, "references": {"nas": "nas", "smb": "nas", "other": "nas"},
     "types": {"nas": "smb", "smb": "smb", "other": "smb"}},
    "bad",
    {"version": 1, "references": {}, "types": {}},
]

CHILD_NAME_CASES = ["a", "", "  ", ".", "..", "a/b", "a\\b", "a\x00b", " . ", "...", "中文", " x "]

SORT_NAMES = [
    "Episode 10.mkv", "episode 2.mkv", "Episode 1.mkv", "b", "B", "a10b", "a2b", "a02b", "第１０集", "第２集",
    "Ｚ", "z", "", "x9", "x09", "x009a", "x9a", "100", "20", "abc١٢", "abc٣", "ÉCOLE", "école", "Straße",
    "STRASSE", "a.mkv", "a .mkv",
]

KEYWORDS = [
    None, "", "*.mkv", "*.MKV", "episode ?.mkv", "[ab]*", "[!a-c]*", "[a-]*", "*[0-9]*", "*\\*", "a*b",
    "[", "[]]*", "[^a]*", "*.mkv*", "第*", "x0?9*", "[z-a]*", "*(*", "?",
]

TRANSFER_PROGRESS = [0, 0.0, 12.345, 33.333333, 50, 7, 0.125, 0.135, 2.675, 99.994, 99.995, 100.0, 120]


class _Fake:
    """模拟存储的目录树：路径到条目（type/size/modify_time/fileid）；errors 指定列举或查询失败的路径。"""


SNAPSHOT_ALGO_CASES: list[dict[str, Any]] = [
    {"name": "lenient_full", "strict": False, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir", "modify_time": 10},
              "/r/a.mkv": {"type": "file", "size": 1, "modify_time": 5, "fileid": "f1"},
              "/r/d": {"type": "dir", "modify_time": 20},
              "/r/d/b.mkv": {"type": "file", "size": 2, "modify_time": 6},
              "/r/d/e": {"type": "dir", "modify_time": 1},
              "/r/d/e/c.mkv": {"type": "file", "size": None, "modify_time": None}}},
    {"name": "depth_limits", "strict": False, "check_modtime": True, "path": "/r", "kwargs": {"max_depth": 2},
     "tree": {"/r": {"type": "dir"}, "/r/d": {"type": "dir"}, "/r/d/b.mkv": {"type": "file", "size": 2},
              "/r/d/e": {"type": "dir"}, "/r/d/e/c.mkv": {"type": "file", "size": 3}}},
    {"name": "root_is_file", "strict": False, "check_modtime": True, "path": "/r/a.mkv",
     "kwargs": {"max_depth": 0},
     "tree": {"/r/a.mkv": {"type": "file", "size": 1}}},
    {"name": "missing_root", "strict": False, "check_modtime": True, "path": "/nope", "kwargs": {}, "tree": {}},
    {"name": "incremental_skip_and_delete", "strict": False, "check_modtime": True, "path": "/r",
     "kwargs": {"last_snapshot_time": 15,
                "previous_snapshot": {"/r/old.mkv": {"size": 9, "modify_time": 1, "fileid": None, "type": "file"},
                                      "/r/d/keep.mkv": {"size": 8, "modify_time": 1, "fileid": None,
                                                        "type": "file"},
                                      "/r/gone/x.mkv": {"size": 7, "modify_time": 1, "fileid": None,
                                                        "type": "file"},
                                      "/r/gone/sub/y.mkv": {"size": 7, "modify_time": 1, "fileid": None,
                                                            "type": "file"},
                                      "/other/z.mkv": {"size": 1, "modify_time": 1, "fileid": None,
                                                       "type": "file"},
                                      "/rx/z.mkv": {"size": 1, "modify_time": 1, "fileid": None,
                                                    "type": "file"}}},
     "tree": {"/r": {"type": "dir", "modify_time": 20},
              "/r/a.mkv": {"type": "file", "size": 1, "modify_time": 5},
              "/r/d": {"type": "dir", "modify_time": 10},
              "/r/d/new.mkv": {"type": "file", "size": 2, "modify_time": 6},
              "/r/e": {"type": "dir", "modify_time": 16},
              "/r/e/f.mkv": {"type": "file", "size": 3, "modify_time": 16}}},
    {"name": "incremental_without_modtime_check", "strict": False, "check_modtime": False, "path": "/r",
     "kwargs": {"last_snapshot_time": 15,
                "previous_snapshot": {"/r/d/keep.mkv": {"size": 8, "modify_time": 1, "fileid": None,
                                                        "type": "file"}}},
     "tree": {"/r": {"type": "dir", "modify_time": 20}, "/r/d": {"type": "dir", "modify_time": 10},
              "/r/d/new.mkv": {"type": "file", "size": 2, "modify_time": 6}}},
    {"name": "lenient_list_error_keeps_subtree", "strict": False, "check_modtime": True, "path": "/r",
     "kwargs": {"previous_snapshot": {"/r/bad/x.mkv": {"size": 1, "modify_time": 1, "fileid": None,
                                                       "type": "file"}}},
     "tree": {"/r": {"type": "dir"}, "/r/bad": {"type": "dir"}, "/r/ok.mkv": {"type": "file", "size": 1}},
     "errors": {"/r/bad": "list"}},
    {"name": "lenient_list_none", "strict": False, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/none": {"type": "dir"}, "/r/ok.mkv": {"type": "file", "size": 1}},
     "errors": {"/r/none": "none"}},
    {"name": "lenient_root_error", "strict": False, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}}, "errors": {"/r": "get"}},
    {"name": "strict_full", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/a.mkv": {"type": "file", "size": 1}}},
    {"name": "strict_list_error", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/bad": {"type": "dir"}}, "errors": {"/r/bad": "list"}},
    {"name": "strict_query_error", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/bad": {"type": "dir"}}, "errors": {"/r/bad": "query"}},
    {"name": "strict_list_none", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/none": {"type": "dir"}}, "errors": {"/r/none": "none"}},
    {"name": "strict_root_error", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}}, "errors": {"/r": "get"}},
    {"name": "strict_missing_root", "strict": True, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {}},
    {"name": "child_without_path", "strict": False, "check_modtime": True, "path": "/r", "kwargs": {},
     "tree": {"/r": {"type": "dir"}, "/r/a": {"type": "file", "size": 1}}, "nopath": ["/r/a"]},
]

MIME_SAMPLES = [
    "a.txt", "a.jpg", "a.JPG", "a.jpeg", "a.png", "a.gif", "a.webp", "a.mkv", "a.mp4", "a.nfo", "a.srt", "a.ass",
    "a.json", "a.xml", "a.html", "a.tar.gz", "a.gz", "a.svgz", "a.bin", "a", ".hidden", "a.unknownext", "a.ts",
    "a.m2ts", "a.iso", "a.avi", "a.flac", "a.mp3", "a.zip", "a.Z", "a.z", "a.tgz", "a.md", "a.js", "a.csv",
]


# ---------------------------------------------------------------------------
# 接口场景
# ---------------------------------------------------------------------------
API_TREE: list[dict[str, Any]] = [
    {"path": "downloads", "type": "dir"},
    {"path": "downloads/Movie.2024.1080p.mkv", "type": "file", "content": "movie", "mtime_ns": FILE_MTIME_NS},
    {"path": "downloads/episode 2.mkv", "type": "file", "content": "e2", "mtime_ns": FILE_MTIME_NS + 10**9},
    {"path": "downloads/Episode 10.mkv", "type": "file", "content": "e10", "mtime_ns": FILE_MTIME_NS + 2 * 10**9},
    {"path": "downloads/notes.txt", "type": "file", "content": "notes", "mtime_ns": FILE_MTIME_NS - 10**9},
    {"path": "downloads/poster.jpg", "type": "file", "content": "\x00jpegdata", "mtime_ns": FILE_MTIME_NS + 3 * 10**9},
    {"path": "downloads/Season 1", "type": "dir", "mtime_ns": DIR_MTIME_NS},
    {"path": "downloads/Season 1/S01E01.mkv", "type": "file", "content": "s1e1"},
    {"path": "downloads/.hidden", "type": "dir", "mtime_ns": DIR_MTIME_NS},
    {"path": "downloads/escape", "type": "symlink", "target": f"{R}/secret"},
    {"path": "downloads", "type": "dir", "mtime_ns": DIR_MTIME_NS},
    {"path": "library", "type": "dir", "mtime_ns": DIR_MTIME_NS},
    {"path": "library/Movie", "type": "dir", "mtime_ns": DIR_MTIME_NS + 10**9},
    {"path": "library/Movie/readme.nfo", "type": "file", "content": "nfo"},
    {"path": "library/Movie/extras", "type": "dir"},
    {"path": "library/Movie/extras/README", "type": "file", "content": "plain"},
    {"path": "secret", "type": "dir"},
    {"path": "secret/secret.txt", "type": "file", "content": "top secret"},
    {"path": "secret", "type": "dir", "mtime_ns": DIR_MTIME_NS + 5 * 10**9},
    {"path": "odd", "type": "dir"},
    {"path": fs(b"odd/\xffbad.mkv"), "type": "file", "content": "odd"},
]

DOWNLOADS = f"{R}/downloads"
LIBRARY = f"{R}/library"
DIRECTORIES = [
    {"name": "下载", "storage": "local", "download_path": DOWNLOADS, "priority": 1,
     "library_path": LIBRARY, "library_storage": "local"},
    {"name": "远程", "storage": "smb", "download_path": "/remote", "priority": 0},
]


def call(method: str, path: str, *, user: str = "admin", query: dict[str, Any] | None = None,
         body: Any = None, raw: str | None = None) -> dict[str, Any]:
    request: dict[str, Any] = {"method": method, "path": path, "user": user}
    if query is not None:
        request["query"] = query
    if raw is not None:
        request["raw"] = raw
    elif body is not None:
        request["body"] = body
    return request


def api_scenario(name: str, requests: list[dict[str, Any]], **config: Any) -> dict[str, Any]:
    return {"name": name, "config": config, "requests": requests}


ITEM_MOVIE = {"storage": "local", "path": f"{DOWNLOADS}/Movie.2024.1080p.mkv"}

API_SCENARIOS: list[dict[str, Any]] = [
    api_scenario("options_and_instances", [
        call("GET", "/storage/options", user="user"),
        call("GET", "/storage/options", query={"page": 1, "count": 1}),
        call("POST", "/storage/instances", body=[{"id": "local", "type": "local", "name": "本地存储"},
                                                 {"id": "storage-nas", "type": "smb", "name": "NAS"}]),
        call("GET", "/storage/options"),
        call("POST", "/storage/instances", body=[{"id": "storage-nas", "type": "u115", "name": "NAS"}]),
        call("POST", "/storage/instances", body=[{"id": "local", "type": "local", "name": "L", "x": 1}]),
        call("POST", "/storage/instances", body=[{"id": "", "type": "local", "name": "L"}]),
        call("POST", "/storage/instances", body=[{"id": "a" * 49, "type": "smb", "name": "L"}]),
        call("POST", "/storage/instances", body=[{"id": "../x", "type": "smb", "name": "L"}]),
        call("POST", "/storage/instances", body={"id": "local"}),
        call("POST", "/storage/instances", body=[{"id": "local", "type": "local", "name": 1}]),
        call("POST", "/storage/instances", body=[]),
        call("GET", "/storage/options"),
    ], storages=[{"type": "local", "name": "本地", "config": {"k": "v"}},
                 {"id": "storage-nas", "type": "smb", "name": "", "config": {"host": "h"}},
                 {"type": "u115", "config": {}}, {"type": None, "name": "无类型"}]),
    api_scenario("manage_actions", [
        call("POST", "/storage/manage", body={"target": "local", "action": "support_transtype"}),
        call("POST", "/storage/manage", body={"target": "local", "action": "save_config",
                                              "params": {"conf": {"a": 1}}}),
        call("POST", "/storage/manage", body={"target": "local", "action": "reset_config"}),
        call("POST", "/storage/manage", body={"target": "local", "action": "save_config", "params": {}}),
        call("POST", "/storage/manage", body={"target": "local", "action": "bogus"}),
        call("POST", "/storage/manage", body={"target": "smb", "action": "usage"}),
        call("POST", "/storage/manage", body={"target": "storage-nas", "action": "usage"}),
        call("POST", "/storage/manage", body={"target": "local", "action": "usage", "params": {"extra": 1}}),
        call("POST", "/storage/manage", body={"target": "local", "action": "usage",
                                              "params": {"storage": "x"}}),
        call("POST", "/storage/manage", body={"target": "local", "action": "usage", "params": {"action": "x"}}),
        call("POST", "/storage/manage", body={"target": "local"}),
        call("POST", "/storage/manage", body={"target": "local", "action": "usage", "params": []}),
        call("POST", "/storage/manage", body={"target": "local", "action": "save_config",
                                              "params": {"conf": "x"}}),
        call("POST", "/storage/manage", body={"target": "local", "action": "save_config",
                                              "params": {"conf": [1]}}),
        call("GET", "/storage/options"),
    ], storages=[{"id": "storage-nas", "type": "smb", "name": "NAS"}]),
    api_scenario("manage_reset_without_record", [
        call("POST", "/storage/manage", body={"target": "local", "action": "reset_config"}),
        call("GET", "/storage/options"),
        call("POST", "/storage/manage", body={"target": "local", "action": "save_config",
                                              "params": {"conf": None}}),
        call("GET", "/storage/options"),
    ]),
    api_scenario("list_superuser", [
        call("POST", "/storage/list", body={"storage": "local", "path": DOWNLOADS}),
        call("POST", "/storage/list", query={"sort": "name"}, body={"path": DOWNLOADS + "/"}),
        call("POST", "/storage/list", query={"sort": "name", "keyword": "*.mkv"}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"sort": "name", "keyword": "EPISODE*"}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"sort": "time", "keyword": "[!e]*"}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"page": 2, "count": 2}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"count": 3}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"page": 1}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", body={"path": f"local:{DOWNLOADS}/Season 1"}),
        call("POST", "/storage/list", body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/list", body={"path": f"{DOWNLOADS}/missing"}),
        call("POST", "/storage/list", body={"storage": "smb", "path": "/remote"}),
        call("POST", "/storage/list", body={"storage": None, "path": f"{R}/secret"}),
        call("POST", "/storage/list", body={"path": f"{DOWNLOADS}/escape"}),
        call("POST", "/storage/list", query={"sort": "name", "keyword": "["}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", body={"path": f"{R}/odd"}),
        call("POST", "/storage/list", query={"keyword": "*.txt"}, body={"path": f"{R}/odd"}),
        call("POST", "/storage/list", body={"path": DOWNLOADS, "size": "abc"}),
        call("POST", "/storage/list", body={"path": DOWNLOADS, "children": [{"size": 1.5}]}),
        call("POST", "/storage/list", body={"path": 5}),
        call("POST", "/storage/list", body=[1]),
        call("POST", "/storage/list", raw="{bad json"),
        call("POST", "/storage/list"),
        call("POST", "/storage/list", query={"page": 0}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", body={"path": DOWNLOADS, "modify_time": "1.5", "modify_time_ns": "12",
                                            "size": "7", "fileid": "x"}),
    ]),
    api_scenario("list_manage_user", [
        call("POST", "/storage/list", user="manager", body={"path": DOWNLOADS}),
        call("POST", "/storage/list", user="manager", body={"path": f"{DOWNLOADS}/Season 1/"}),
        call("POST", "/storage/list", user="manager", body={"path": f"{R}/secret"}),
        call("POST", "/storage/list", user="manager", body={"path": f"{DOWNLOADS}/escape"}),
        call("POST", "/storage/list", user="manager", body={"path": f"{DOWNLOADS}/../secret"}),
        call("POST", "/storage/list", user="manager", body={"path": f"{DOWNLOADS}/missing"}),
        call("POST", "/storage/list", user="manager", body={"path": DOWNLOADS, "fileid": "wrong"}),
        call("POST", "/storage/list", user="manager", body={"path": DOWNLOADS, "drive_id": "d"}),
        call("POST", "/storage/list", user="manager", body={"path": "downloads"}),
        call("POST", "/storage/list", user="manager", body={"storage": "smb", "path": "/remote"}),
        call("POST", "/storage/agent/list", user="user", body={"path": LIBRARY}),
        call("POST", "/storage/agent/list", user="user", query={"sort": "name"}, body={"path": f"{LIBRARY}/Movie"}),
        call("POST", "/storage/agent/list", user="user", body={"path": "/"}),
        call("POST", "/storage/agent/list", user="user", body={"path": f"{R}/secret"}),
        call("POST", "/storage/agent/list", user="user", body={"path": ""}),
    ], directories=DIRECTORIES),
    api_scenario("mkdir_delete_rename", [
        call("POST", "/storage/mkdir", query={"name": "New Folder"}, body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": ""}, body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": "a/b"}, body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": ".."}, body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": " x "}, body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": "c"}, body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/mkdir", query={"name": "m"}, user="manager", body={"path": LIBRARY}),
        call("POST", "/storage/mkdir", query={"name": "m"}, user="manager", body={"path": f"{R}/secret"}),
        call("POST", "/storage/mkdir", query={"name": "z"}, body={"storage": "smb", "path": "/remote"}),
        call("POST", "/storage/list", query={"sort": "name"}, body={"path": LIBRARY}),
        call("POST", "/storage/rename", query={"new_name": "notes-renamed.txt"},
             body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/rename", query={"new_name": ""}, body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/rename", query={"new_name": "x/y"}, body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/rename", query={"new_name": "z"}, body={"path": f"{DOWNLOADS}/missing"}),
        call("POST", "/storage/rename", query={"new_name": "Moved"}, user="manager",
             body={"path": f"{LIBRARY}/New Folder"}),
        call("POST", "/storage/rename", query={"new_name": "x"}, user="manager", body={"path": LIBRARY}),
        call("POST", "/storage/rename", query={"new_name": "S1", "recursive": "true"},
             body={"path": f"{LIBRARY}/Movie"}),
        call("POST", "/storage/rename", query={"new_name": "S1", "recursive": "maybe"},
             body={"path": f"{LIBRARY}/S1"}),
        call("POST", "/storage/rename", body={"path": f"{LIBRARY}/S1"}),
        call("POST", "/storage/delete", body={"path": f"{DOWNLOADS}/notes-renamed.txt"}),
        call("POST", "/storage/delete", body={"path": f"{DOWNLOADS}/missing"}),
        call("POST", "/storage/delete", user="manager", body={"path": f"{R}/secret/secret.txt"}),
        call("POST", "/storage/delete", user="manager", body={"path": f"{LIBRARY}/Moved"}),
        call("POST", "/storage/delete", body={"path": f"{DOWNLOADS}/Season 1"}),
        call("POST", "/storage/delete", body={"storage": "smb", "path": "/remote/x"}),
        call("POST", "/storage/list", query={"sort": "name"}, body={"path": DOWNLOADS}),
        call("POST", "/storage/list", query={"sort": "name"}, body={"path": LIBRARY}),
    ], directories=DIRECTORIES),
    api_scenario("download_and_image", [
        call("POST", "/storage/download", body=ITEM_MOVIE),
        call("POST", "/storage/download", body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/download", body={"path": f"{DOWNLOADS}/poster.jpg"}),
        call("POST", "/storage/download", user="manager", body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/download", user="manager", body={"path": f"{R}/secret/secret.txt"}),
        call("POST", "/storage/download", body={"path": f"{DOWNLOADS}/missing.mkv"}),
        call("POST", "/storage/download", body={"storage": "smb", "path": "/remote/x.mkv"}),
        call("POST", "/storage/image", body={"path": f"{DOWNLOADS}/poster.jpg"}),
        call("POST", "/storage/image", body={"path": f"{DOWNLOADS}/notes.txt"}),
        call("POST", "/storage/image", body={"path": f"{DOWNLOADS}/missing.jpg"}),
        call("POST", "/storage/image", body={"storage": "smb", "path": "/remote/x.jpg"}),
        call("POST", "/storage/image", user="manager", body={"path": f"{R}/secret/secret.txt"}),
    ], directories=DIRECTORIES),
]


# ---------------------------------------------------------------------------
# 子进程公共部分
# ---------------------------------------------------------------------------
def _bootstrap(python_repo: str, overrides: dict[str, Any] | None = None) -> Any:
    """导入 Python 版运行时：站点资源占位、运行期设置（可覆盖）、固定时钟与随机标识。"""
    import time  # noqa: PLC0415
    import uuid  # noqa: PLC0415

    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values = dict(overrides or {})
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    time.time = lambda: FIXED_NOW  # type: ignore[assignment]
    counter = {"n": 0}

    def fake_uuid4() -> uuid.UUID:
        counter["n"] += 1
        return uuid.UUID(int=counter["n"])

    uuid.uuid4 = fake_uuid4  # type: ignore[assignment]
    return values


def _encode_text(value: str, root: str) -> Any:
    """字符串：根目录写成 <root>；不能按 UTF-8 编码时给出原始字节十六进制。"""
    try:
        value.encode("utf-8")
        return value.replace(root, R)
    except UnicodeEncodeError:
        return fs(os.fsencode(value).replace(os.fsencode(root), R.encode()))


def _decode_text(value: Any, root: str) -> Any:
    if isinstance(value, dict) and "fs_hex" in value:
        raw = bytes.fromhex(value["fs_hex"])
        return os.fsdecode(raw.replace(R.encode(), os.fsencode(root)))
    if isinstance(value, str):
        return value.replace("<relroot>", root.lstrip("/")).replace(R, root)
    return value


def _fileitem_json(fileitem: Any, root: str) -> dict[str, Any]:
    data = fileitem.model_dump()
    out: dict[str, Any] = {}
    for key, value in data.items():
        if key == "children":
            out[key] = [_fileitem_json(type(fileitem)(**child), root) for child in value or []]
            continue
        if isinstance(value, str):
            value = _encode_text(value, root)
        out[key] = value
    if out.get("type") == "dir" and out.get("modify_time") is not None:
        out["modify_time"] = "<mtime>"
    if out.get("change_time_ns") is not None:
        out["change_time_ns"] = "<ctime>"
    if out.get("fileid") is not None:
        out["fileid"] = "<fileid>"
    return out


def _build_tree(root: Path, tree: list[dict[str, Any]]) -> None:
    rootb = os.fsencode(str(root))
    dirs_with_time: list[tuple[bytes, int]] = []
    for entry in tree:
        rel = entry["path"]
        relb = bytes.fromhex(rel["fs_hex"]) if isinstance(rel, dict) else rel.encode("utf-8")
        path = rootb + b"/" + relb
        kind = entry["type"]
        if kind == "dir":
            if not os.path.isdir(path):
                os.mkdir(path)
            if "mode" in entry:
                os.chmod(path, entry["mode"])
            if "mtime_ns" in entry:
                dirs_with_time.append((path, entry["mtime_ns"]))
        elif kind == "file":
            with open(path, "wb") as handle:
                handle.write(entry.get("content", "").encode("utf-8"))
            os.chmod(path, entry.get("mode", 0o644))
            mtime = entry.get("mtime_ns", FILE_MTIME_NS)
            os.utime(path, ns=(mtime, mtime))
        else:
            target = entry["target"].replace(R, str(root))
            os.symlink(target, path)
    # 目录时间：先设置显式指定的（由深到浅），其余目录统一为固定值，最后是根。
    explicit = {p for p, _ in dirs_with_time}
    for dirpath, dirnames, _ in os.walk(rootb, topdown=False):
        for name in dirnames:
            full = os.path.join(dirpath, name)
            if full not in explicit and not os.path.islink(full):
                os.utime(full, ns=(DIR_MTIME_NS, DIR_MTIME_NS))
    for path, mtime in sorted(dirs_with_time, key=lambda item: -item[0].count(b"/")):
        os.utime(path, ns=(mtime, mtime))


def _tree_state(root: Path) -> list[dict[str, Any]]:
    """执行后的目录树（不跟随符号链接），按原始字节路径排序。"""
    rootb = os.fsencode(str(root))
    entries = []
    for dirpath, dirnames, filenames in os.walk(rootb):
        for name in dirnames + filenames:
            full = os.path.join(dirpath, name)
            rel = full[len(rootb) + 1:]
            info = os.lstat(full)
            import stat as statmod  # noqa: PLC0415

            entry: dict[str, Any] = {"path": _encode_text(os.fsdecode(rel), str(root))}
            if statmod.S_ISLNK(info.st_mode):
                entry["type"] = "symlink"
                entry["target"] = _encode_text(os.fsdecode(os.readlink(full)), str(root))
            elif statmod.S_ISDIR(info.st_mode):
                entry["type"] = "dir"
                entry["mode"] = info.st_mode & 0o7777
            else:
                entry["type"] = "file"
                entry["mode"] = info.st_mode & 0o7777
                with open(full, "rb") as handle:
                    content = handle.read()
                try:
                    entry["content"] = content.decode("utf-8")
                except UnicodeDecodeError:
                    entry["content"] = fs(content)
                entry["mtime_ns"] = info.st_mtime_ns
                entry["nlink"] = info.st_nlink
            entries.append((rel, entry))
    return [entry for _, entry in sorted(entries, key=lambda item: item[0])]


# ---------------------------------------------------------------------------
# 子任务：本地存储
# ---------------------------------------------------------------------------
def child_local(payload: dict[str, Any]) -> Any:
    values = _bootstrap(payload["python_repo"])
    import errno  # noqa: PLC0415

    from app.adapters.system.host import SystemUtils  # noqa: PLC0415
    from app.modules.filemanager.storages import local as local_module  # noqa: PLC0415
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
    from app.runtime.stop import runtime_stop_state  # noqa: PLC0415
    from app.schemas.exception import StorageQueryError  # noqa: PLC0415
    from app.schemas.file import FileItem  # noqa: PLC0415

    real_replace = os.replace
    real_name_max = LocalStorage._resolve_name_max.__func__
    real_reflink_copy = SystemUtils._reflink_copy

    def simulated_reflink_copy(src: Path, dest: Path) -> tuple[int, str]:
        """模拟支持写时复制的文件系统：复制内容并 copystat。"""
        try:
            shutil.copyfile(src, dest)
            shutil.copystat(src, dest)
            return 0, ""
        except OSError as err:
            return -1, f"Linux ioctl(FICLONE) 失败: {err}"

    def unsupported_reflink_copy(src: Path, dest: Path) -> tuple[int, str]:
        """模拟不支持写时复制：与 Linux 上 ioctl 返回 EOPNOTSUPP 相同，先建出空目标。"""
        with open(src, "rb"), open(dest, "wb"):
            pass
        return -1, "Linux ioctl(FICLONE) 失败: [Errno 95] Operation not supported"

    results: dict[str, Any] = {}
    for mode in ("proxy", "direct"):
        values["FS_PROXY_ENABLED"] = mode == "proxy"
        mode_results = []
        for sc in LOCAL_SCENARIOS:
            values["TRANSFER_COPY_TRY_REFLINK"] = (sc.get("settings") or {}).get("TRANSFER_COPY_TRY_REFLINK", True)
            import uuid  # noqa: PLC0415

            counter = {"n": 0}

            def fake_uuid4(counter: dict[str, int] = counter) -> uuid.UUID:
                counter["n"] += 1
                return uuid.UUID(int=counter["n"])

            uuid.uuid4 = fake_uuid4  # type: ignore[assignment]
            local_module.uuid.uuid4 = fake_uuid4  # type: ignore[attr-defined]
            if sc.get("name_max") is not None:
                LocalStorage._resolve_name_max = classmethod(lambda cls, d, n=sc["name_max"]: n)
            else:
                LocalStorage._resolve_name_max = classmethod(real_name_max)
            SystemUtils._reflink_copy = staticmethod({
                "unsupported": unsupported_reflink_copy, "copy": simulated_reflink_copy,
            }.get(sc.get("reflink"), real_reflink_copy))
            moved: dict[str, str] = {}

            def fake_replace(src: Any, dst: Any, *args: Any, moved: dict[str, str] = moved) -> None:
                if moved.get("source") is not None and Path(src) == Path(moved["source"]):
                    raise OSError(errno.EXDEV, "Invalid cross-device link")
                return real_replace(src, dst, *args)

            local_module.os.replace = fake_replace if sc.get("cross_device") else real_replace  # type: ignore
            tmp = Path(tempfile.mkdtemp(prefix="mpst-"))
            root = tmp / "root"
            root.mkdir()
            try:
                _build_tree(root, sc["tree"])
                storage = LocalStorage()
                outputs = []
                for st in sc["steps"]:
                    args = {k: _decode_text(v, str(root)) for k, v in st["args"].items()}
                    for key in ("fileitem",):
                        if key in args:
                            args[key] = FileItem(**{k: _decode_text(v, str(root)) for k, v in st["args"][key].items()})
                    op = st["op"]
                    if op == "move" and sc.get("cross_device"):
                        moved["source"] = args["fileitem"].path
                    try:
                        if op == "stop_transfer":
                            runtime_stop_state.stop_transfer(args["path"])
                            value: Any = None
                        elif op in ("get_item", "get_item_strict", "get_folder"):
                            value = getattr(storage, op)(Path(args["path"]))
                        elif op in ("check", "support_transtype"):
                            value = getattr(storage, op)()
                        elif op == "is_support_transtype":
                            value = storage.is_support_transtype(args["transtype"])
                        elif op in ("copy", "move"):
                            kwargs = {"try_reflink": args["try_reflink"]} if "try_reflink" in args else {}
                            value = getattr(storage, op)(args["fileitem"], Path(args["path"]), args["new_name"],
                                                         **kwargs)
                        elif op in ("link", "softlink", "reflink"):
                            value = getattr(storage, op)(args["fileitem"], Path(args["target_file"]))
                        elif op == "upload":
                            value = storage.upload(args["fileitem"], Path(args["path"]), args.get("new_name"))
                        elif op in ("create_folder", "rename"):
                            value = getattr(storage, op)(args["fileitem"], args["name"])
                        elif op == "snapshot":
                            kwargs = {k: v for k, v in st["args"].items() if k != "path"}
                            if "previous_snapshot" in kwargs:
                                kwargs["previous_snapshot"] = {
                                    _decode_text(k, str(root)): v for k, v in kwargs["previous_snapshot"].items()
                                }
                            value = storage.snapshot(Path(args["path"]), **kwargs)
                        else:
                            value = getattr(storage, op)(args["fileitem"])
                        if op == "snapshot":
                            outputs.append(_encode_snapshot(value, str(root)))
                        elif op == "list" and isinstance(value, list):
                            # 列举顺序：目录在前、文件在后；组内为 readdir 顺序，与文件系统有关，按原始字节排序。
                            value = sorted(value, key=lambda v: (v.type != "dir", os.fsencode(v.path)))
                            outputs.append(_encode_result(value, str(root), FileItem))
                        else:
                            outputs.append(_encode_result(value, str(root), FileItem))
                    except StorageQueryError as err:
                        outputs.append({"raises": "StorageQueryError", "message": _encode_text(str(err), str(root))})
                    except OSError as err:
                        outputs.append({"raises": "OSError", "errno": err.errno})
                    except Exception as err:  # noqa: BLE001
                        outputs.append({"raises": type(err).__name__, "message": _encode_text(str(err), str(root))})
                runtime_stop_state.transfer_stop_paths()
                mode_results.append({"name": sc["name"], "results": outputs, "after": _tree_state(root)})
            finally:
                shutil.rmtree(tmp)
                # 清空残留的停止标记（取消场景的第二次复制已消费）。
                for path in list(getattr(runtime_stop_state, "transfer_stop_paths")()):
                    runtime_stop_state.consume_transfer_stop(path)
        results[mode] = mode_results
    LocalStorage._resolve_name_max = classmethod(real_name_max)
    return results


def _encode_result(value: Any, root: str, file_item_cls: Any) -> Any:
    if isinstance(value, file_item_cls):
        return {"item": _fileitem_json(value, root)}
    if isinstance(value, list):
        return {"items": [_fileitem_json(v, root) for v in value]}
    if isinstance(value, Path):
        return {"path": _encode_text(str(value), root)}
    return {"value": value}


def _encode_snapshot(value: dict[str, Any], root: str) -> dict[str, Any]:
    """目录快照：键为路径（非 UTF-8 路径写成 ``hex:`` 加原始字节十六进制），按键排序。"""
    snapshot = {}
    for key, info in value.items():
        entry = dict(info)
        if entry.get("fileid") is not None:
            entry["fileid"] = "<fileid>"
        encoded = _encode_text(key, root)
        snapshot[encoded if isinstance(encoded, str) else "hex:" + encoded["fs_hex"]] = entry
    return {"snapshot": dict(sorted(snapshot.items()))}


# ---------------------------------------------------------------------------
# 子任务：纯函数
# ---------------------------------------------------------------------------
def child_units(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"])
    import fnmatch  # noqa: PLC0415
    import mimetypes  # noqa: PLC0415
    import re  # noqa: PLC0415
    import uuid  # noqa: PLC0415
    from email.utils import formatdate  # noqa: PLC0415

    from app.api.endpoints import storage as storage_endpoint  # noqa: PLC0415
    from app.application import storage as storage_app  # noqa: PLC0415
    from app.foundation import text as text_tools  # noqa: PLC0415
    from app.foundation.crypto import HashUtils  # noqa: PLC0415
    from app.modules.filemanager import storages as storages_module  # noqa: PLC0415
    from app.modules.filemanager.storages import StorageBase  # noqa: PLC0415
    from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
    from app.runtime.progress import ProgressHelper  # noqa: PLC0415
    from app.schemas.exception import StorageQueryError  # noqa: PLC0415
    from app.schemas.file import FileItem, FileURI  # noqa: PLC0415
    from app.schemas.system import StorageConf  # noqa: PLC0415

    # 中间文件命名：固定 uuid 与文件名上限。
    temp_names = []
    for case in TEMP_NAME_CASES:
        name = case["name"]
        name = os.fsdecode(bytes.fromhex(name["fs_hex"])) if isinstance(name, dict) else name
        uuid.uuid4 = lambda: uuid.UUID(int=0xABCDEF)  # type: ignore[assignment]
        LocalStorage._resolve_name_max = classmethod(lambda cls, d, n=case["name_max"]: n)
        scoped = LocalStorage._scoped_temp_path(Path("/d") / name, case["suffix"]).name
        compact = LocalStorage._compact_temp_path(Path("/d"), case["suffix"]).name
        temp_names.append({**case, "scoped": _encode_text(scoped, "/nonexistent-root"),
                           "compact": compact})

    uris = []
    for raw in URI_CASES:
        storage, path = FileURI.split_uri(raw)
        parsed = FileURI.from_uri(raw)
        uris.append({"uri": raw, "split": [storage, path], "from_uri": [parsed.storage, parsed.path],
                     "uri_property": parsed.uri})

    configs = []
    for case in STORAGE_CONFIG_CASES:
        try:
            result: Any = {"ok": storage_app.normalize_storage_configurations(case["value"], case.get("previous"))}
        except ValueError as err:
            result = {"error": str(err).split("\n")[0] if "validation error" not in str(err) else "validation"}
        except Exception as err:  # noqa: BLE001
            result = {"error_type": type(err).__name__}
        configs.append({**case, **result})

    snapshots = []
    for storages in SNAPSHOT_STORAGES:
        snap = storage_app.StorageSnapshot([StorageConf(**s) for s in storages])
        probes = ["local", "smb", "u115", "nas-1", "nas-2", "x", "None", "unknown"] + [
            ref for ref in snap.references]
        snapshots.append({
            "storages": storages,
            "payload": snap.to_payload(),
            "has_remote_instances": snap.has_remote_instances,
            "legacy_snapshot_aliases": snap.legacy_snapshot_aliases,
            "lookups": {probe: {"id": snap.get_id(probe), "type": snap.get_type(probe),
                                "aliases": list(snap.get_aliases(probe))} for probe in sorted(set(probes))},
        })
    payloads = []
    for payload_case in SNAPSHOT_PAYLOADS:
        try:
            restored = storage_app.StorageSnapshot.from_payload(payload_case)
            payloads.append({"payload": payload_case, "ok": restored.to_payload()})
        except ValueError as err:
            payloads.append({"payload": payload_case, "error": str(err)})

    child_names = [{"name": n, "safe": storage_endpoint._is_safe_storage_child_name(n)} for n in CHILD_NAME_CASES]

    natural = sorted(SORT_NAMES, key=text_tools.natural_sort_key)
    filters = []
    for keyword in KEYWORDS:
        if keyword:
            try:
                pattern = re.compile(fnmatch.translate(keyword), re.IGNORECASE)
                matched: Any = [n for n in SORT_NAMES if pattern.match(n or "")]
            except re.error as err:
                matched = {"error": str(err)}
        else:
            matched = list(SORT_NAMES)
        filters.append({"keyword": keyword, "translate": fnmatch.translate(keyword) if keyword else None,
                        "matched": matched})

    # 传输进度：transfer_process 写入的进度快照。
    path = "/media/进度/a.mkv"
    callback = storages_module.transfer_process(path)
    helper = ProgressHelper(HashUtils.md5(path))
    progress = [{"start": helper.get()}]
    for percent in TRANSFER_PROGRESS:
        callback(percent)
        progress.append({"percent": percent, "snapshot": helper.get()})
    progress_doc = {"path": path, "key": HashUtils.md5(path), "steps": progress}

    # 快照算法：模拟存储。
    class FakeStorage(StorageBase):
        schema = LocalStorage.schema

        def __init__(self, case: dict[str, Any]) -> None:
            self.case = case

        @property
        def snapshot_strict_query(self) -> bool:
            return self.case["strict"]

        @property
        def snapshot_check_folder_modtime(self) -> bool:
            return self.case["check_modtime"]

        def _item(self, path: str) -> Any:
            info = self.case["tree"][path]
            item_path = None if path in self.case.get("nopath", []) else (
                path + "/" if info["type"] == "dir" else path)
            return FileItem(storage="local", path=item_path, type=info["type"], name=Path(path).name,
                            size=info.get("size"), modify_time=info.get("modify_time"), fileid=info.get("fileid"))

        def _children(self, fileitem: Any) -> Any:
            base = fileitem.path.rstrip("/")
            error = self.case.get("errors", {}).get(base)
            if error == "list":
                raise OSError(5, "Input/output error")
            if error == "query":
                raise StorageQueryError(f"查询失败: {base}")
            if error == "none":
                return None
            return [self._item(p) for p in self.case["tree"] if str(Path(p).parent) == base and p != base]

        def list(self, fileitem: Any) -> Any:
            return self._children(fileitem)

        def list_strict(self, fileitem: Any) -> Any:
            return self._children(fileitem)

        def get_item(self, path: Path) -> Any:
            key = path.as_posix()
            if self.case.get("errors", {}).get(key) == "get":
                raise OSError(5, "Input/output error")
            return self._item(key) if key in self.case["tree"] else None

        def get_item_strict(self, path: Path) -> Any:
            key = path.as_posix()
            if self.case.get("errors", {}).get(key) == "get":
                raise StorageQueryError(f"状态未知: {key}")
            return self._item(key) if key in self.case["tree"] else None

        def init_storage(self) -> None: ...
        def check(self) -> bool: return True
        def create_folder(self, *a: Any) -> Any: ...
        def get_folder(self, *a: Any) -> Any: ...
        def delete(self, *a: Any) -> Any: ...
        def rename(self, *a: Any) -> Any: ...
        def download(self, *a: Any) -> Any: ...
        def upload(self, *a: Any) -> Any: ...
        def detail(self, *a: Any) -> Any: ...
        def copy(self, *a: Any, **k: Any) -> Any: ...
        def move(self, *a: Any) -> Any: ...
        def link(self, *a: Any) -> Any: ...
        def softlink(self, *a: Any) -> Any: ...
        def usage(self) -> Any: ...

    snapshot_algo = []
    for case in SNAPSHOT_ALGO_CASES:
        fake = FakeStorage(case)
        try:
            outcome: Any = {"result": fake.snapshot(Path(case["path"]), **case["kwargs"])}
        except Exception as err:  # noqa: BLE001
            outcome = {"raises": type(err).__name__, "message": str(err)}
        snapshot_algo.append({**case, **outcome})

    # mimetypes 内置表（不读系统 mime.types）与 FileResponse 头。
    mimetypes.knownfiles = []
    mimetypes.init(files=[])
    mime = [{"name": n, "guess": list(mimetypes.guess_type(n))} for n in MIME_SAMPLES]
    headers = []
    for mtime_ns, size in ((FILE_MTIME_NS, 5), (1_700_000_000_000_000_000, 0), (1_234_567_890_999_999_999, 12),
                           (0, 1), (1_700_000_000_100_000_000, 3)):
        # 与 CPython 的 stat 结果相同：秒 + 纳秒 * 1e-9（双精度）。
        st_mtime = mtime_ns // 10**9 + (mtime_ns % 10**9) * 1e-9
        etag_base = str(st_mtime) + "-" + str(size)
        import hashlib  # noqa: PLC0415

        headers.append({"mtime_ns": mtime_ns, "size": size, "st_mtime": st_mtime,
                        "last_modified": formatdate(st_mtime, usegmt=True),
                        "etag": f'"{hashlib.md5(etag_base.encode(), usedforsecurity=False).hexdigest()}"'})

    return {
        "transtype": LocalStorage.transtype,
        "constants": {"PARTIAL_SUFFIX": LocalStorage.PARTIAL_SUFFIX,
                      "STAGED_LINK_SUFFIX": LocalStorage.STAGED_LINK_SUFFIX,
                      "DEFAULT_NAME_MAX": LocalStorage.DEFAULT_NAME_MAX,
                      "PARTIAL_STALE_SECONDS": LocalStorage.PARTIAL_STALE_SECONDS,
                      "chunk_size": LocalStorage.chunk_size},
        "temp_names": temp_names,
        "uris": uris,
        "storage_configs": configs,
        "storage_snapshots": snapshots,
        "snapshot_payloads": payloads,
        "child_names": child_names,
        "natural_sort": {"input": SORT_NAMES, "sorted": natural},
        "keyword_filters": filters,
        "transfer_progress": progress_doc,
        "snapshot_algorithm": snapshot_algo,
        "mimetypes": {"samples": mime, "types_map": dict(sorted(mimetypes.types_map.items())),
                      "encodings_map": dict(sorted(mimetypes.encodings_map.items())),
                      "suffix_map": dict(sorted(mimetypes.suffix_map.items()))},
        "file_headers": headers,
    }


# ---------------------------------------------------------------------------
# 子任务：接口
# ---------------------------------------------------------------------------
def child_api(payload: dict[str, Any]) -> Any:
    _bootstrap(payload["python_repo"], {"FS_PROXY_ENABLED": False})
    import mimetypes  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    mimetypes.knownfiles = []
    mimetypes.init(files=[])

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import storage as storage_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application import configuration  # noqa: PLC0415
    from app.application.storage import StorageAwareSystemConfigService  # noqa: PLC0415
    from app.chain.storage import StorageChain  # noqa: PLC0415
    from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415
    from app.schemas.types import SystemConfigKey  # noqa: PLC0415

    class MemoryRepository:
        """系统配置的内存实现（等同 SystemConfigOper 的读写语义）。"""

        def __init__(self, values: dict[str, Any]) -> None:
            import copy  # noqa: PLC0415

            self.copy = copy
            self.values = values

        def _key(self, key: Any) -> str:
            return key.value if isinstance(key, SystemConfigKey) else key

        def get(self, key: Any = None) -> Any:
            return self.copy.deepcopy(self.values.get(self._key(key)))

        def set(self, key: Any, value: Any) -> Any:
            key = self._key(key)
            if key in self.values and self.values[key] == value:
                return None
            self.values[key] = self.copy.deepcopy(value)
            return True

        def update_atomically(self, key: Any, mutation: Any) -> Any:
            key = self._key(key)
            result, value = mutation(None, self.copy.deepcopy(self.values.get(key)))
            self.values[key] = self.copy.deepcopy(value)
            return result

        def delete(self, key: Any) -> bool:
            self.values.pop(self._key(key), None)
            return True

    class SyncExecutor:
        async def run(self, func: Any) -> Any:
            return func()

    module = FileManagerModule()
    module.init_module()

    def run_module(self: Any, method: str, *args: Any, **kwargs: Any) -> Any:
        """非严格模块调度：模块异常记录后视为无结果（同 ModuleInvocationDispatcher）。"""
        try:
            return getattr(module, method)(*args, **kwargs)
        except Exception:  # noqa: BLE001
            return None

    # 递归改名只在遇到媒体文件时才用到整理链（命名推荐属于 #42），这里不构造它。
    storage_endpoint.TransferChain = lambda: None  # type: ignore[attr-defined]
    from app.runtime.config import settings  # noqa: PLC0415

    storage_endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(  # type: ignore[attr-defined]
        media_extensions=tuple(settings.RMT_MEDIAEXT), subtitle_extensions=tuple(settings.RMT_SUBEXT),
        audio_extensions=tuple(settings.RMT_AUDIOEXT), temp_path=str(settings.TEMP_PATH))
    StorageChain.__init__ = lambda self, *a, **k: None  # type: ignore[assignment]
    StorageChain.run_module = run_module  # type: ignore[assignment]

    principals = {
        "admin": SimpleNamespace(id=1, name="admin", is_superuser=True, notification_identity="a"),
        "manager": SimpleNamespace(id=2, name="manager", is_superuser=False, notification_identity="m"),
        "user": SimpleNamespace(id=3, name="user", is_superuser=False, notification_identity="u"),
    }

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return principals[request.headers["x-contract-user"]]

    # 本文件启用了延迟注解，FastAPI 需要真实类型才能注入请求对象。
    principal.__annotations__["request"] = Request

    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(storage_endpoint.router, prefix="/api/v1/storage")
    for dep in ("get_current_active_user", "get_current_active_manage_user", "get_current_active_superuser"):
        app.dependency_overrides[getattr(auth_deps, dep)] = principal
    client = TestClient(app, raise_server_exceptions=False)

    scenarios = []
    for sc in API_SCENARIOS:
        tmp = Path(tempfile.mkdtemp(prefix="mpsa-"))
        root = tmp / "root"
        root.mkdir()
        try:
            _build_tree(root, API_TREE)
            config = sc["config"]
            values: dict[str, Any] = {}
            if "storages" in config:
                values["Storages"] = config["storages"]
            if "directories" in config:
                values["Directories"] = json.loads(json.dumps(config["directories"]).replace(R, str(root)))
            configuration.configure_system_config(StorageAwareSystemConfigService(
                repository=MemoryRepository(values), async_executor=SyncExecutor()))
            exchanges = []
            for request in sc["requests"]:
                body = request.get("body")
                kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
                if "raw" in request:
                    kwargs["content"] = request["raw"].encode()
                    kwargs["headers"]["content-type"] = "application/json"
                elif "body" in request:
                    kwargs["content"] = json.dumps(body).replace(R, str(root)).encode()
                    kwargs["headers"]["content-type"] = "application/json"
                if "query" in request:
                    kwargs["params"] = request["query"]
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                exchanges.append(_encode_response(response, str(root)))
            storages_after = configuration.get_configured_system_config().get(SystemConfigKey.Storages)
            scenarios.append({**sc, "responses": exchanges, "storages_after": storages_after,
                              "after": _tree_state(root)})
        finally:
            shutil.rmtree(tmp)
    return {"tree": API_TREE, "directories": DIRECTORIES, "scenarios": scenarios}


RECORDED_HEADERS = (
    "content-type", "x-total-count", "x-result-count", "x-page", "x-page-size", "content-disposition",
    "accept-ranges", "etag", "last-modified",
)


def _normalize_json(value: Any, root: str) -> Any:
    if isinstance(value, dict):
        out = {k: _normalize_json(v, root) for k, v in value.items()}
        if "path" in out and "type" in out and "storage" in out:
            if out.get("type") == "dir" and out.get("modify_time") is not None:
                out["modify_time"] = "<mtime>"
            if out.get("change_time_ns") is not None:
                out["change_time_ns"] = "<ctime>"
            if out.get("fileid") is not None:
                out["fileid"] = "<fileid>"
        return out
    if isinstance(value, list):
        return [_normalize_json(v, root) for v in value]
    if isinstance(value, str):
        return value.replace(root, R)
    return value


def _encode_response(response: Any, root: str) -> dict[str, Any]:
    headers = {name: response.headers[name] for name in RECORDED_HEADERS if name in response.headers}
    if "content-length" in response.headers and not response.headers.get("content-type", "").startswith(
            "application/json"):
        headers["content-length"] = response.headers["content-length"]
    out: dict[str, Any] = {"status": response.status_code, "headers": headers}
    if response.headers.get("content-type", "").startswith("application/json"):
        out["json"] = _normalize_json(response.json(), root)
    else:
        try:
            out["text"] = response.content.decode("utf-8")
        except UnicodeDecodeError:
            out["hex"] = response.content.hex()
    return out


CHILDREN = {"local": child_local, "units": child_units, "api": child_api}


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpstc-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": TIMEZONE, "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input=json.dumps({"python_repo": python_repo}), env=env, cwd=tmp, capture_output=True, text=True,
            check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr[-6000:]}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
    finally:
        shutil.rmtree(tmp)


def _git(python_repo: str, *args: str) -> str:
    return subprocess.run(["git", "-C", python_repo, *args], capture_output=True, text=True, check=True).stdout.strip()


def _meta(python_repo: str, packages: tuple[str, ...], extra: dict[str, Any]) -> dict[str, Any]:
    from importlib import metadata  # noqa: PLC0415

    return {
        "generator": GENERATOR,
        "git": {
            "sha": _git(python_repo, "rev-parse", "HEAD"),
            "dirty": bool(_git(python_repo, "status", "--porcelain")),
        },
        "python": ".".join(map(str, sys.version_info[:3])),
        "packages": {name: metadata.version(name) for name in packages},
        **extra,
    }


def _write(path: Path, document: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        os.umask(0o022)
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True, default=str))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    local = _run_child("local", python_repo)
    units = _run_child("units", python_repo)
    api = _run_child("api", python_repo)

    steps = sum(len(sc["steps"]) for sc in LOCAL_SCENARIOS)
    _write(output / "local.json", {
        "meta": _meta(python_repo, (), {"count": len(LOCAL_SCENARIOS), "steps": steps, "fixed_now": FIXED_NOW,
                                        "modes": ["proxy", "direct"]}),
        "scenarios": [
            {**sc, "results": {mode: local[mode][index]["results"] for mode in local},
             "after": {mode: local[mode][index]["after"] for mode in local}}
            for index, sc in enumerate(LOCAL_SCENARIOS)
        ],
    })
    _write(output / "units.json", {"meta": _meta(python_repo, ("pydantic",), {}), **units})
    requests = sum(len(sc["requests"]) for sc in api["scenarios"])
    _write(output / "api.json", {
        "meta": _meta(python_repo, ("fastapi", "starlette", "pydantic"),
                      {"count": len(api["scenarios"]), "requests": requests}),
        **api,
    })
    print(f"本地存储 {len(LOCAL_SCENARIOS)} 个场景（{steps} 步 × 2 种模式），接口 {len(api['scenarios'])} 个场景"
          f"（{requests} 个请求），已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
