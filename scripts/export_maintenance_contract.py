#!/usr/bin/env python3
"""
从 Python 版导出数据库维护契约（工单 #94）：备份文件与用例、PostgreSQL 客户端选择、历史数据清理、4 个备份接口。

必须用 Python 仓的虚拟环境运行，只读 Python 仓；需要 ``/usr/bin`` 下有 ``pg_dump`` 与 ``pg_restore``：

    /path/to/MoviePilot/.venv/bin/python -I scripts/export_maintenance_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/maintenance \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``backup.json``：``names`` 为文件名解析，``available`` 为 ``BackupFiles.available_name``，``service`` 为
  ``DatabaseBackupService`` 配真实 ``BackupFiles`` 与替身后端的逐步结果和目录内容，``tools`` 为
  ``PostgreSQLBackupBackend`` 配替身执行器时发出的命令、环境变量与错误。
- ``cleanup.json``：真实 ``DataCleanupService`` 与 ``DatabaseCleanupRepository`` 在一次性库上的报告、进度与剩余记录。
- ``api.json``：``TestClient`` 调用真实端点、真实备份服务与真实 ``pg_dump``。

库名、口令与版本都是合成值。清理的当前时刻固定，备份文件名中的时间换成占位符。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile
from datetime import datetime
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
GENERATOR = "scripts/export_maintenance_contract.py"
NOW = "2026-12-22T03:30:00.250000"
ERRORS = {"DatabaseBackupInProgressError": "in_progress", "ValueError": "invalid", "FileNotFoundError": "not_found"}


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    import importlib.util  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


message = _load("export_message_contract")
site, transfer = message.site, message.transfer


def _error(error: Exception) -> dict[str, str]:
    return {"error": ERRORS.get(type(error).__name__, "failed"), "text": str(error)}


# ---------------------------------------------------------------------------
# 备份文件、用例与客户端选择
# ---------------------------------------------------------------------------
NAMES = [
    "moviepilot_v2.0.0_postgresql_20261222_030000.dump",
    "moviepilot_v2.0.0-beta.1_postgresql_20261222_030000_2.dump",
    "moviepilot_v2.0.0+build-5_postgresql_20261222_030000.dump",
    "moviepilot_postgresql_20261222_030000.dump",
    "postgresql_20261222_030000.dump",
    "postgresql_20261222_030000_12.dump",
    "sqlite_20240101_000000.db",
    "moviepilot_v1.9.0_sqlite_20240101_000000.db",
    "postgresql_20261222_030000.db",
    "my-plugin_data_postgresql_20261222_030000.dump",
    "a_v2.0_postgresql_20261222_030000.dump",
    "a_v2.0.0_b_postgresql_20261222_030000.dump",
    "postgresql_postgresql_20261222_030000.dump",
    "postgresql_20261322_030000.dump",
    "postgresql_20260230_030000.dump",
    "postgresql_00000101_000000.dump",
    "postgresql_20261222_240000.dump",
    "postgresql_20261222_235960.dump",
    "_postgresql_20261222_030000.dump",
    "-a_postgresql_20261222_030000.dump",
    "mysql_20261222_030000.dump",
    "postgresql_2026122_030000.dump",
    "postgresql_20261222_030000.dump.partial",
    "postgresql_20261222_030000.DUMP",
    "postgresql_20261222_030000_.dump",
    "postgresql_20261222_030000.dump\n",
    " postgresql_20261222_030000.dump",
    "../postgresql_20261222_030000.dump",
    "a/postgresql_20261222_030000.dump",
    "/etc/passwd",
    "app.env",
    ".database-abcd1234.dump.partial",
    "",
    "..",
    "备份_postgresql_20261222_030000.dump",
]


def _names(files_type: Any) -> list[dict[str, Any]]:
    out = []
    for name in NAMES:
        item: dict[str, Any] = {"name": name}
        try:
            item.update(target=files_type.target(name), db_type=files_type.database_type(name))
        except ValueError as error:
            out.append({**item, **_error(error)})
            continue
        try:
            item["created_at"] = files_type.created_at(name).isoformat()
        except ValueError:
            item["created_at"] = None
        out.append(item)
    return out


AVAILABLE = [
    {},
    {"version": "2.5.1"},
    {"version": " v2.5.1-rc.1 "},
    {"version": "v2.5"},
    {"version": "latest"},
    {"version": "2.5.1/../x"},
    {"version": "   "},
    {"target": "plugin", "version": "1.0.0"},
    {"target": "plugin"},
    {"target": "my_plugin-2"},
    {"target": "../plugin"},
    {"target": ""},
    {"target": "插件"},
    {"version": "1.0.0", "existing": ["moviepilot_v1.0.0_postgresql_20261222_033000.dump"]},
    {"version": "1.0.0", "existing": ["moviepilot_v1.0.0_postgresql_20261222_033000.dump",
                                      "moviepilot_v1.0.0_postgresql_20261222_033000_1.dump",
                                      "moviepilot_v1.0.0_postgresql_20261222_033000_3.dump"]},
    {"version": "1.0.0", "suffix": ".bak"},
]


def _available(files_type: Any, version: str) -> list[dict[str, Any]]:
    out = []
    for case in AVAILABLE:
        with tempfile.TemporaryDirectory() as root:
            for name in case.get("existing", ()):
                (Path(root) / name).write_bytes(b"x")
            given = {"target": case.get("target", "moviepilot"), "version": case.get("version"), "suffix": case.get("suffix", ".dump")}
            try:
                result: dict[str, Any] = {"name": files_type(Path(root)).available_name(
                    db_type="postgresql", created_at=datetime.fromisoformat(NOW), **given)}
            except ValueError as error:
                result = _error(error)
            if given["version"] is None and given["target"] == "moviepilot":
                given["version"] = version  # 主程序未指定版本时取当前版本，由调用方传入
            out.append({**given, "existing": case.get("existing", []), "now": NOW, **result})
    return out


def _dump(day: str, clock: str = "030000", prefix: str = "moviepilot_v1.0.0_postgresql") -> str:
    return f"{prefix}_{day}_{clock}.dump"


OLD = [_dump("20261221"), _dump("20261220"), _dump("20261219"), _dump("20261218")]
OTHERS = ["app.env", "user.db", ".database-abcd1234.dump.partial", "postgresql_20261201_030000.dump.bak",
          "moviepilot_v1.0.0_postgresql_20261201.dump", "notes.txt", "postgresql_20261201_030000.tar"]
OK: dict[str, Any] = {"content": "archive", "valid": True}


def _service_scenarios() -> list[dict[str, Any]]:
    create = {"op": "create"}
    return [
        {"name": "目录不存在", "steps": [{"op": "list"}, {"op": "verify", "name": OLD[0]}, {"op": "delete", "name": OLD[0]}, create, {"op": "list"}]},
        {"name": "同一秒连续备份加序号", "steps": [create, create, create, {"op": "list"}]},
        {"name": "份数保留", "max_count": 3, "files": OLD, "steps": [create, {"op": "list"}, {**create, "now": "2026-12-23T03:30:00"}]},
        {"name": "份数保留为一", "max_count": 1, "files": [*OLD, *OTHERS], "steps": [create]},
        {"name": "天数保留的边界", "retention_days": 2,
         "files": [_dump("20261220", "033000"), _dump("20261220", "033001"), _dump("20261220", "032959"), _dump("20261221"), *OTHERS],
         "steps": [create, {**create, "now": "2026-12-23T03:30:00"}]},
        {"name": "天数与份数同时生效", "retention_days": 30, "max_count": 2, "files": [*OLD, _dump("20251220")], "steps": [create]},
        {"name": "零表示不清理", "files": [*OLD, _dump("20001220"), *OTHERS], "steps": [create]},
        {"name": "其他目标与旧格式也计入保留", "max_count": 2,
         "files": ["sqlite_20240101_000000.db", "postgresql_20261221_030000.dump", _dump("20261220", prefix="plugin_postgresql")], "steps": [create]},
        {"name": "时间倒退时不删除刚创建的备份", "max_count": 2, "files": OLD, "steps": [{**create, "now": "2020-01-01T00:00:00"}]},
        {"name": "负数天数", "retention_days": -1, "files": OLD, "steps": [create, {"op": "list"}, {"op": "delete", "name": OLD[0]}]},
        {"name": "负数份数", "max_count": -3, "files": OLD, "steps": [create]},
        {"name": "天数过大", "retention_days": 99999999, "files": OLD, "steps": [create]},
        {"name": "备份失败", "max_count": 1, "files": OLD, "steps": [{**create, "backend": {"error": "pg_dump 执行失败，退出码 1", "content": "half"}}, create]},
        {"name": "校验不通过", "max_count": 1, "files": OLD, "steps": [
            {**create, "backend": {**OK, "valid": False, "detail": "pg_restore 退出码 1"}},
            {**create, "backend": {**OK, "valid": False, "detail": None}},
            {**create, "backend": {**OK, "valid": False, "detail": ""}},
            {**create, "backend": {**OK, "verify_error": "未找到 pg_restore"}}]},
        {"name": "版本号不能命名", "version": "nightly", "files": OLD, "steps": [create]},
        {"name": "时间无效的文件名", "max_count": 1, "files": ["postgresql_20261322_030000.dump", *OLD],
         "steps": [{"op": "list"}, {"op": "delete", "name": "postgresql_20261322_030000.dump"}, {"op": "list"}]},
        {"name": "时间无效的文件名使清理失败", "max_count": 1, "files": ["postgresql_20261322_030000.dump", *OLD], "steps": [create]},
        {"name": "校验与删除", "files": [*OLD, "sqlite_20240101_000000.db", *OTHERS], "steps": [
            {"op": "verify", "name": OLD[0]}, {"op": "verify", "name": f"  {OLD[0]}\n"},
            {"op": "verify", "name": OLD[0], "backend": {**OK, "valid": False, "detail": "pg_restore 退出码 1"}},
            {"op": "verify", "name": OLD[0], "backend": {**OK, "verify_error": "未找到 pg_restore"}},
            {"op": "verify", "name": "sqlite_20240101_000000.db"}, {"op": "verify", "name": "app.env"}, {"op": "verify", "name": f"../{OLD[0]}"},
            {"op": "verify", "name": _dump("20990101")}, {"op": "delete", "name": "app.env"}, {"op": "delete", "name": f"./{OLD[0]}"},
            {"op": "delete", "name": ""}, {"op": "delete", "name": f" {OLD[1]} "}, {"op": "delete", "name": OLD[1]},
            {"op": "delete", "name": "sqlite_20240101_000000.db"}, {"op": "list"}]},
        {"name": "目录与备份同名", "dirs": [OLD[0]], "files": OLD[1:], "max_count": 2, "steps": [
            {"op": "list"}, {"op": "verify", "name": OLD[0]}, {"op": "delete", "name": OLD[0]}, create]},
        {"name": "还原", "files": [OLD[0], "sqlite_20240101_000000.db"], "steps": [
            {"op": "restore", "name": OLD[0]},
            {"op": "restore", "name": OLD[0], "backend": {**OK, "valid": False, "detail": "pg_restore 退出码 1"}},
            {"op": "restore", "name": OLD[0], "backend": {**OK, "restore_error": "pg_restore 执行失败，退出码 1"}},
            {"op": "restore", "name": "sqlite_20240101_000000.db"}, {"op": "restore", "name": _dump("20990101")}, {"op": "restore", "name": "x"}]},
    ]


def _service(files_type: Any) -> list[dict[str, Any]]:
    from app.application.backup import BackupPolicy, BackupVerification, DatabaseBackupService  # noqa: PLC0415

    class Backend:
        db_type, suffix = "postgresql", ".dump"

        def __init__(self) -> None:
            self.plan: dict[str, Any] = OK
            self.calls: list[str] = []

        def create(self, destination: Path) -> None:
            self.calls.append("create")
            destination.write_text(self.plan["content"])
            if "error" in self.plan:
                raise RuntimeError(self.plan["error"])

        def verify(self, _artifact: Path) -> Any:
            self.calls.append("verify")
            if "verify_error" in self.plan:
                raise RuntimeError(self.plan["verify_error"])
            return BackupVerification(self.plan["valid"], "pg_restore --list", self.plan.get("detail"))

        def restore(self, _artifact: Path) -> None:
            self.calls.append("restore")
            if "restore_error" in self.plan:
                raise RuntimeError(self.plan["restore_error"])

    out = []
    for scenario in _service_scenarios():
        with tempfile.TemporaryDirectory() as base:
            root = Path(base) / "backup"
            if scenario.get("files") or scenario.get("dirs"):
                root.mkdir()
            for name in scenario.get("files", ()):
                (root / name).write_text("old")
            for name in scenario.get("dirs", ()):
                (root / name).mkdir()
            clock = {"now": NOW}
            backend = Backend()
            service = DatabaseBackupService(
                backend=backend, artifact_store_factory=files_type,
                policy_reader=lambda: BackupPolicy(root, scenario.get("retention_days", 0), scenario.get("max_count", 0)),  # noqa: B023
                clock=lambda: datetime.fromisoformat(clock["now"]), version=scenario.get("version", "1.0.0"))  # noqa: B023

            def shape(item: Any) -> dict[str, Any]:
                assert item.path == root / item.name  # noqa: B023
                return {"name": item.name, "db_type": item.db_type, "created_at": item.created_at.isoformat(), "size": item.size, "target": item.target}

            steps = []
            for step in scenario["steps"]:
                clock["now"] = step.get("now", NOW)
                backend.plan, backend.calls = step.get("backend", OK), []
                try:
                    if step["op"] == "create":
                        result: Any = shape(service.create())
                    elif step["op"] == "list":
                        result = [shape(item) for item in service.list()]
                    elif step["op"] == "verify":
                        check = service.verify(step["name"])
                        result = {"valid": check.valid, "method": check.method, "detail": check.detail}
                    elif step["op"] == "delete":
                        result = service.delete(step["name"])
                    else:
                        result = shape(service.restore(step["name"]))
                    outcome: dict[str, Any] = {"value": result}
                except Exception as error:  # noqa: BLE001
                    outcome = _error(error)
                left = sorted((path.name, oct(path.stat().st_mode & 0o777) if path.read_text() != "old" else None)
                              for path in root.iterdir() if path.is_file()) if root.is_dir() else None
                steps.append({"now": NOW, "backend": OK, **step, **outcome, "calls": backend.calls, "left": left,
                              "root_mode": oct(root.stat().st_mode & 0o777) if "create" in backend.calls else None})
            out.append({"retention_days": 0, "max_count": 0, "version": "1.0.0", "files": [], "dirs": [], **scenario, "steps": steps})
    return out


PATH_DUMP, PATH_RESTORE = "/usr/bin/pg_dump", "/usr/bin/pg_restore"
CONNECTION = {"host": "db.test", "port": 5433, "username": "mp user", "password": "synthetic:p@ss", "database": "mp"}


def _tool_cases() -> list[dict[str, Any]]:
    both = {"pg_dump": PATH_DUMP, "pg_restore": PATH_RESTORE}
    cases: list[dict[str, Any]] = []

    def add(name: str, op: str, server: int | None, client: str = "16.4", **extra: Any) -> None:
        cases.append({"name": name, "op": op, "server": server, "tools": both, "version": f"{'pg_dump' if op == 'create' else 'pg_restore'} (PostgreSQL) {client}\n",
                      "connection": CONNECTION, "code": 0, "stdout": "; Archive\n", "stderr": "", "content": "PGDMP", "version_code": 0, **extra})

    for op in ("create", "restore"):
        tool = "pg_dump" if op == "create" else "pg_restore"
        add(f"{op} 同版本", op, 16)
        add(f"{op} 客户端更新", op, 14)
        add(f"{op} 客户端更旧", op, 17)
        add(f"{op} 优先版本目录", op, 15, tools={**both, f"/usr/lib/postgresql/15/bin/{tool}": f"/usr/lib/postgresql/15/bin/{tool}"})
        for server in (11, 12, 15, 16, 17, 18):
            add(f"{op} 17 客户端到 {server}", op, server, "17.2")
            add(f"{op} 17 客户端到 {server}，有 16 目录", op, server, "17.2",
                tools={**both, f"/usr/lib/postgresql/16/bin/{tool}": f"/usr/lib/postgresql/16/bin/{tool}"})
        add(f"{op} 开发版本", op, 18, "18beta1")
        add(f"{op} 发行版后缀", op, 16, "16.4 (Debian 16.4-1.pgdg120+1)")
        add(f"{op} 版本无法识别", op, 16, version="pg tool 16\n")
        add(f"{op} 版本命令失败", op, 16, version_code=1)
        add(f"{op} 服务端版本未知", op, None)
        add(f"{op} 缺少工具", op, 16, tools={})
        add(f"{op} 执行失败", op, 16, code=1, stderr="FATAL: password authentication failed")
        add(f"{op} 被信号结束", op, 16, code=-9)
        add(f"{op} 最少连接参数", op, 16, connection={**CONNECTION, "host": "", "port": None, "password": ""})
    add("create 空文件", "create", 16, content="")
    add("create 未写文件", "create", 16, content=None)
    add("restore 归档版本过新", "restore", 16, code=1, stderr="pg_restore: error: unsupported version (1.16) in file header\n")
    add("restore 只有版本提示", "restore", 16, code=1, stderr="unsupported version")
    add("verify 通过", "verify", 16)
    add("verify 没有内容", "verify", 16, stdout=" \n")
    add("verify 失败", "verify", 16, code=1, stdout="; partial")
    add("verify 缺少工具", "verify", 16, tools={"pg_dump": PATH_DUMP})
    add("verify 不看服务端版本", "verify", None)
    return cases


def _tools() -> list[dict[str, Any]]:
    from contextlib import contextmanager  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from sqlalchemy.engine import URL  # noqa: PLC0415

    from app.adapters.system.backup.database import PostgreSQLBackupBackend  # noqa: PLC0415

    out = []
    for case in _tool_cases():
        commands: list[dict[str, Any]] = []
        with tempfile.TemporaryDirectory() as root:
            artifact = Path(root) / "artifact"
            artifact.write_bytes(b"")
            if case["content"] is None:
                artifact.unlink()

            def runner(command: Any, *, env: Any, **_: Any) -> Any:
                if command[1] == "--version":
                    commands.append({"program": command[0], "args": command[1:], "env": {}})  # noqa: B023
                    assert "PGPASSWORD" not in env
                    return SimpleNamespace(returncode=case["version_code"], stdout=case["version"], stderr="")  # noqa: B023
                commands.append({"program": command[0], "args": ["<artifact>" if a == str(artifact) else a for a in command[1:]],  # noqa: B023
                                 "env": {k: env[k] for k in ("PGPASSWORD", "PGSSLMODE") if k in env}})
                if case["op"] == "create" and case["content"]:  # noqa: B023
                    artifact.write_text(case["content"])  # noqa: B023
                return SimpleNamespace(returncode=case["code"], stdout=case["stdout"], stderr=case["stderr"])  # noqa: B023

            connection = case["connection"]
            url = URL.create("postgresql+psycopg2", **{k: v or None for k, v in connection.items()})

            @contextmanager
            def connect() -> Any:
                yield SimpleNamespace(dialect=SimpleNamespace(server_version_info=(case["server"], 1) if case["server"] else None))  # noqa: B023

            backend = PostgreSQLBackupBackend(SimpleNamespace(url=url, connect=connect), runner=runner, tool_resolver=case["tools"].get)  # type: ignore[arg-type]
            os.environ.update(PGPASSWORD="inherited", PGSSLMODE="disable")
            try:
                value = getattr(backend, case["op"])(artifact)
                result: dict[str, Any] = {"value": None if value is None else {"valid": value.valid, "method": value.method, "detail": value.detail}}
            except Exception as error:  # noqa: BLE001
                result = _error(error)
            finally:
                del os.environ["PGPASSWORD"], os.environ["PGSSLMODE"]
        out.append({**case, "commands": commands, **result})
    return out


def child_backup(payload: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from app.adapters.system.backup.files import BackupFiles  # noqa: PLC0415
    from app.runtime.version import get_app_version  # noqa: PLC0415

    os.umask(0o022)
    return {"names": _names(BackupFiles), "available": _available(BackupFiles, get_app_version()), "service": _service(BackupFiles), "tools": _tools()}


# ---------------------------------------------------------------------------
# 历史数据清理
# ---------------------------------------------------------------------------
TABLES = ["message", "downloadhistory", "downloadfiles", "siteuserdata", "transferhistory", "transferaiqueue", "downloadfailure",
          "subscribe", "subscribehistory", "subscribeactivity", "subscriptionsearchtask", "subscriptionsearchbatch", "outboxmessage",
          "downloadpending", "transferpending"]
DAYS = {"message": 90, "download_history": 180, "site_userdata": 180, "transfer_history": 1095, "download_failure": 7,
        "subscribe_history": 1095, "outbox_completed": 30, "outbox_dead": 90}


def _sql(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, (int, float)):
        return str(value)
    return "'" + str(value).replace("'", "''") + "'"


def _insert(table: str, rows: list[dict[str, Any]], defaults: dict[str, Any] | None = None) -> list[str]:
    out = []
    for index, row in enumerate(rows, 1):
        full = {"id": index, **{k: v.format(id=index) if isinstance(v, str) else v for k, v in (defaults or {}).items()}, **row}
        columns = ", ".join(f'"{name}"' for name in full)
        out.append(f"INSERT INTO {table} ({columns}) VALUES ({', '.join(map(_sql, full.values()))})")
    return out


DOWNLOAD = {"path": "/d", "type": "电影", "title": "片{id}", "download_hash": "hash{id}"}
FILES = {"downloader": "qb", "state": 1}
TRANSFER = {"src": "/s{id}", "src_storage": "local"}
AI = {"status": "running", "origin": "auto", "attempts": 0, "created_at": "2020-01-01", "updated_at": "2020-01-01"}
TASK = {"task_id": "task{id}", "subscription_id": 1, "source": "x", "priority": 0, "position": 0, "phase": "x", "attempt_count": 0,
        "cancel_requested": 0, "created_at": "2020-01-01T00:00:00+00:00"}
BATCH = {"source": "x", "priority": 0, "total_count": 1, "finished_count": 1, "failed_count": 0, "cancelled_count": 0,
         "skipped_count": 0, "cancel_requested": 0, "created_at": "2020-01-01T00:00:00+00:00"}
OUTBOX = {"event_key": "event{id}", "topic": "t", "payload_version": 1, "payload": "{{}}", "attempt": 1, "created_at": "2020-01-01T00:00:00+00:00"}
ACTIVITY = {"event_id": "event{id}", "kind": "search", "source": "x", "status": "done", "started_at": "2020-01-01", "counts": "{{}}", "details": "[]", "tracking": "{{}}"}
SUBSCRIPTION = {"name": "剧{id}", "state": "R"}


def _boundary_seed() -> list[str]:
    """默认保留天数下每张表的边界：早于、等于、晚于截止点，空值与异常文本，以及不能删的状态。"""
    old, utc_old = "2020-01-01 00:00:00", "2020-01-01T00:00:00+00:00"
    states = ["queued", "running", "waiting", "retry", "completed", "failed", "cancelled", "skipped", ""]
    seed = _insert("message", [{"reg_time": value} for value in (
        "2026-09-22 23:59:59", "2026-09-23", "2026-09-23 00:00:00", "2026-09-24 08:00:00", "2026-12-22 03:00:00", None, "", "昨天")], {"title": "消息{id}"})
    seed += _insert("downloadhistory", [{"date": value} for value in (
        "2026-06-24 23:59:59", "2026-06-25 00:00:00", "2026-12-21 00:00:00", None, "")] + [{"date": "2026-06-01 00:00:00", "download_hash": None}], DOWNLOAD)
    seed += _insert("downloadfiles", [{"download_hash": value} for value in (
        "hash1", "hash1", "hash2", "hash3", "hash4", "hash5", "gone", None, "HASH2")], FILES)
    seed += _insert("siteuserdata", [{"updated_day": value} for value in ("2026-06-24", "2026-06-25", "2026-12-22", None, "")], {"domain": "a.test"})
    seed += _insert("transferhistory", [
        {"date": "2023-12-22 23:59:59"}, {"date": "2023-12-23 00:00:00"}, {"date": old, "transfer_task_id": "task-1"},
        {"date": old, "transfer_task_id": ""}, {"date": None}, {"date": old, "status": False}, {"date": "2026-12-01 00:00:00"}], TRANSFER)
    seed += _insert("transferaiqueue", [{"history_id": value} for value in (1, 2, 3, 6, 7, 999)], AI)
    seed += _insert("downloadfailure", [{"next_retry_at": value} for value in (
        "2026-12-15 03:29:59", "2026-12-15 03:30:00", "2026-12-15 03:30:01", "2026-12-30 00:00:00", None, "")], {"fingerprint": "print{id}"})
    seed += _insert("subscribe", [{"activity_key": "live"}, {"activity_key": "both"}], SUBSCRIPTION)
    seed += _insert("subscribehistory", [
        {"date": "2023-12-23 03:29:59", "activity_key": "expired"}, {"date": "2023-12-23 03:30:00", "activity_key": "kept"},
        {"date": old, "activity_key": "both"}, {"date": old, "activity_key": "shared"}, {"date": "2026-12-01 00:00:00", "activity_key": "shared"},
        {"date": old, "activity_key": None}, {"date": None, "activity_key": "undated"}], {"name": "剧{id}"})
    seed += _insert("subscribeactivity", [{"activity_key": key} for key in (
        "live", "both", "expired", "expired", "kept", "shared", "undated", "orphan", "orphan")], ACTIVITY)
    seed += _insert("subscriptionsearchtask", [
        *({"state": state, "updated_at": utc_old, "batch_id": f"batch-{state or 'empty'}"} for state in states),
        {"state": "completed", "updated_at": "2026-11-21T19:30:00.249999+00:00", "batch_id": "edge"},
        {"state": "completed", "updated_at": "2026-11-21T19:30:00.250000+00:00", "batch_id": "edge"},
        {"state": "completed", "updated_at": "2026-11-21T19:30:00.250001+00:00", "batch_id": "edge"}], TASK)
    seed += _insert("subscriptionsearchbatch", [
        *({"state": state, "updated_at": utc_old, "batch_id": f"lonely-{state or 'empty'}"} for state in states),
        *({"state": "completed", "updated_at": utc_old, "batch_id": f"batch-{state or 'empty'}"} for state in states),
        {"state": "completed", "updated_at": utc_old, "batch_id": "edge"},
        {"state": "completed", "updated_at": "2026-11-21T19:30:00.250000+00:00", "batch_id": "recent"}], BATCH)
    status = ["pending", "processing", "completed", "dead", "other"]
    seed += _insert("outboxmessage", [
        *({"status": value, "completed_at": utc_old, "next_retry_at": utc_old} for value in status),
        {"status": "completed", "completed_at": None, "next_retry_at": utc_old},
        {"status": "completed", "completed_at": "2026-11-21T19:30:00.249999+00:00", "next_retry_at": utc_old},
        {"status": "completed", "completed_at": "2026-11-21T19:30:00.250000+00:00", "next_retry_at": utc_old},
        {"status": "dead", "completed_at": utc_old, "next_retry_at": "2026-09-22T19:30:00.249999+00:00"},
        {"status": "dead", "completed_at": utc_old, "next_retry_at": "2026-09-22T19:30:00.250000+00:00"},
        {"status": "dead", "completed_at": None, "next_retry_at": "2026-12-01T00:00:00+00:00"}], OUTBOX)
    seed += _insert("downloadpending", [{"submitted_at": old, "expires_at": old}], {"pending_key": "p{id}", "target_key": "t{id}"})
    return seed


def _seeds() -> dict[str, list[str]]:
    many = [*_insert("message", [{"reg_time": f"2020-01-0{i % 7 + 1}"} for i in range(7)] + [{"reg_time": "2026-12-22"}], {"title": "消息{id}"}),
            *_insert("downloadhistory", [{"date": "2020-01-01"}] * 3, DOWNLOAD), *_insert("downloadfiles", [{"download_hash": f"hash{i % 3 + 1}"} for i in range(5)], FILES),
            *_insert("subscribehistory", [{"date": "2020-01-01", "activity_key": f"k{i}"} for i in range(3)], {"name": "剧{id}"}),
            *_insert("subscribeactivity", [{"activity_key": f"k{i % 5}"} for i in range(10)], ACTIVITY)]
    broken = ["CREATE FUNCTION mp94_refuse() RETURNS trigger LANGUAGE plpgsql AS "
              "'BEGIN IF OLD.id = 3 THEN RAISE EXCEPTION ''refused by test''; END IF; RETURN OLD; END'",
              "CREATE TRIGGER mp94_refuse BEFORE DELETE ON message FOR EACH ROW EXECUTE FUNCTION mp94_refuse()"]
    return {"boundary": _boundary_seed(), "many": many, "broken": [*many, *broken], "empty": []}


def _cleanup_scenarios() -> list[dict[str, Any]]:
    seed, many = "boundary", "many"
    fixed = ["DROP TRIGGER mp94_refuse ON message", "DROP FUNCTION mp94_refuse()"]
    zero = dict.fromkeys(DAYS, 0)
    return [
        {"name": "默认保留天数的边界与保护", "seed": seed},
        {"name": "总开关关闭", "seed": seed, "enabled": False},
        {"name": "全部为零", "seed": seed, "days": zero},
        {"name": "负数按零处理", "seed": seed, "days": dict.fromkeys(DAYS, -30)},
        {"name": "只保留一天仍不动未完成的记录", "seed": seed, "days": dict.fromkeys(DAYS, 1)},
        *({"name": f"只清理 {name}", "seed": seed, "days": {**zero, name: 1}} for name in DAYS),
        {"name": "天数很大但有效", "seed": seed, "days": dict.fromkeys(DAYS, 400000)},
        {"name": "天数超出日期范围", "seed": seed, "days": {**DAYS, "outbox_dead": 4000000}},
        {"name": "天数超出整数范围", "seed": seed, "days": {**DAYS, "message": 99999999999}},
        *({"name": f"每批 {size}", "seed": many, "batch_size": size} for size in (1, 2, 3, 7, 0, -5)),
        {"name": "一张表失败不影响其他表", "seed": "broken", "after": fixed, "batch_size": 1},
        {"name": "空表", "seed": "empty"},
        {"name": "其他当前时刻", "seed": seed, "now": "2027-03-01T00:00:00"},
    ]


def child_cleanup(payload: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    from sqlalchemy import text  # noqa: PLC0415

    from app.application import maintenance  # noqa: PLC0415
    from app.db.maintenance import DatabaseCleanupRepository  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415

    def execute(statements: list[str]) -> None:
        with SessionFactory() as db:
            for statement in statements:
                db.connection().exec_driver_sql(statement.replace("%", "%%"))
            db.commit()

    out, seeds = [], _seeds()
    for scenario in _cleanup_scenarios():
        scenario = {"enabled": True, "days": DAYS, "batch_size": None, "after": [], "now": NOW, **scenario}  # noqa: PLW2901
        execute([f"TRUNCATE {', '.join(TABLES)} RESTART IDENTITY CASCADE", *seeds[scenario["seed"]]])
        config = SimpleNamespace(data_cleanup_enable=scenario["enabled"], **{f"data_cleanup_{name}_days": value for name, value in scenario["days"].items()})
        maintenance.get_chain_runtime_config_snapshot = lambda: config  # type: ignore[assignment]  # noqa: B023
        service = maintenance.DataCleanupService(
            repository=DatabaseCleanupRepository(session_factory=SessionFactory), policy_reader=maintenance.read_cleanup_policy,
            clock=lambda: datetime.fromisoformat(scenario["now"]))  # noqa: B023
        progress: list[Any] = []
        reports: list[str] = []
        maintenance.logger = SimpleNamespace(info=reports.append, error=reports.append)  # type: ignore[assignment]
        try:
            report = service.execute(batch_size=scenario["batch_size"], progress_callback=lambda value, text: progress.append([value, text]))  # noqa: B023
            result: dict[str, Any] = {"report": report}
        except OverflowError:
            result = {"error": "out_of_range"}
        except RuntimeError as error:
            report = json.loads(reports[-1].split("：", 1)[1])
            assert str(error) == "；".join(report["errors"])
            report["errors"] = [item.split(": ", 1)[0] for item in report["errors"]]
            for table in report["tables"].values():
                if "error" in table:
                    table["error"] = "<error>"
            result = {"error": "partial", "report": report}
        with SessionFactory() as db:
            left = {table: list(db.execute(text(f"SELECT id FROM {table} ORDER BY id")).scalars()) for table in TABLES}  # noqa: S608
        execute(scenario["after"])
        out.append({**scenario, **result, "progress": progress, "left": left})
    return {"timezone": transfer.TIMEZONE, "tables": TABLES, "seeds": seeds, "scenarios": out}


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
BASE = "/api/v1/system/database/backups"


def _api_scenarios() -> list[dict[str, Any]]:
    def request(method: str, path: str = "") -> dict[str, Any]:
        return {"method": method, "path": BASE + path}

    old = [_dump(f"202611{day:02}") for day in range(1, 8)]
    return [
        {"name": "创建、校验、列出与删除", "steps": [
            request("GET"), request("POST"), request("GET"), request("POST", "/{created:1}/verify"), request("DELETE", "/{created:1}"),
            request("DELETE", "/{created:1}"), request("POST", "/{created:1}/verify"), request("GET")]},
        {"name": "列表分页", "files": old, "steps": [
            request("GET"), request("GET", "?page=1&count=3"), request("GET", "?page=3&count=3"), request("GET", "?page=9&count=3"),
            request("GET", "?page=2"), request("GET", "?count=2"), request("GET", "?page=0&count=2"), request("GET", "?page=1&count=0"), request("GET", "?page=x")]},
        {"name": "名称与类型", "files": [old[0], "sqlite_20240101_000000.db", "app.env"], "steps": [
            request("POST", f"/{old[0]}/verify"), request("POST", f"/%20{old[0]}%20/verify"), request("POST", "/sqlite_20240101_000000.db/verify"),
            request("POST", "/app.env/verify"), request("POST", f"/{old[1]}/verify"), request("POST", f"/..%2F{old[0]}/verify"), request("POST", f"/{old[0]}%0A/verify"),
            request("DELETE", "/app.env"), request("DELETE", f"/..%2F{old[0]}"), request("DELETE", "/..%5Capp.env"), request("DELETE", f"/{old[1]}"),
            request("DELETE", "/%E5%A4%87%E4%BB%BD"), request("DELETE", "/sqlite_20240101_000000.db"), request("GET"),
            request("PUT", f"/{old[0]}"), request("GET", f"/{old[0]}"), request("GET", f"/{old[0]}/verify")]},
        {"name": "时间无效的文件名使列表失败", "files": ["postgresql_20261322_030000.dump", old[0]], "steps": [
            request("GET"), request("DELETE", "/postgresql_20261322_030000.dump"), request("GET")]},
        {"name": "负数保留策略", "files": old[:1], "policy": {"DB_BACKUP_MAX_COUNT": -1}, "steps": [
            request("GET"), request("POST"), request("POST", f"/{old[0]}/verify"), request("DELETE", f"/{old[0]}")]},
        {"name": "按份数保留", "files": [*old, "app.env"], "policy": {"DB_BACKUP_MAX_COUNT": 3, "DB_BACKUP_RETENTION_DAYS": 0}, "steps": [request("POST"), request("GET")]},
        {"name": "另一个备份正在执行", "busy": True, "steps": [request("POST"), request("GET")]},
    ]


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import re  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import system as system_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.database import configure_database_governance  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415
    from app.startup.composition.database import build_database_governance  # noqa: PLC0415

    configure_runtime_setting_provider(lambda key, *default: getattr(settings, key, *default))
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(app_factory.StarletteHTTPException if hasattr(app_factory, "StarletteHTTPException") else HTTPException,
                              app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(system_endpoint.router, prefix="/api/v1/system")
    app.dependency_overrides[auth_deps.get_current_active_superuser_async] = lambda: SimpleNamespace(id=1, is_superuser=True)
    client = TestClient(app, raise_server_exceptions=False)
    created_name = re.compile(r"moviepilot_v[^_]+_postgresql_2\d{7}_\d{6}(?:_\d+)?\.dump")

    out = []
    for index, scenario in enumerate(_api_scenarios()):
        root = settings.CONFIG_PATH / f"backup-{index}"
        policy = {"DB_BACKUP_MAX_COUNT": 30, "DB_BACKUP_RETENTION_DAYS": 0, **scenario.get("policy", {})}
        settings.DB_BACKUP_PATH = str(root)
        for key, value in policy.items():
            setattr(settings, key, value)
        if scenario.get("files"):
            root.mkdir()
        for name in scenario.get("files", ()):
            (root / name).write_text("old")
        governance = build_database_governance()
        configure_database_governance(governance)
        if scenario.get("busy"):
            governance._backup._create_lock.acquire()  # noqa: SLF001
        created: list[str] = []

        def mask(value: Any) -> Any:
            if isinstance(value, dict):
                masked = {k: mask(v) for k, v in value.items()}
                if str(masked.get("name", "")).startswith("<created"):
                    masked.update(created_at="<time>", size="<size>")
                return masked
            if isinstance(value, list):
                return [mask(v) for v in value]
            return f"<created:{created.index(value) + 1}>" if value in created else value  # noqa: B023

        steps = []
        for step in scenario["steps"]:
            path = re.sub(r"\{created:(\d+)\}", lambda m: created[int(m[1]) - 1], step["path"])  # noqa: B023
            response = client.request(step["method"], path)
            body = response.json()
            if step["method"] == "POST" and path == BASE and response.status_code == 200:
                name = body["data"]["name"]
                assert created_name.fullmatch(name), name
                assert (root / name).stat().st_mode & 0o777 == 0o600
                created.append(name)
            headers = {k: v for k, v in response.headers.items() if k.startswith("x-")}
            left = sorted(mask(p.name) for p in root.iterdir()) if root.is_dir() else None
            steps.append({**step, "status": response.status_code, "headers": headers, "body": mask(body), "left": left})
        out.append({"files": [], "busy": False, **scenario, "policy": policy, "steps": steps})
    return {"scenarios": out}


CHILDREN = {"backup": child_backup, "cleanup": child_cleanup, "api": child_api}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t94")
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

    def write(name: str, items: int, document: dict[str, Any], **extra: Any) -> None:
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items, **extra})  # noqa: SLF001
        transfer._write(output / name, {"meta": meta, **document})  # noqa: SLF001
        print(f"{name}：{items}")

    def database(mode: str) -> dict[str, Any]:
        return site._with_database(args.pg_url, args.pg_prefix, lambda url, extra: transfer._run_child(  # noqa: SLF001
            mode, python_repo, {"db_url": url}, extra))

    backup = transfer._run_child("backup", python_repo)  # noqa: SLF001
    write("backup.json", sum(len(backup[k]) for k in ("names", "available", "tools")) + sum(len(s["steps"]) for s in backup["service"]), backup)
    cleanup = database("cleanup")
    write("cleanup.json", len(cleanup["scenarios"]), cleanup, normalization={"error": "数据库错误文本只保留表名"})
    api = database("api")
    write("api.json", sum(len(s["steps"]) for s in api["scenarios"]), api,
          normalization={"created": "新建备份的文件名换成 <created:N>，时间与大小换成占位符"})
    return 0


if __name__ == "__main__":
    sys.exit(main())
