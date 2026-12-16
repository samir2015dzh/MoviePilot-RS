#!/usr/bin/env python3
"""
从 Python 版导出目录监控契约（工单 #49）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_monitor_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/monitor

输出：

- ``units.json``：常量、默认配置、``SnapshotStore``（``save`` 写入的原文、``load_checked``/``reset`` 与旧类型别名、
  ``compare``、``adjust_interval``）、``MONITOR_RESCAN_DELAYS`` 解析、``watchfiles.DefaultFilter``、整理候选判定、
  蓝光原盘目录折叠与待重试键、目录媒体类型、目录配置解析与存储绑定、系统优化建议与监控模式决策。
- ``dispatcher.json``：真实 ``TransferDispatcher`` 的场景：TTL 去重（替身单调时钟）、整理历史查重闸（替身应答）、
  整理调用（替身 ``TransferChain``，记录 ``FileItem`` 与媒体类型）、蓝光原盘临时文件检查、待重试队列（读取失败、
  重试、上限与放弃告警）。
- ``poller.json``：真实 ``RemotePoller`` + ``SnapshotStore``（内存缓存）的轮询场景：首轮基线、增量对比、部分/全部
  路径失败、读取基线失败、强制全量扫描与连续异常告警；替身 ``StorageChain.snapshot_storage`` 逐次应答。
- ``watcher.json``：真实 ``LocalDirectoryWatcher`` 的事件处理（不启动线程）：在临时目录上展开整体移入的目录、
  延迟重扫、文件稳定性队列与长时间不稳定告警（替身单调时钟），以及 ``_run`` 的退避重启。
- ``monitor.json``：真实 ``Monitor`` 门面：替身监控线程、调度器、消息与挂载探测，驱动启动、健康检查、
  重建、挂载隔离与探测恢复、启动失败退避重试、补偿扫描、远程轮询间隔调整与停止。

每个子任务在独立子进程中运行（``-I`` 隔离，环境变量只保留必需项）；临时目录在输出中替换为 ``<root>``。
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

GENERATOR = "scripts/export_monitor_contract.py"
BASE_PATH = "/usr/bin:/bin"
TIMEZONE = "Asia/Shanghai"
ROOT_MARK = "<root>"

# ---------------------------------------------------------------------------
# 公共
# ---------------------------------------------------------------------------


def _bootstrap(python_repo: str) -> dict[str, Any]:
    """导入 Python 版运行时：站点资源占位与可覆盖的运行期设置。"""
    sys.path.insert(0, python_repo)
    from app.testing.bootstrap import ensure_sites_stub  # noqa: PLC0415

    ensure_sites_stub()
    from app.runtime.config import settings  # noqa: PLC0415
    from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

    values: dict[str, Any] = {}
    configure_runtime_setting_provider(lambda key, *default: values[key] if key in values else getattr(settings, key))
    import logging  # noqa: PLC0415

    logging.disable(logging.CRITICAL)
    return values


class _SystemConfig:
    """系统配置替身：目录与存储取自场景。"""

    def __init__(self) -> None:
        self.directories: Any = None
        self.storages: Any = None

    def get(self, key: Any = None) -> Any:
        from app.schemas.types import SystemConfigKey  # noqa: PLC0415

        if key == SystemConfigKey.Directories:
            return json.loads(json.dumps(self.directories))
        if key == SystemConfigKey.Storages:
            return json.loads(json.dumps(self.storages))
        return None


def _install_system_config() -> _SystemConfig:
    from app.application.configuration import configure_system_config  # noqa: PLC0415

    config = _SystemConfig()
    configure_system_config(config)  # type: ignore[arg-type]
    return config


class _MemoryCache:
    """快照缓存替身（``CacheBackend`` 的 get/set/exists/delete）。"""

    def __init__(self) -> None:
        self.data: dict[str, bytes] = {}

    def get(self, key: str, region: str = "") -> Any:
        return self.data.get(f"{region}:{key}")

    def set(self, key: str, value: bytes, region: str = "") -> None:
        self.data[f"{region}:{key}"] = value

    def exists(self, key: str, region: str = "") -> bool:
        return f"{region}:{key}" in self.data

    def delete(self, key: str, region: str = "") -> None:
        self.data.pop(f"{region}:{key}", None)

    def dump(self) -> dict[str, str]:
        return {key.split(":", 1)[1]: value.decode("utf-8") for key, value in sorted(self.data.items())}


class _Clock:
    def __init__(self, now: float) -> None:
        self.now = now

    def __call__(self) -> float:
        return self.now


def _patch_dedup_clock(dispatcher: Any, clock: _Clock) -> None:
    """把分发器去重缓存（``cachetools.TLRUCache``）的计时器换成替身时钟。"""
    from app.runtime.cache import MemoryBackend, TTLCache  # noqa: PLC0415

    region = f"monitor-contract-{id(dispatcher)}"
    cache = TTLCache(region=region, maxsize=1024, ttl=10)
    cache["__probe__"] = True
    cache.delete("__probe__")
    region_cache = next(value for key, value in MemoryBackend._region_caches.items() if key.endswith(region))
    region_cache._TimedCache__timer._Timer__timer = clock
    dispatcher._cache = cache


def _plain_fileitem(fileitem: Any) -> dict[str, Any]:
    dumped = fileitem.model_dump()
    return {key: dumped[key] for key in ("storage", "path", "type", "name", "basename", "extension", "size",
                                         "modify_time", "fileid")}


def _pending(dispatcher: Any, root: str | None = None) -> list[list[Any]]:
    out = []
    for key, item in dispatcher._pending_retries.items():
        out.append([_rel(key, root), item["storage"], _rel(Path(item["event_path"]).as_posix(), root),
                    item["file_size"], item.get("file_modify_time"), item.get("fileid"), item["attempts"]])
    return out


def _rel(text: Any, root: str | None) -> Any:
    if root is None or not isinstance(text, str):
        return text
    return text.replace(root, ROOT_MARK)


class _Fsproxy:
    """``fsproxy`` 替身：stat、蓝光临时文件检查与目录规模统计按表应答。"""

    def __init__(self) -> None:
        self.stat_table: dict[str, Any] = {}
        self.suffix_table: dict[str, Any] = {}
        self.counts: Any = {"file_count": 0, "dir_count": 0}
        self.calls: list[list[Any]] = []
        self.root: str | None = None

    def stat(self, path: Path) -> dict[str, Any]:
        key = _rel(str(path), self.root)
        self.calls.append(["stat", key])
        value = self.stat_table.get(key, "missing")
        if value == "missing":
            raise FileNotFoundError(f"文件不存在: {key}")
        if value == "error":
            raise OSError("挂载读取超时")
        return {"size": value["size"], "mtime": value["mtime"], "is_dir": value.get("is_dir", False)}

    def has_file_suffix(self, path: Path, extensions: list[str]) -> bool:
        key = _rel(str(path), self.root)
        self.calls.append(["has_file_suffix", key, list(extensions)])
        value = self.suffix_table.get(key, False)
        if value == "error":
            raise OSError("挂载读取超时")
        return bool(value)

    def count_entries(self, path: Path, max_check: int = 10000) -> dict[str, int]:
        self.calls.append(["count_entries", _rel(str(path), self.root), max_check])
        if self.counts == "error":
            raise OSError("统计超时")
        return dict(self.counts)


def _install_fsproxy() -> _Fsproxy:
    from app.adapters.system import fsproxy as fsproxy_module  # noqa: PLC0415
    from app.monitor import dispatcher as dispatcher_module  # noqa: PLC0415

    fake = _Fsproxy()
    dispatcher_module.fsproxy = fake
    fsproxy_module.fsproxy = fake
    return fake


class _History:
    """整理历史查重闸替身：按队列应答（默认放行）。"""

    def __init__(self) -> None:
        self.queue: list[Any] = []
        self.calls: list[list[Any]] = []
        self.root: str | None = None

    def __call__(self, storage: str, src_path: str, file_size: Any = None, file_modify_time: Any = None,
                 fileid: Any = None) -> Any:
        self.calls.append([storage, _rel(src_path, self.root), file_size, file_modify_time, fileid])
        if self.queue:
            return self.queue.pop(0)
        return False


class _Chain:
    """``TransferChain`` 替身：记录 ``do_transfer`` 的文件项与媒体类型，按队列抛出异常。"""

    def __init__(self) -> None:
        self.queue: list[Any] = []
        self.calls: list[dict[str, Any]] = []
        self.root: str | None = None

    def __call__(self) -> _Chain:
        return self

    def do_transfer(self, fileitem: Any, mtype: Any = None, **_: Any) -> Any:
        item = _plain_fileitem(fileitem)
        item["path"] = _rel(item["path"], self.root)
        self.calls.append({"fileitem": item, "mtype": mtype.value if mtype is not None else None})
        outcome = self.queue.pop(0) if self.queue else "ok"
        if outcome != "ok":
            raise RuntimeError(outcome)
        return None


def _install_transfer(dispatcher_module: Any) -> tuple[_History, _Chain]:
    history = _History()
    chain = _Chain()

    def should_skip(cls: Any, storage: str, src_path: str, file_size: Any = None, file_modify_time: Any = None,
                    fileid: Any = None) -> Any:
        return history(storage, src_path, file_size, file_modify_time, fileid)

    dispatcher_module.TransferDispatcher._should_skip_by_history = classmethod(should_skip)
    dispatcher_module.TransferChain = chain
    return history, chain


# ---------------------------------------------------------------------------
# units
# ---------------------------------------------------------------------------

COMPARE_CASES: list[dict[str, Any]] = [
    {"old": {}, "new": {}},
    {"old": {}, "new": {"/a.mkv": {"size": 1, "modify_time": 1.0}, "/b.mkv": {"size": 2}}},
    {"old": {"/a.mkv": {"size": 1, "modify_time": 100}}, "new": {"/a.mkv": {"size": 1, "modify_time": 100.0}}},
    {"old": {"/a.mkv": {"size": 1, "modify_time": 100}}, "new": {"/a.mkv": {"size": 2, "modify_time": 100}}},
    {"old": {"/a.mkv": {"size": 1, "modify_time": 100}}, "new": {"/a.mkv": {"size": 1, "modify_time": 101}}},
    {"old": {"/a.mkv": {"size": 1, "modify_time": 0}}, "new": {"/a.mkv": {"size": 1, "modify_time": 101}}},
    {"old": {"/a.mkv": {"size": 1}}, "new": {"/a.mkv": {"size": 1, "modify_time": 5}}},
    {"old": {"/a.mkv": {"size": 1, "modify_time": None}}, "new": {"/a.mkv": {"size": 1, "modify_time": 5}}},
    {"old": {"/a.mkv": {"size": 1, "fileid": "x"}}, "new": {"/a.mkv": {"size": 1, "fileid": "y"}}},
    {"old": {"/a.mkv": {"size": 1, "fileid": ""}}, "new": {"/a.mkv": {"size": 1, "fileid": "y"}}},
    {"old": {"/a.mkv": {"size": 1}}, "new": {"/a.mkv": {"size": 1, "fileid": "y"}}},
    {"old": {"/a.mkv": 5}, "new": {"/a.mkv": 6}},
    {"old": {"/a.mkv": 5}, "new": {"/a.mkv": {"size": 5, "modify_time": 3}}},
    {"old": {"/a.mkv": {}}, "new": {"/a.mkv": {"size": 0}}},
    {"old": {"/a.mkv": {"size": 1.0}}, "new": {"/a.mkv": {"size": 1}}},
    {"old": {"/a.mkv": {"size": True}}, "new": {"/a.mkv": {"size": 1}}},
    {"old": {"/a.mkv": {"size": "1"}}, "new": {"/a.mkv": {"size": 1}}},
    {"old": {"/a.mkv": {"size": None}}, "new": {"/a.mkv": {}}},
    {"old": {"/x/1.mkv": {"size": 1}, "/x/2.mkv": {"size": 2}, "/x/3.mkv": {"size": 3}},
     "new": {"/x/2.mkv": {"size": 2}, "/x/3.mkv": {"size": 4}, "/x/4.mkv": {"size": 4}, "/x/0.mkv": {"size": 0}}},
]

SAVE_CASES: list[dict[str, Any]] = [
    {"name": "basic", "snapshot": {"/r/a.mkv": {"size": 10, "modify_time": 1700000000.5, "fileid": None,
                                                "type": "file"}}, "file_count": 1},
    {"name": "empty_uses_now", "snapshot": {}, "file_count": 0},
    {"name": "zero_mtime_uses_now", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 0}}, "file_count": 1},
    {"name": "missing_mtime", "snapshot": {"/r/a.mkv": {"size": 1}}, "file_count": 1, "last": 5},
    {"name": "last_greater", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 100}}, "file_count": 1,
     "last": 1700000001},
    {"name": "last_smaller", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 100.25}}, "file_count": 1,
     "last": 3},
    {"name": "last_float_equal", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 100}}, "file_count": 1,
     "last": 100.0},
    {"name": "pinned", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 900}}, "file_count": 1, "last": 5,
     "pinned": 5},
    {"name": "pinned_zero", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": 900}}, "file_count": 7,
     "pinned": 0},
    {"name": "none_mtime_fails", "snapshot": {"/r/a.mkv": {"size": 1, "modify_time": None},
                                              "/r/b.mkv": {"size": 1, "modify_time": 3}}, "file_count": 2},
    {"name": "non_dict_entry_fails", "snapshot": {"/r/a.mkv": 5}, "file_count": 1},
    {"name": "unicode_and_escapes", "snapshot": {"/r/电影/星际穿越 (2014).mkv": {
        "size": 123456789012, "modify_time": 1.5e9, "fileid": "id\"\\\n\t\u0001\u2028", "type": "file"},
        "/r/e\u0301.mkv": {"size": 0, "modify_time": 2.0, "extra": [1, 2.5, None, True, {"k": []}, {}]}},
     "file_count": 2},
    {"name": "float_shapes", "snapshot": {"/r/a": {"size": 1, "modify_time": 1e-7}, "/r/b": {"modify_time": 1e22},
                                          "/r/c": {"modify_time": 123456789.123456789}}, "file_count": 3},
    {"name": "many_entries", "snapshot": {f"/r/{index:02d}.mkv": {"size": index, "modify_time": 1000 + index}
                                          for index in range(12)}, "file_count": 12},
]

LOAD_CASES: list[dict[str, Any]] = [
    {"name": "missing", "entries": {}, "storage": "local"},
    {"name": "present", "entries": {"u115_snapshot": {"text": json.dumps(
        {"version": 2, "timestamp": 5, "file_count": 1, "snapshot": {"/a": {"size": 1}}})}}, "storage": "u115"},
    {"name": "empty_bytes_alias", "entries": {
        "inst_snapshot": {"text": ""},
        "u115_snapshot": {"text": json.dumps({"version": 2, "snapshot": {}})}},
     "aliases": {"inst": "u115"}, "storage": "inst"},
    {"name": "alias_used_when_missing", "entries": {"u115_snapshot": {"text": json.dumps(
        {"version": 1, "timestamp": 3.5, "snapshot": {"/b": {"size": 2}}})}},
     "aliases": {"inst": "u115"}, "storage": "inst"},
    {"name": "own_preferred_over_alias", "entries": {
        "inst_snapshot": {"text": json.dumps({"version": 2, "snapshot": {"/own": {}}})},
        "u115_snapshot": {"text": json.dumps({"version": 2, "snapshot": {"/alias": {}}})}},
     "aliases": {"inst": "u115"}, "storage": "inst"},
    {"name": "alias_not_configured", "entries": {"u115_snapshot": {"text": "{}"}}, "storage": "inst"},
    {"name": "invalid_json", "entries": {"local_snapshot": {"text": "{not json"}}, "storage": "local"},
    {"name": "invalid_utf8", "entries": {"local_snapshot": {"hex": "ff fe 00"}}, "storage": "local"},
    {"name": "json_null", "entries": {"local_snapshot": {"text": "null"}}, "storage": "local"},
    {"name": "json_array", "entries": {"local_snapshot": {"text": "[1, 2]"}}, "storage": "local"},
    {"name": "json_number", "entries": {"local_snapshot": {"text": "12"}}, "storage": "local"},
    {"name": "no_snapshot_key", "entries": {"local_snapshot": {"text": "{\"version\": 2}"}}, "storage": "local"},
    {"name": "snapshot_number", "entries": {"local_snapshot": {"text": "{\"snapshot\": 3}"}}, "storage": "local"},
    {"name": "snapshot_null", "entries": {"local_snapshot": {"text": "{\"snapshot\": null}"}}, "storage": "local"},
    {"name": "unicode", "entries": {"local_snapshot": {"text": json.dumps(
        {"version": 2, "timestamp": 1.25, "file_count": 1, "snapshot": {"/影视/a.mkv": {"size": 3}}},
        ensure_ascii=False, indent=2)}}, "storage": "local"},
]

RESET_CASES: list[dict[str, Any]] = [
    {"name": "none", "entries": [], "storage": "local"},
    {"name": "own", "entries": ["local_snapshot", "u115_snapshot"], "storage": "local"},
    {"name": "with_alias", "entries": ["inst_snapshot", "u115_snapshot", "other_snapshot"],
     "aliases": {"inst": "u115"}, "storage": "inst"},
    {"name": "alias_only", "entries": ["u115_snapshot"], "aliases": {"inst": "u115"}, "storage": "inst"},
]

RESCAN_DELAYS = [None, "", "   ", "30,120,600,1800", "5", " 5 , 10 ,", "1_000,2", "10,,20", "0,5", "-1",
                 "a,1", "1.5", "+7, 08", "\u0661\u0662", "3,2,1", ",,,"]

FILTER_PATHS = [
    "/d/a.mkv", "/d/.git/a.mkv", "/d/x.git/a.mkv", "/d/node_modules", "/d/a.mkv~", "/d/.a.mkv.swp",
    "/d/a.pyc", "/d/a.py", "/d/.#a", "/d/a.#b", "/d/.DS_Store", "/d/x.DS_Store", "/d/flycheck_a.mkv",
    "/d/a_flycheck_b", "/d/__pycache__/x.mkv", "/d/a.___jb_old___", "/d/a.pyc\n", "/d/a.mkv\n",
    "d/a.mkv", "//d//a.mkv", "/", "", "/d/.venv", "/d/.idea/sub/a.mkv", "/d/a.sw", "/d/a.swpx",
]

CANDIDATE_PATHS = [
    "/d/a.mkv", "/d/a.MKV", "/d/a.mkv.part", "/d/a.part", "/d/a.PART", "/d/a.!qb", "/d/a.srt", "/d/a.ass",
    "/d/a.mka", "/d/a.txt", "/d/a", "/d/.mkv", "/d/a.", "/d/a.tar.gz", "/d/x.mkv/b", "/d/STRASSE.ß",
    "/d/a.Straße", "/d/a.mp4", "/d/a.ts",
]

BLURAY_PATHS = [
    "/m/Movie/BDMV/STREAM/00000.m2ts", "/m/Movie/bdmv/stream/00000.m2ts", "/m/Movie/BDMV/STREAM",
    "/m/BDMV/STREAM/x.m2ts", "/BDMV/STREAM/x.m2ts", "/m/a/BDMV/b/BDMV/STREAM/x.m2ts", "/m/a.mkv",
    "/m/xBDMV/STREAM/a.m2ts", "/m/Movie/bdmv/STREAM/a.m2ts", "/m/Movie/BDMVSTREAM/a", "/m/BDMV\\STREAM/a.m2ts",
]


def child_units(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    values = _bootstrap(payload["python_repo"])
    from watchfiles import Change, DefaultFilter  # noqa: PLC0415

    from app.adapters.system.host import SystemUtils  # noqa: PLC0415
    from app.application.directory import DirectoryHelper  # noqa: PLC0415
    from app.application.storage import StorageSnapshot  # noqa: PLC0415
    from app.monitor import dispatcher as dispatcher_module  # noqa: PLC0415
    from app.monitor import recovery as recovery_module  # noqa: PLC0415
    from app.monitor import snapshot as snapshot_module  # noqa: PLC0415
    from app.monitor import syslimits  # noqa: PLC0415
    from app.monitor.monitor import Monitor  # noqa: PLC0415
    from app.monitor.poller import RemotePoller  # noqa: PLC0415
    from app.monitor.watcher import LocalDirectoryWatcher  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    dispatcher_cls = dispatcher_module.TransferDispatcher
    store_cls = snapshot_module.SnapshotStore
    out: dict[str, Any] = {}

    probe = dispatcher_cls()
    from app.runtime.cache import MemoryBackend  # noqa: PLC0415

    probe._cache["__probe__"] = True
    region_cache = next(value for key, value in MemoryBackend._region_caches.items() if key.endswith("monitor"))
    out["constants"] = {
        "snapshot_version": store_cls.VERSION,
        "failure_alert_threshold": RemotePoller.FAILURE_ALERT_THRESHOLD,
        "max_pending_retries": dispatcher_cls.MAX_PENDING_RETRIES,
        "max_retry_attempts": dispatcher_cls.MAX_RETRY_ATTEMPTS,
        "dedup_maxsize": region_cache.maxsize,
        "dedup_ttl": region_cache.ttl,
        "restart_backoff": list(LocalDirectoryWatcher.RESTART_BACKOFF),
        "healthy_uptime": LocalDirectoryWatcher.HEALTHY_UPTIME,
        "stall_timeout": LocalDirectoryWatcher.STALL_TIMEOUT,
        "poll_delay_local_ms": LocalDirectoryWatcher.POLL_DELAY_LOCAL_MS,
        "poll_delay_network_ms": LocalDirectoryWatcher.POLL_DELAY_NETWORK_MS,
        "default_rescan_delays": list(LocalDirectoryWatcher.DEFAULT_RESCAN_DELAYS),
        "max_pending_rescans": LocalDirectoryWatcher.MAX_PENDING_RESCANS,
        "max_rescan_failures": LocalDirectoryWatcher.MAX_RESCAN_FAILURES,
        "file_stability_delay": LocalDirectoryWatcher.FILE_STABILITY_DELAY,
        "file_stability_checks": LocalDirectoryWatcher.FILE_STABILITY_CHECKS,
        "file_stability_warning_seconds": LocalDirectoryWatcher.FILE_STABILITY_WARNING_SECONDS,
        "config_watch": sorted(Monitor.CONFIG_WATCH),
        "watchdog_interval": Monitor.WATCHDOG_INTERVAL,
        "recovery_stable_cycles": Monitor.RECOVERY_STABLE_CYCLES,
        "compensation_margin": Monitor.COMPENSATION_MARGIN,
        "restart_stall_lookback": Monitor.RESTART_STALL_LOOKBACK,
        "max_compensation_files": Monitor.MAX_COMPENSATION_FILES,
        "recovery_timeout": Monitor.RECOVERY_TIMEOUT,
        "mount_probe_timeout": Monitor.MOUNT_PROBE_TIMEOUT,
        "rebuild_key_prefix": Monitor.REBUILD_KEY_PREFIX,
        "probe_key": Monitor.PROBE_KEY,
        "pending_key": Monitor.PENDING_KEY,
        "reload_stop_timeout": Monitor.RELOAD_STOP_TIMEOUT,
        "lifecycle_close_timeout": Monitor.LIFECYCLE_CLOSE_TIMEOUT,
        "probe_kill_grace": recovery_module._PROBE_KILL_GRACE,
        "count_max_check": syslimits.count_directory_entries.__defaults__[0],
        "message_title": "目录监控",
    }
    out["settings_defaults"] = {
        "RMT_MEDIAEXT": list(settings.RMT_MEDIAEXT),
        "RMT_SUBEXT": list(settings.RMT_SUBEXT),
        "RMT_AUDIOEXT": list(settings.RMT_AUDIOEXT),
        "DOWNLOAD_TMPEXT": list(settings.DOWNLOAD_TMPEXT),
        "MONITOR_NETWORK_FAST_MODE": settings.MONITOR_NETWORK_FAST_MODE,
        "MONITOR_POLL_DELAY_NETWORK": settings.MONITOR_POLL_DELAY_NETWORK,
        "MONITOR_RESCAN_DELAYS": settings.MONITOR_RESCAN_DELAYS,
        "all_exts": probe.all_exts,
    }

    out["compare"] = []
    for case in COMPARE_CASES:
        changes = store_cls.compare(case["old"], case["new"])
        out["compare"].append({**case, "added": sorted(changes["added"]), "modified": sorted(changes["modified"])})
    out["adjust_interval"] = [[count, store_cls.adjust_interval(count)]
                              for count in (-1, 0, 1, 99, 100, 101, 499, 500, 999, 1000, 1001, 100000)]

    now = 1700000123.75
    snapshot_module.time = type("FakeTime", (), {"time": staticmethod(lambda: now)})
    out["save"] = []
    for case in SAVE_CASES:
        cache = _MemoryCache()
        store = store_cls(cache=cache)
        kwargs: dict[str, Any] = {}
        if "last" in case:
            kwargs["last_snapshot_time"] = case["last"]
        if "pinned" in case:
            kwargs["snapshot_time"] = case["pinned"]
        ok = store.save("st", json.loads(json.dumps(case["snapshot"])), case["file_count"], **kwargs)
        # 保存文本保留条目的键顺序；契约整体按键排序输出，另附输入的原始文本
        out["save"].append({**case, "now": now, "ok": ok, "stored": cache.dump().get("st_snapshot"),
                            "snapshot_text": json.dumps(case["snapshot"], ensure_ascii=False)})

    out["load"] = []
    for case in LOAD_CASES:
        cache = _MemoryCache()
        for key, raw in case["entries"].items():
            value = raw["text"].encode("utf-8") if "text" in raw else bytes.fromhex(raw["hex"])
            cache.set(key, value, region="snapshots")
        store = store_cls(cache=cache)
        store.configure_storage_aliases(case.get("aliases", {}))
        data, ok = store.load_checked(case["storage"])
        out["load"].append({**case, "data": data, "ok": ok})

    out["reset"] = []
    for case in RESET_CASES:
        cache = _MemoryCache()
        for key in case["entries"]:
            cache.set(key, b"{}", region="snapshots")
        store = store_cls(cache=cache)
        store.configure_storage_aliases(case.get("aliases", {}))
        ok = store.reset(case["storage"])
        out["reset"].append({**case, "ok": ok, "remaining": sorted(cache.dump())})

    out["rescan_delays"] = [[raw, list(LocalDirectoryWatcher._parse_rescan_delays(raw))] for raw in RESCAN_DELAYS]
    watch_filter = DefaultFilter()
    out["default_filter"] = [[path, watch_filter(Change.added, path)] for path in FILTER_PATHS]

    out["candidates"] = []
    for exts, tmpext in ((None, None), ([".mkv", ".MP4", ".straße"], [".PART", ".!qb"]), ([], []),
                         ([".srt"], [".srt"])):
        dispatcher = dispatcher_cls(all_exts=exts)
        values.clear()
        if tmpext is not None:
            values["DOWNLOAD_TMPEXT"] = tmpext
        out["candidates"].append({
            "all_exts": exts, "download_tmpext": tmpext,
            "results": [[path, dispatcher.is_transfer_candidate_path(Path(path))] for path in CANDIDATE_PATHS],
            "tmp": [[path, dispatcher_cls._has_suffix_in(Path(path), values.get("DOWNLOAD_TMPEXT",
                                                                               settings.DOWNLOAD_TMPEXT))]
                    for path in CANDIDATE_PATHS],
        })
    values.clear()

    out["bluray"] = []
    for path in BLURAY_PATHS:
        event_path = Path(path)
        bluray_dir = dispatcher_cls._get_bluray_dir(event_path)
        out["bluray"].append({
            "path": path,
            "is_sub": dispatcher_cls._is_bluray_sub(event_path),
            "dir": bluray_dir.as_posix() if bluray_dir else None,
            "src_file": dispatcher_cls._build_transfer_src_path(event_path, False),
            "src_dir": dispatcher_cls._build_transfer_src_path(event_path, True),
            "key_local": dispatcher_cls._pending_key("local", event_path),
            "key_remote": dispatcher_cls._pending_key("u115", event_path),
        })

    system_config = _install_system_config()
    out["media_type"] = []
    for case in MEDIA_TYPE_CASES:
        system_config.directories = case["directories"]
        system_config.storages = case.get("storages")
        results = []
        for storage, path in case["queries"]:
            mtype = dispatcher_cls._get_monitor_media_type(storage, Path(path))
            results.append([storage, path, mtype.value if mtype else None])
        out["media_type"].append({**case, "results": results})

    out["directories"] = []
    for case in DIRECTORY_CASES:
        system_config.directories = case["directories"]
        system_config.storages = case.get("storages")
        snapshot = StorageSnapshot.capture()
        dirs = [snapshot.bind_directory(item) for item in DirectoryHelper().get_download_dirs()]
        out["directories"].append({**case, "result": [
            {key: getattr(item, key) for key in ("name", "priority", "storage", "download_path", "library_storage",
                                                 "library_path", "monitor_type", "monitor_mode", "media_type")}
            for item in dirs], "aliases": dict(snapshot.legacy_snapshot_aliases),
            "references": dict(snapshot.references)})

    import platform  # noqa: PLC0415

    real_system = platform.system
    out["tips"] = {}
    for system in ("Linux", "Darwin", "Windows", "FreeBSD"):
        platform.system = lambda system=system: system
        out["tips"][system] = syslimits.get_system_optimization_tips()
    platform.system = real_system

    fake = _install_fsproxy()
    out["decide"] = []
    for case in DECIDE_CASES:
        values.clear()
        values["MONITOR_NETWORK_FAST_MODE"] = case["fast_mode"]
        SystemUtils.is_network_filesystem = staticmethod(lambda directory, network=case["network"]: network)
        syslimits.check_system_limits = lambda limits=case["limits"]: json.loads(json.dumps(limits))
        fake.counts = case["counts"]
        fake.calls = []
        use_polling, reason, limits, file_count = syslimits.decide_monitor_mode(Path("/watch"), case["mode"])
        out["decide"].append({**case, "result": [use_polling, reason, limits, file_count],
                              "counted": bool(fake.calls)})
    values.clear()
    return out


MEDIA_TYPE_CASES: list[dict[str, Any]] = [
    {"name": "nested_deepest_wins", "directories": [
        {"name": "a", "download_path": "/d", "monitor_type": "monitor", "media_type": "电影", "library_path": "/l"},
        {"name": "b", "download_path": "/d/tv", "monitor_type": "monitor", "media_type": "电视剧",
         "library_path": "/l2"},
        {"name": "c", "download_path": "/d/tv/x", "monitor_type": "downloader", "media_type": "电影",
         "library_path": "/l3"},
        {"name": "d", "download_path": "/e", "monitor_type": "monitor", "media_type": "", "library_path": "/l4"},
        {"name": "e", "download_path": "/f", "monitor_type": "monitor", "media_type": "动漫", "library_path": "/l5"},
        {"name": "g", "download_path": "/g/", "monitor_type": "monitor", "media_type": "电视剧", "library_path": "/l"},
    ], "queries": [["local", "/d/a.mkv"], ["local", "/d/tv/a.mkv"], ["local", "/d/tv/x/a.mkv"],
                   ["local", "/dx/a.mkv"], ["local", "/e/a.mkv"], ["local", "/f/a.mkv"], ["u115", "/d/a.mkv"],
                   ["local", "/d"], ["local", "/g/a.mkv"], ["local", "/g"], ["local", "/d/../tv/a.mkv"]]},
    {"name": "tie_first_wins", "directories": [
        {"name": "a", "download_path": "/d", "monitor_type": "monitor", "media_type": "电影", "priority": 2},
        {"name": "b", "download_path": "/d/", "monitor_type": "monitor", "media_type": "电视剧", "priority": 1},
    ], "queries": [["local", "/d/a.mkv"]]},
    {"name": "storage_references", "storages": [
        {"type": "u115", "name": "115 网盘", "config": {}},
        {"type": "u115", "name": "115 备用", "id": "u115-2", "config": {}},
        {"type": "alist", "name": "OpenList", "id": "alist-main", "config": {}},
    ], "directories": [
        {"name": "a", "storage": "u115", "download_path": "/p", "monitor_type": "monitor", "media_type": "电影"},
        {"name": "b", "storage": "u115-2", "download_path": "/q", "monitor_type": "monitor", "media_type": "电视剧"},
        {"name": "c", "storage": "alist", "download_path": "/r", "monitor_type": "monitor", "media_type": "电视剧"},
        {"name": "d", "download_path": "/s", "monitor_type": "monitor", "media_type": "电影"},
    ], "queries": [["u115", "/p/a.mkv"], ["u115-2", "/q/a.mkv"], ["u115-2", "/p/a.mkv"], ["alist", "/r/a.mkv"],
                   ["alist-main", "/r/a.mkv"], ["local", "/s/a.mkv"], ["", "/s/a.mkv"]]},
    {"name": "empty", "directories": None, "queries": [["local", "/d/a.mkv"]]},
]

DIRECTORY_CASES: list[dict[str, Any]] = [
    {"name": "priority_and_filtering", "directories": [
        {"name": "c", "priority": 3, "download_path": "/c", "monitor_type": "monitor", "library_path": "/lc"},
        {"name": "a", "priority": 1, "download_path": "/a", "monitor_type": "monitor", "monitor_mode": "compatibility",
         "library_path": "/la", "media_type": "电影"},
        {"name": "none", "priority": 0, "download_path": "", "monitor_type": "monitor"},
        {"name": "nul", "download_path": None},
        {"name": "b", "download_path": "/b", "monitor_type": "downloader", "monitor_mode": None},
        {"name": "a2", "priority": 1, "download_path": "/a2", "storage": "local", "library_storage": "local"},
    ]},
    {"name": "bind_storage_ids", "storages": [
        {"type": "u115", "name": "115 网盘", "config": {}},
        {"type": "alist", "name": "OpenList", "id": "alist-main", "config": {}},
    ], "directories": [
        {"name": "a", "storage": "u115", "download_path": "/p", "library_storage": "alist", "library_path": "/m",
         "monitor_type": "monitor"},
        {"name": "b", "storage": "alist-main", "download_path": "/q", "library_storage": "unknown",
         "monitor_type": "monitor"},
        {"name": "c", "storage": "", "download_path": "/r", "library_storage": None},
    ]},
    {"name": "empty", "directories": []},
]

DECIDE_CASES: list[dict[str, Any]] = [
    {"name": "compat", "mode": "compatibility", "network": True, "fast_mode": True,
     "limits": {"max_user_watches": 10, "max_user_instances": 1, "warnings": []}, "counts": {"file_count": 1,
                                                                                         "dir_count": 1}},
    {"name": "network", "mode": "fast", "network": True, "fast_mode": False,
     "limits": {"max_user_watches": 10, "max_user_instances": 1, "warnings": []}, "counts": {"file_count": 1,
                                                                                         "dir_count": 1}},
    {"name": "network_fast", "mode": "fast", "network": True, "fast_mode": True,
     "limits": {"max_user_watches": 8192, "max_user_instances": 128, "warnings": []},
     "counts": {"file_count": 30, "dir_count": 4}},
    {"name": "near_limit", "mode": "fast", "network": False, "fast_mode": False,
     "limits": {"max_user_watches": 100, "max_user_instances": 128, "warnings": ["w"]},
     "counts": {"file_count": 500, "dir_count": 81}},
    {"name": "at_limit_ratio", "mode": "fast", "network": False, "fast_mode": False,
     "limits": {"max_user_watches": 100, "max_user_instances": 128, "warnings": []},
     "counts": {"file_count": 500, "dir_count": 80}},
    {"name": "unknown_mode", "mode": "whatever", "network": False, "fast_mode": False,
     "limits": {"max_user_watches": 0, "max_user_instances": 0, "warnings": []},
     "counts": {"file_count": 9, "dir_count": 900}},
    {"name": "count_error", "mode": "fast", "network": False, "fast_mode": False,
     "limits": {"max_user_watches": 8192, "max_user_instances": 0, "warnings": []}, "counts": "error"},
]

# ---------------------------------------------------------------------------
# dispatcher
# ---------------------------------------------------------------------------

DISPATCH_DIRS = [
    {"name": "movies", "download_path": "/dl/movies", "monitor_type": "monitor", "media_type": "电影",
     "library_path": "/lib"},
    {"name": "tv", "download_path": "/dl/tv", "monitor_type": "monitor", "media_type": "电视剧",
     "library_path": "/lib"},
    {"name": "remote", "storage": "u115", "download_path": "/r", "monitor_type": "monitor", "media_type": "电视剧",
     "library_path": "/lib"},
]


def _handle(storage: str, path: str, size: Any = 1, mtime: Any = None, fileid: Any = None) -> dict[str, Any]:
    return {"op": "handle", "storage": storage, "path": path, "size": size, "mtime": mtime, "fileid": fileid}


DISPATCH_SCENARIOS: list[dict[str, Any]] = [
    {"name": "basic_and_dedup", "steps": [
        _handle("local", "/dl/movies/A (2020)/A.mkv", 100, 1700000000.5),
        _handle("local", "/dl/movies/A (2020)/A.mkv", 100, 1700000000.5),
        _handle("u115", "/dl/movies/A (2020)/A.mkv", 100, 1700000000.5, "fid-1"),
        {"op": "advance", "seconds": 9.5},
        _handle("local", "/dl/movies/A (2020)/A.mkv", 100),
        {"op": "advance", "seconds": 0.5},
        _handle("local", "/dl/movies/A (2020)/A.mkv", 100),
        _handle("local", "/dl/tv/S01/E01.MKV", None),
        _handle("local", "/elsewhere/x.srt", 0, 0.0),
        _handle("u115", "/r/show/E02.mkv", 5, 1.25, ""),
        _handle("local", "/dl/movies/a.part", 1),
        _handle("local", "/dl/movies/a.mkv.PART", 1),
        _handle("local", "/dl/movies/readme.txt", 1),
        _handle("local", "/dl/movies/noext", 1),
    ]},
    {"name": "history_gate", "steps": [
        {"op": "script", "history": [True, None, False, None, True]},
        _handle("local", "/dl/movies/a.mkv", 1, 2.0, None),
        _handle("local", "/dl/movies/b.mkv", 2, 3.0, "x"),
        _handle("local", "/dl/movies/b.mkv", 2, 3.0, "x"),
        {"op": "advance", "seconds": 10},
        _handle("local", "/dl/movies/b.mkv", 2, 3.0, "x"),
        {"op": "advance", "seconds": 10},
        {"op": "retry"},
        {"op": "advance", "seconds": 10},
        {"op": "retry"},
        {"op": "retry"},
    ]},
    {"name": "transfer_error_registers_retry", "steps": [
        {"op": "script", "transfer": ["数据库连接中断", "ok"]},
        _handle("local", "/dl/tv/E01.mkv", 7, 9.0),
        _handle("local", "/dl/tv/E01.mkv", 7, 9.0),
        {"op": "retry"},
        {"op": "retry"},
    ]},
    {"name": "bluray", "steps": [
        {"op": "script", "suffix": {"/dl/movies/Disc": True, "/dl/movies/Err": "error"}},
        _handle("local", "/dl/movies/Disc/BDMV/STREAM/00001.m2ts", 10, 5.0),
        _handle("local", "/dl/movies/Disc/BDMV/STREAM/00002.m2ts", 10, 5.0),
        _handle("local", "/dl/movies/Err/BDMV/STREAM/00001.m2ts", 10, 5.0),
        {"op": "script", "suffix": {}},
        _handle("local", "/dl/movies/Disc/BDMV/STREAM/00003.m2ts", 10, 5.0),
        _handle("local", "/dl/movies/Disc/BDMV/STREAM/00004.m2ts", 10, 5.0),
        _handle("u115", "/r/Disc/BDMV/STREAM/00001.m2ts", 3, 4.0, "f"),
        _handle("local", "/BDMV/STREAM/00001.m2ts", 1),
        _handle("local", "/dl/movies/Disc/BDMV/STREAM/x.part", 1),
        {"op": "retry"},
    ]},
    {"name": "unreadable_and_retry", "steps": [
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/gone.mkv"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/flaky.mkv"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/ok.mkv"},
        {"op": "unreadable", "storage": "u115", "path": "/r/remote.mkv"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/notes.txt"},
        {"op": "script", "stat": {"/dl/tv/flaky.mkv": "error", "/dl/tv/ok.mkv": {"size": 42, "mtime": 1.5}}},
        {"op": "retry"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/flaky.mkv"},
        {"op": "script", "stat": {"/dl/tv/flaky.mkv": {"size": 1, "mtime": 2.0}}},
        {"op": "retry"},
        {"op": "clear"},
        {"op": "retry"},
    ]},
    {"name": "retry_limit_abandons", "steps": [
        {"op": "unreadable_many", "storage": "local", "path": "/dl/tv/stuck.mkv", "count": 59},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/stuck.mkv"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/stuck.mkv"},
        {"op": "script", "suffix": {"/dl/movies/D": True}},
        {"op": "handle_many", "storage": "local", "path": "/dl/movies/D/BDMV/STREAM/0.m2ts", "count": 70},
    ]},
    {"name": "queue_full", "steps": [
        {"op": "unreadable_range", "storage": "local", "prefix": "/dl/tv/f", "count": 1000},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/overflow.mkv"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/f0.mkv"},
        {"op": "clear"},
        {"op": "unreadable", "storage": "local", "path": "/dl/tv/overflow.mkv"},
    ]},
    {"name": "dedup_lru_eviction", "steps": [
        {"op": "handle_range", "storage": "local", "prefix": "/dl/tv/e", "count": 1030},
        {"op": "advance", "seconds": 1},
        _handle("local", "/dl/tv/e0.mkv", 1),
        _handle("local", "/dl/tv/e10.mkv", 1),
        _handle("local", "/dl/tv/e1029.mkv", 1),
    ]},
    {"name": "settings_change", "settings": {"DOWNLOAD_TMPEXT": [".mkv"], "RMT_MEDIAEXT": [".avi"],
                                             "RMT_SUBEXT": [], "RMT_AUDIOEXT": [".flac"]}, "steps": [
        _handle("local", "/dl/movies/a.mkv", 1),
        _handle("local", "/dl/movies/a.AVI", 1),
        _handle("local", "/dl/movies/a.flac", 1),
        _handle("local", "/dl/movies/a.srt", 1),
    ]},
]


def child_dispatcher(payload: dict[str, Any]) -> Any:  # noqa: C901
    values = _bootstrap(payload["python_repo"])
    from app.monitor import dispatcher as dispatcher_module  # noqa: PLC0415

    system_config = _install_system_config()
    system_config.directories = DISPATCH_DIRS
    history, chain = _install_transfer(dispatcher_module)
    fake = _install_fsproxy()
    results = []
    for scenario in DISPATCH_SCENARIOS:
        values.clear()
        values.update(scenario.get("settings", {}))
        history.queue, history.calls = [], []
        chain.queue, chain.calls = [], []
        fake.stat_table, fake.suffix_table, fake.calls = {}, {}, []
        abandoned: list[list[Any]] = []
        dispatcher = dispatcher_module.TransferDispatcher(
            retry_abandoned_callback=lambda storage, path, reason: abandoned.append(
                [storage, Path(path).as_posix(), reason]))
        clock = _Clock(5000.0)
        _patch_dedup_clock(dispatcher, clock)
        steps = []
        for step in scenario["steps"]:
            history.calls, chain.calls, fake.calls = [], [], []
            abandoned.clear()
            result: Any = None
            op = step["op"]
            if op == "handle":
                result = dispatcher.handle_file(step["storage"], Path(step["path"]), file_size=step["size"],
                                                file_modify_time=step["mtime"], fileid=step["fileid"])
            elif op == "handle_many":
                result = [dispatcher.handle_file(step["storage"], Path(step["path"]), file_size=1)
                          for _ in range(step["count"])].count(True)
            elif op == "handle_range":
                result = [dispatcher.handle_file(step["storage"], Path(f"{step['prefix']}{index}.mkv"), file_size=1)
                          for index in range(step["count"])].count(True)
            elif op == "unreadable":
                dispatcher.register_unreadable(step["storage"], Path(step["path"]))
            elif op == "unreadable_many":
                for _ in range(step["count"]):
                    dispatcher.register_unreadable(step["storage"], Path(step["path"]))
            elif op == "unreadable_range":
                for index in range(step["count"]):
                    dispatcher.register_unreadable(step["storage"], Path(f"{step['prefix']}{index}.mkv"))
            elif op == "retry":
                dispatcher.retry_pending()
            elif op == "clear":
                dispatcher.clear_pending()
            elif op == "advance":
                clock.now += step["seconds"]
            elif op == "script":
                if "history" in step:
                    history.queue = list(step["history"])
                if "transfer" in step:
                    chain.queue = list(step["transfer"])
                if "suffix" in step:
                    fake.suffix_table = dict(step["suffix"])
                if "stat" in step:
                    fake.stat_table = dict(step["stat"])
            pending = _pending(dispatcher)
            steps.append({"result": result, "history": list(history.calls), "transfers": list(chain.calls),
                          "fs": list(fake.calls), "abandoned": list(abandoned),
                          "pending_count": len(pending), "pending": pending if len(pending) <= 20 else None})
        results.append({**scenario, "results": steps})
    values.clear()
    return {"directories": DISPATCH_DIRS, "scenarios": results}


# ---------------------------------------------------------------------------
# poller
# ---------------------------------------------------------------------------


def _snap(*entries: tuple[str, int, float]) -> dict[str, Any]:
    return {path: {"size": size, "modify_time": mtime, "fileid": None, "type": "file"}
            for path, size, mtime in entries}


POLL_SCENARIOS: list[dict[str, Any]] = [
    {"name": "baseline_then_changes", "storage": "u115", "steps": [
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [
            _snap(("/r/a/1.mkv", 1, 100), ("/r/a/x.txt", 1, 100)), _snap(("/r/b/2.mkv", 2, 200))]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [
            _snap(("/r/a/1.mkv", 1, 100), ("/r/a/x.txt", 2, 100), ("/r/a/3.mkv", 3, 300)),
            _snap(("/r/b/2.mkv", 5, 250), ("/r/b/4.srt", 4, 150))]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [
            _snap(("/r/a/1.mkv", 1, 100), ("/r/a/3.mkv", 3, 300)), _snap(("/r/b/2.mkv", 5, 250))]},
    ]},
    {"name": "first_snapshot_partial_failure", "storage": "u115", "steps": [
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [_snap(("/r/a/1.mkv", 1, 100)), None]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": ["raise:网络超时", None]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [None, None]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [_snap(("/r/a/1.mkv", 1, 100)),
                                                              _snap(("/r/b/2.mkv", 2, 50))]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [
            _snap(("/r/a/1.mkv", 1, 100), ("/r/a/5.mkv", 5, 500)), None]},
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [
            _snap(("/r/a/1.mkv", 1, 100), ("/r/a/5.mkv", 5, 500)), _snap(("/r/b/2.mkv", 2, 50),
                                                                         ("/r/b/6.mkv", 6, 120))]},
    ]},
    {"name": "load_failure_and_alerts", "storage": "alist", "steps": [
        {"op": "seed", "raw": "{broken"},
        {"op": "poll", "paths": ["/m"], "answers": []},
        {"op": "poll", "paths": ["/m"], "answers": []},
        {"op": "poll", "paths": ["/m"], "answers": []},
        {"op": "poll", "paths": ["/m"], "answers": []},
        {"op": "seed", "raw": json.dumps({"version": 1, "timestamp": 77, "file_count": 1,
                                          "snapshot": {"/m/old.mkv": {"size": 1, "modify_time": 1}}})},
        {"op": "poll", "paths": ["/m"], "answers": [_snap(("/m/old.mkv", 1, 1), ("/m/new.mkv", 9, 80))]},
        {"op": "poll", "paths": ["/m"], "answers": [_snap(("/m/old.mkv", 1, 1), ("/m/new.mkv", 9, 80))]},
        {"op": "poll", "paths": [], "answers": []},
    ]},
    {"name": "force_full_scan", "storage": "u115", "steps": [
        {"op": "poll", "paths": ["/r/a", "/r/b"], "answers": [_snap(("/r/a/1.mkv", 1, 100)),
                                                              _snap(("/r/b/2.mkv", 2, 200))]},
        {"op": "force", "path": "/r/a", "answers": [_snap(("/r/a/1.mkv", 1, 100), ("/r/a/7.mkv", 7, 999),
                                                          ("/r/a/n.nfo", 1, 1))]},
        {"op": "force", "path": "/r/b", "answers": [None]},
        {"op": "force", "path": "/r/b", "answers": ["raise:boom"]},
        {"op": "force", "path": "/r/c", "answers": [{}]},
        {"op": "seed", "raw": "[]"},
        {"op": "force", "path": "/r/a", "answers": [_snap(("/r/a/1.mkv", 1, 100))]},
    ]},
    {"name": "save_failure", "storage": "u115", "steps": [
        {"op": "poll", "paths": ["/r"], "answers": [{"/r/a.mkv": {"size": 1, "modify_time": None}}]},
        {"op": "poll", "paths": ["/r"], "answers": [{"/r/a.mkv": {"size": 1, "modify_time": None}}]},
        {"op": "poll", "paths": ["/r"], "answers": [{"/r/a.mkv": {"size": 1, "modify_time": None}}]},
        {"op": "poll", "paths": ["/r"], "answers": [_snap(("/r/a.mkv", 1, 3))]},
    ]},
]


class _StorageChain:
    """``StorageChain`` 替身：``snapshot_storage`` 按队列应答并记录参数。"""

    def __init__(self) -> None:
        self.answers: list[Any] = []
        self.calls: list[list[Any]] = []

    def __call__(self) -> _StorageChain:
        return self

    def snapshot_storage(self, storage: str, path: Path, last_snapshot_time: Any = None, max_depth: int = 5,
                         previous_snapshot: Any = None) -> Any:
        self.calls.append([storage, Path(path).as_posix(), last_snapshot_time,
                           None if previous_snapshot is None else sorted(previous_snapshot)])
        answer = self.answers.pop(0)
        if isinstance(answer, str) and answer.startswith("raise:"):
            raise RuntimeError(answer[len("raise:"):])
        return json.loads(json.dumps(answer))


def child_poller(payload: dict[str, Any]) -> Any:
    values = _bootstrap(payload["python_repo"])
    from app.monitor import dispatcher as dispatcher_module  # noqa: PLC0415
    from app.monitor import poller as poller_module  # noqa: PLC0415
    from app.monitor import snapshot as snapshot_module  # noqa: PLC0415

    now = 1700000999.5
    snapshot_module.time = type("FakeTime", (), {"time": staticmethod(lambda: now)})
    system_config = _install_system_config()
    system_config.directories = []
    history, chain = _install_transfer(dispatcher_module)
    _install_fsproxy()
    storage_chain = _StorageChain()
    poller_module.StorageChain = storage_chain
    results = []
    for scenario in POLL_SCENARIOS:
        values.clear()
        cache = _MemoryCache()
        store = snapshot_module.SnapshotStore(cache=cache)
        dispatcher = dispatcher_module.TransferDispatcher()
        clock = _Clock(100.0)
        _patch_dedup_clock(dispatcher, clock)
        alerts: list[list[str]] = []
        poller = poller_module.RemotePoller(store, dispatcher, alert_cb=lambda s, m: alerts.append([s, m]))
        storage = scenario["storage"]
        steps = []
        for step in scenario["steps"]:
            alerts.clear()
            chain.calls, history.calls, storage_chain.calls = [], [], []
            storage_chain.answers = list(step.get("answers", []))
            result: Any = None
            if step["op"] == "seed":
                cache.set(f"{storage}_snapshot", step["raw"].encode("utf-8"), region="snapshots")
            elif step["op"] == "poll":
                result = poller.poll(storage, [Path(path) for path in step["paths"]])
            elif step["op"] == "force":
                result = poller.force_full_scan(storage, Path(step["path"]))
            clock.now += 60
            transfers = sorted(chain.calls, key=lambda item: item["fileitem"]["path"])
            # 快照条目顺序决定保存文本；契约整体按键排序输出，另附应答的原始文本
            steps.append({"result": result, "snapshots": storage_chain.calls, "transfers": transfers,
                          "alerts": list(alerts), "stored": cache.dump().get(f"{storage}_snapshot"),
                          "failures": poller._failure_counts.get(storage, 0),
                          "answers_text": json.dumps(step.get("answers", []), ensure_ascii=False)})
        results.append({**scenario, "now": now, "results": steps})
    return {"scenarios": results}


# ---------------------------------------------------------------------------
# watcher
# ---------------------------------------------------------------------------

WATCH_SCENARIOS: list[dict[str, Any]] = [
    {"name": "direct_dispatch", "threaded": False, "steps": [
        {"op": "write", "path": "a.mkv", "size": 10},
        {"op": "mkdir", "path": "sub"},
        {"op": "write", "path": "b.part", "size": 3},
        {"op": "write", "path": "z.txt", "size": 4},
        {"op": "changes", "changes": [[1, "a.mkv"], [2, "z.txt"], [3, "gone.mkv"], [1, "sub"], [1, "b.part"],
                                      [1, "missing.mkv"]]},
    ]},
    {"name": "expand_directories", "threaded": False, "steps": [
        {"op": "write", "path": "Show/S01/E01.mkv", "size": 5},
        {"op": "write", "path": "Show/S01/E02.mkv", "size": 6},
        {"op": "write", "path": "Show/.git/obj", "size": 1},
        {"op": "write", "path": "Show/x.mkv~", "size": 1},
        {"op": "write", "path": "Show/S01/sub/E03.srt", "size": 7},
        {"op": "write", "path": "Other/o.mkv", "size": 1},
        {"op": "changes", "changes": [[1, "Show"], [1, "Show/S01"], [1, "Other"], [2, "Show"]]},
        {"op": "write", "path": "Show/S01/late.mkv", "size": 8},
        {"op": "advance", "seconds": 29},
        {"op": "rescan"},
        {"op": "advance", "seconds": 1},
        {"op": "rescan"},
        {"op": "remove", "path": "Other"},
        {"op": "write", "path": "Show/S02/new.mkv", "size": 2},
        {"op": "advance", "seconds": 120},
        {"op": "rescan"},
        {"op": "settings", "MONITOR_RESCAN_DELAYS": "5"},
        {"op": "advance", "seconds": 600},
        {"op": "rescan"},
    ]},
    {"name": "rescan_dedupe_and_limits", "threaded": False, "settings": {"MONITOR_RESCAN_DELAYS": "10,20"},
     "steps": [
         {"op": "mkdir", "path": "A/B"},
         {"op": "changes", "changes": [[1, "A/B"]]},
         {"op": "changes", "changes": [[1, "A/B"]]},
         {"op": "changes", "changes": [[1, "A"]]},
         {"op": "mkdir_many", "prefix": "M", "count": 101},
         {"op": "changes_many", "prefix": "M", "count": 101},
         {"op": "advance", "seconds": 10},
         {"op": "rescan"},
     ]},
    {"name": "stability", "threaded": True, "steps": [
        {"op": "write", "path": "dl/a.mkv", "size": 10, "mtime_ns": 1000000000000000000},
        {"op": "write", "path": "dl/b.mkv", "size": 10, "mtime_ns": 1000000000000000000},
        {"op": "changes", "changes": [[1, "dl/a.mkv"], [1, "dl/b.mkv"]]},
        {"op": "changes", "changes": [[2, "dl/a.mkv"]]},
        {"op": "advance", "seconds": 0.5},
        {"op": "stability"},
        {"op": "advance", "seconds": 0.5},
        {"op": "stability"},
        {"op": "write", "path": "dl/b.mkv", "size": 11, "mtime_ns": 1000000000000000000},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "write", "path": "dl/c.mkv", "size": 1, "mtime_ns": 1000000000000000000},
        {"op": "changes", "changes": [[2, "dl/c.mkv"]]},
        {"op": "changes", "changes": [[1, "dl/c.mkv"]]},
        {"op": "remove", "path": "dl/c.mkv"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "write", "path": "dl/d.mkv", "size": 1, "mtime_ns": 1000000000000000000},
        {"op": "changes", "changes": [[1, "dl/d.mkv"]]},
        {"op": "remove", "path": "dl/d.mkv"},
        {"op": "mkdir", "path": "dl/d.mkv"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
    ]},
    {"name": "unstable_warning", "threaded": True, "steps": [
        {"op": "write", "path": "grow.mkv", "size": 1, "mtime_ns": 1000000000000000000},
        {"op": "changes", "changes": [[1, "grow.mkv"]]},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "write", "path": "grow.mkv", "size": 2, "mtime_ns": 1000000000000000000},
        {"op": "advance", "seconds": 1799},
        {"op": "stability"},
        {"op": "write", "path": "grow.mkv", "size": 3, "mtime_ns": 1000000000000000000},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "write", "path": "grow.mkv", "size": 4, "mtime_ns": 1000000001000000000},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "write", "path": "tmp.mkv", "size": 1, "mtime_ns": 1000000000000000000},
        {"op": "changes", "changes": [[1, "tmp.mkv"]]},
        {"op": "settings", "DOWNLOAD_TMPEXT": [".MKV"]},
        {"op": "advance", "seconds": 1},
        {"op": "stability"},
        {"op": "changes", "changes": [[1, "tmp.mkv"]]},
    ]},
]

RUN_SCENARIOS: list[dict[str, Any]] = [
    {"name": "fast_falls_back_then_backoff", "force_polling": None,
     "runs": [[0, "inotify 失败"], [10, "轮询失败"], [10, "轮询失败"], [70, "又失败"], [1, "失败"], [1, "失败"],
              [1, "失败"], [1, "失败"], [1, "失败"], [1, "失败"], [5, None]]},
    {"name": "polling_stop_during_wait", "force_polling": True, "stop_on_wait": 2,
     "runs": [[0, "a"], [0, "b"], [0, "c"]]},
    {"name": "force_false_falls_back", "force_polling": False, "runs": [[0, "x"], [0, None]]},
    {"name": "stop_while_running", "force_polling": True, "stop_in_run": 1, "runs": [[0, "a"], [3, "b"]]},
]


def _tree(root: Path) -> list[list[Any]]:
    out = []
    for path in sorted(root.rglob("*")):
        out.append([path.relative_to(root).as_posix(), "dir" if path.is_dir() else path.stat().st_size])
    return out


def child_watcher(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    values = _bootstrap(payload["python_repo"])
    from watchfiles import Change  # noqa: PLC0415

    from app.monitor import watcher as watcher_module  # noqa: PLC0415

    clock = _Clock(1000.0)
    wall = _Clock(1700000000.0)
    watcher_module.time = type("FakeTime", (), {"monotonic": staticmethod(clock), "time": staticmethod(wall)})
    results = []
    for scenario in WATCH_SCENARIOS:
        values.clear()
        values.update(scenario.get("settings", {}))
        clock.now = 1000.0
        tmp = tempfile.mkdtemp(prefix="mpmon-")
        root = os.path.realpath(tmp)
        events: list[list[Any]] = []

        class Callback:
            def event_handler(self, event: Any, text: str, event_path: str, file_size: Any) -> None:
                events.append(["handler", event.change_type.value, _rel(event.src_path, root), event.is_directory,
                               text, _rel(event_path, root), file_size])

            def event_unreadable(self, event_path: Path) -> None:
                events.append(["unreadable", _rel(Path(event_path).as_posix(), root)])

            def event_unstable(self, event_path: Path) -> None:
                events.append(["unstable", _rel(Path(event_path).as_posix(), root)])

            def event_stable(self, event_path: Path) -> None:
                events.append(["stable", _rel(Path(event_path).as_posix(), root)])

        watcher = watcher_module.LocalDirectoryWatcher(Path(root), Callback())
        if scenario["threaded"]:
            watcher.is_alive = lambda: True
        steps = []
        try:
            for step in scenario["steps"]:
                events.clear()
                op = step["op"]
                target = Path(root) / step["path"] if "path" in step else None
                if op == "write":
                    assert target is not None
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(b"x" * step["size"])
                    if "mtime_ns" in step:
                        os.utime(target, ns=(step["mtime_ns"], step["mtime_ns"]))
                elif op == "mkdir":
                    assert target is not None
                    target.mkdir(parents=True, exist_ok=True)
                elif op == "mkdir_many":
                    for index in range(step["count"]):
                        (Path(root) / f"{step['prefix']}{index:03d}").mkdir()
                elif op == "remove":
                    assert target is not None
                    if target.is_dir():
                        shutil.rmtree(target)
                    else:
                        target.unlink()
                elif op == "changes":
                    watcher._handle_changes({(Change(kind), f"{root}/{rel}") for kind, rel in step["changes"]})
                elif op == "changes_many":
                    watcher._handle_changes({(Change.added, f"{root}/{step['prefix']}{index:03d}")
                                             for index in range(step["count"])})
                elif op == "advance":
                    clock.now += step["seconds"]
                elif op == "rescan":
                    watcher._process_pending_rescans()
                elif op == "stability":
                    watcher._process_pending_stability()
                elif op == "settings":
                    values.update({key: value for key, value in step.items() if key != "op"})
                # 重扫队列的登记顺序取决于 watchfiles 变更集合（set）的迭代顺序，随哈希种子变化；
                # 契约按路径排序，只比较队列内容
                rescans = sorted([_rel(item["path"].as_posix(), root), item["round"], item["due"], item["failures"],
                                  len(item["seen"])] for item in watcher._pending_rescans)
                stability = [[_rel(item["path"].as_posix(), root), item["change_type"].value, item["stable_checks"],
                              item["due"], item["warning_sent"]] for item in watcher._pending_stability.values()]
                steps.append({"events": list(events), "rescans": rescans if len(rescans) <= 20 else len(rescans),
                              "stability": stability})
            final_tree = _tree(Path(root))
        finally:
            shutil.rmtree(tmp)
        results.append({**scenario, "results": steps, "tree": final_tree})

    runs = []
    for scenario in RUN_SCENARIOS:
        clock.now = 1000.0
        watcher = watcher_module.LocalDirectoryWatcher(Path("/watch"), object(), force_polling=scenario["force_polling"])
        script = list(scenario["runs"])
        calls: list[list[Any]] = []
        waits: list[Any] = []

        def run_watch(force_polling: Any, script: list[Any] = script, calls: list[list[Any]] = calls,
                      scenario: dict[str, Any] = scenario, watcher: Any = watcher) -> None:
            calls.append([force_polling, clock.now])
            duration, error = script.pop(0)
            clock.now += duration
            if scenario.get("stop_in_run") == len(calls):
                watcher._stop_event.set()
            if error is not None:
                raise RuntimeError(error)

        class Stop:
            def __init__(self, scenario: dict[str, Any] = scenario) -> None:
                self.flag = False
                self.scenario = scenario

            def is_set(self) -> bool:
                return self.flag

            def set(self) -> None:
                self.flag = True

            def wait(self, timeout: Any = None) -> bool:
                waits.append(timeout)
                clock.now += timeout
                if self.scenario.get("stop_on_wait") == len(waits):
                    self.flag = True
                return self.flag

        watcher._stop_event = Stop()
        watcher._run_watch = run_watch
        watcher._run()
        runs.append({**scenario, "calls": calls, "waits": waits, "restart_count": watcher.restart_count,
                     "last_activity": watcher._last_activity})
    return {"scenarios": results, "runs": runs}


# ---------------------------------------------------------------------------
# monitor
# ---------------------------------------------------------------------------

MONITOR_SCENARIOS: list[dict[str, Any]] = [
    {"name": "startup_plan", "storages": [
        {"type": "u115", "name": "115 网盘", "config": {}},
        {"type": "alist", "name": "OpenList", "id": "alist-main", "config": {}},
    ], "directories": [
        {"name": "movies", "download_path": "<root>/dl/movies", "library_path": "/lib/movies",
         "monitor_type": "monitor", "media_type": "电影", "priority": 2},
        {"name": "dup", "download_path": "<root>/dl/movies", "library_path": "/lib/other", "monitor_type": "monitor"},
        {"name": "compat", "download_path": "<root>/dl/compat", "library_path": "/lib/c", "monitor_type": "monitor",
         "monitor_mode": "compatibility", "priority": 1},
        {"name": "nested", "download_path": "<root>/dl/nested", "library_path": "<root>/dl/nested/lib",
         "monitor_type": "monitor"},
        {"name": "nested_other_storage", "download_path": "<root>/dl/n2", "library_path": "<root>/dl/n2/lib",
         "library_storage": "u115", "monitor_type": "monitor"},
        {"name": "no_library", "download_path": "<root>/dl/nolib", "monitor_type": "monitor"},
        {"name": "downloader", "download_path": "<root>/dl/x", "library_path": "/lib/x", "monitor_type": "downloader"},
        {"name": "remote1", "storage": "u115", "download_path": "/115/a", "library_path": "/lib/a",
         "monitor_type": "monitor"},
        {"name": "remote2", "storage": "u115", "download_path": "/115/b", "library_path": "/lib/b",
         "monitor_type": "monitor"},
        {"name": "remote3", "storage": "alist-main", "download_path": "/al", "library_path": "/al/lib",
         "library_storage": "alist", "monitor_type": "monitor"},
        {"name": "network", "download_path": "<root>/net", "library_path": "/lib/n", "monitor_type": "monitor"},
        {"name": "failing", "download_path": "<root>/dl/fail", "library_path": "/lib/f", "monitor_type": "monitor"},
    ], "snapshots": {"u115_snapshot": json.dumps({"version": 2, "timestamp": 1, "file_count": 600, "snapshot": {}}),
                     "alist-main_snapshot": json.dumps({"version": 1, "file_count": 5000, "snapshot": {}})},
     "network": ["<root>/net"], "settings": {"MONITOR_POLL_DELAY_NETWORK": 0},
     "start": {"<root>/dl/fail": ["oserror:inotify watch limit reached"]},
     "steps": [
         {"op": "poll", "storage": "u115", "paths": ["/115/a", "/115/b"],
          "answers": [{"/115/a/1.mkv": {"size": 1, "modify_time": 5}}, {}]},
         {"op": "poll", "storage": "u115", "paths": ["/115/a", "/115/b"],
          "answers": [{"/115/a/1.mkv": {"size": 1, "modify_time": 5}, "/115/a/2.mkv": {"size": 2, "modify_time": 6}},
                      {}]},
         {"op": "stop"},
     ]},
    {"name": "empty_config", "directories": [], "steps": [{"op": "watchdog"}, {"op": "stop"}]},
    {"name": "watchdog_lifecycle", "directories": [
        {"name": "a", "download_path": "<root>/a", "library_path": "/lib", "monitor_type": "monitor"},
        {"name": "b", "download_path": "<root>/b", "library_path": "/lib", "monitor_type": "monitor",
         "monitor_mode": "compatibility"},
    ], "files": [["a/old.mkv", 1, 1600000000], ["a/new.mkv", 2, 1700000000], ["a/sub/mid.srt", 3, 1650000000],
                 ["a/skip.txt", 4, 1700000000], ["a/dl.part", 5, 1700000000], ["b/x.mkv", 6, 1690000000]],
     "steps": [
         {"op": "watchdog"},
         {"op": "watcher", "path": "<root>/a", "restart_count": 2, "last_activity_time": 1699999000.0},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watcher", "path": "<root>/b", "stalled": True, "sticky": True, "last_activity_time": 1699990000.0},
         {"op": "watchdog"},
         {"op": "watcher", "path": "<root>/b", "alive": False},
         {"op": "watchdog"},
         {"op": "watcher", "path": "<root>/a", "alive": False},
         {"op": "start_script", "path": "<root>/a", "outcomes": ["notfound:监控目录不存在", "notfound:监控目录不存在"]},
         {"op": "watchdog"},
         {"op": "start_script", "path": "<root>/a", "outcomes": ["oserror:permission denied", "ok"]},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "watchdog"},
         {"op": "event_unstable", "path": "<root>/a/x.mkv"},
         {"op": "event_unstable", "path": "<root>/a/x.mkv"},
         {"op": "event_stable", "path": "<root>/a/x.mkv"},
         {"op": "event_stable", "path": "<root>/a/x.mkv"},
         {"op": "stop"},
         {"op": "watchdog"},
         {"op": "unstick"},
         {"op": "stop"},
     ]},
    {"name": "isolation", "directories": [
        {"name": "a", "download_path": "<root>/mnt", "library_path": "/lib", "monitor_type": "monitor"},
    ], "files": [["mnt/late.mkv", 9, 1700000000]], "steps": [
        {"op": "watcher", "path": "<root>/mnt", "alive": False, "last_activity_time": 1699999900.0},
        {"op": "start_script", "path": "<root>/mnt", "outcomes": ["hang"]},
        {"op": "watchdog"},
        {"op": "watchdog"},
        {"op": "probe_script", "outcomes": [False, False]},
        {"op": "watchdog"},
        {"op": "watchdog"},
        {"op": "release"},
        {"op": "probe_script", "outcomes": [True]},
        {"op": "start_script", "path": "<root>/mnt", "outcomes": ["ok"]},
        {"op": "watchdog"},
        {"op": "watchdog"},
        {"op": "watchdog"},
        {"op": "stop"},
    ]},
    {"name": "events_and_abandon", "directories": [
        {"name": "a", "download_path": "<root>/w", "library_path": "/lib", "monitor_type": "monitor",
         "media_type": "电视剧"},
    ], "files": [["w/e1.mkv", 3, 1700000000]], "steps": [
        {"op": "event", "path": "<root>/w/e1.mkv", "size": 3},
        {"op": "event", "path": "<root>/w/e1.mkv", "size": 3, "directory": True},
        {"op": "event", "path": "<root>/w/gone.mkv", "size": 3},
        {"op": "event", "path": "<root>/w/x.txt", "size": 3},
        {"op": "unreadable_many", "path": "<root>/w/bad.mkv", "count": 60},
        {"op": "unreadable", "path": "<root>/w/bad.txt"},
        {"op": "stop"},
        {"op": "event", "path": "<root>/w/e1.mkv", "size": 3},
    ]},
]


class _Scheduler:
    """``BackgroundScheduler`` 替身：只登记任务与间隔。"""

    instances: list[_Scheduler] = []

    def __init__(self, **_: Any) -> None:
        self.jobs: dict[str, float] = {}
        self.running = False
        _Scheduler.instances.append(self)

    def add_job(self, func: Any, trigger: str, minutes: Any = None, seconds: Any = None, id: str = "",
                **_: Any) -> None:  # noqa: A002
        self.jobs[id] = minutes * 60 if minutes is not None else seconds

    def get_jobs(self) -> list[str]:
        return list(self.jobs)

    def print_jobs(self) -> None:
        return None

    def start(self) -> None:
        self.running = True

    def get_job(self, job_id: str) -> Any:
        if job_id not in self.jobs:
            return None
        import datetime  # noqa: PLC0415

        seconds = self.jobs[job_id]
        return type("Job", (), {"trigger": type("Trigger", (), {"interval": datetime.timedelta(seconds=seconds)})})

    def reschedule_job(self, job_id: str, trigger: str, minutes: Any) -> None:
        self.jobs[job_id] = minutes * 60

    def remove_all_jobs(self) -> None:
        self.jobs.clear()

    def shutdown(self, wait: bool = True) -> None:
        self.running = False


def child_monitor(payload: dict[str, Any]) -> Any:  # noqa: C901, PLR0915
    import threading  # noqa: PLC0415

    values = _bootstrap(payload["python_repo"])
    from app.adapters.system.host import SystemUtils  # noqa: PLC0415
    from app.monitor import dispatcher as dispatcher_module  # noqa: PLC0415
    from app.monitor import monitor as monitor_module  # noqa: PLC0415
    from app.monitor import poller as poller_module  # noqa: PLC0415
    from app.monitor import syslimits  # noqa: PLC0415
    from app.monitor.watcher import DirectoryChangeEvent  # noqa: PLC0415

    monitor_cls = monitor_module.Monitor
    store_cls = monitor_module.SnapshotStore
    monitor_cls.RECOVERY_TIMEOUT = 0.5
    wall = _Clock(1700000500.0)
    monitor_module.time = type("FakeTime", (), {"time": staticmethod(wall), "monotonic": staticmethod(
        __import__("time").monotonic)})
    monitor_module.BackgroundScheduler = _Scheduler
    drive_pending = monitor_cls._Monitor__drive_pending

    def ordered_drive_pending(self: Any) -> None:
        """恢复动作并发执行；契约里让重试驱动等其他动作先完成（最多 0.3 秒），结果与执行顺序无关。"""
        current = threading.current_thread()
        for thread in self._recovery.running_threads():
            if thread is not current:
                thread.join(timeout=0.3)
        drive_pending(self)

    monitor_cls._Monitor__drive_pending = ordered_drive_pending
    system_config = _install_system_config()
    history, chain = _install_transfer(dispatcher_module)
    fake = _install_fsproxy()
    storage_chain = _StorageChain()
    poller_module.StorageChain = storage_chain
    syslimits.check_system_limits = lambda: {"max_user_watches": 8192, "max_user_instances": 128, "warnings": []}
    messages: list[list[str]] = []
    monitor_module.MessageHelper = lambda: type("M", (), {"put": staticmethod(
        lambda message, title=None, **_: messages.append([title, message]))})()

    results = []
    for scenario in MONITOR_SCENARIOS:
        values.clear()
        tmp = tempfile.mkdtemp(prefix="mpmon-")
        root = os.path.realpath(tmp)
        values.update(scenario.get("settings", {}))

        def sub(value: Any, root: str = root) -> Any:
            return json.loads(json.dumps(value).replace(ROOT_MARK, root))

        for rel, size, mtime in scenario.get("files", []):
            target = Path(root) / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(b"x" * size)
            os.utime(target, (mtime, mtime))
        system_config.directories = sub(scenario["directories"])
        system_config.storages = scenario.get("storages")
        network = set(sub(scenario.get("network", [])))
        SystemUtils.is_network_filesystem = staticmethod(lambda directory, network=network: str(directory) in network)
        fake.counts = {"file_count": 0, "dir_count": 0}
        fake.root = root
        history.root, chain.root = root, root
        history.queue, chain.queue = [], []
        start_script: dict[str, list[str]] = {key: list(value) for key, value in sub(scenario.get("start", {})).items()}
        probe_script: list[bool] = []
        release = threading.Event()
        watchers: list[Any] = []
        starts: list[list[Any]] = []
        stops: list[str] = []
        probes: list[str] = []

        class FakeWatcher:
            STALL_TIMEOUT = 600
            POLL_DELAY_NETWORK_MS = 5000

            def __init__(self, mon_path: Path, callback: Any, force_polling: Any = None, poll_delay_ms: Any = None,
                         ) -> None:
                self.watch_path = mon_path
                self.force_polling = force_polling
                self.poll_delay_ms = poll_delay_ms or 300
                self.restart_count = 0
                self.last_activity_time = 0.0
                self.alive = False
                self.stalled = False
                self.sticky = False

            def start(self) -> None:
                key = str(self.watch_path)
                starts.append([_rel(key, root), self.force_polling, self.poll_delay_ms])
                outcome = start_script[key].pop(0) if start_script.get(key) else "ok"
                if outcome == "hang":
                    release.wait()
                    raise OSError("挂载无响应")
                if outcome.startswith("notfound:"):
                    raise FileNotFoundError(outcome[len("notfound:"):])
                if outcome.startswith("oserror:"):
                    raise OSError(outcome[len("oserror:"):])
                self.alive = True
                watchers.append(self)

            def stop(self) -> None:
                stops.append(_rel(str(self.watch_path), root))
                if not self.sticky:
                    self.alive = False

            def join(self, timeout: Any = None) -> None:
                return None

            def is_alive(self) -> bool:
                return self.alive

            def is_stalled(self) -> bool:
                return self.stalled and self.alive

        def probe(path: Path, timeout: float) -> bool:
            probes.append(_rel(str(path), root))
            return probe_script.pop(0) if probe_script else False

        monitor_module.LocalDirectoryWatcher = FakeWatcher
        monitor_module.probe_path = probe
        snapshot_cache = _MemoryCache()
        for key, raw in scenario.get("snapshots", {}).items():
            snapshot_cache.set(key, raw.encode("utf-8"), region="snapshots")

        class Store(store_cls):  # type: ignore[valid-type, misc]
            def __init__(self, cache: Any = snapshot_cache) -> None:
                super().__init__(cache=cache)

        monitor_module.SnapshotStore = Store
        _Scheduler.instances.clear()
        messages.clear()
        monitor = monitor_cls()
        clock = _Clock(100.0)
        _patch_dedup_clock(monitor._dispatcher, clock)

        def state(monitor: Any = monitor) -> dict[str, Any]:
            scheduler = monitor._scheduler
            return {
                "watchers": [_rel(str(item.watch_path), root) for item in monitor._watchers],
                "retired": len(monitor._retired_watchers),
                "pending_locals": [[_rel(str(item["mon_path"]), root), item["monitor_mode"], item.get("attempts", 0),
                                    item.get("skip_cycles", 0)] for item in monitor._pending_locals],
                "alerted": sorted([_rel(key, root), value] for key, value in monitor._alerted_paths.items()),
                "isolated": [[_rel(key, root), value["failures"]] for key, value in monitor._isolated.items()],
                "pending_rebuild": [_rel(key, root) for key in monitor._pending_rebuild],
                "jobs": sorted([key, value] for key, value in scheduler.jobs.items()) if scheduler else [],
                "pending": _pending(monitor._dispatcher, root),
            }

        def wait_compensations(monitor: Any = monitor) -> None:
            for thread in list(monitor._compensation_threads.values()):
                thread.join(timeout=30)

        wait_compensations()
        steps = [{"op": "init", "result": True, "messages": [[t, _rel(m, root)] for t, m in messages],
                  "starts": list(starts), "stops": list(stops), "probes": [], "transfers": list(chain.calls),
                  "snapshots": [], **state()}]
        try:
            for raw_step in scenario["steps"]:
                step = sub(raw_step)
                messages.clear()
                starts.clear()
                stops.clear()
                probes.clear()
                chain.calls = []
                storage_chain.calls = []
                result: Any = None
                op = step["op"]
                if op == "watchdog":
                    monitor.watchdog()
                    wait_compensations()
                elif op == "watcher":
                    for item in monitor._watchers:
                        if str(item.watch_path) == step["path"]:
                            for key in ("restart_count", "last_activity_time", "alive", "stalled", "sticky"):
                                if key in step:
                                    setattr(item, key, step[key])
                elif op == "unstick":
                    for item in (*monitor._watchers, *monitor._retired_watchers):
                        item.sticky = False
                        item.alive = False
                elif op == "start_script":
                    start_script[step["path"]] = list(step["outcomes"])
                elif op == "probe_script":
                    probe_script[:] = list(step["outcomes"])
                elif op == "release":
                    release.set()
                    time_module = __import__("time")
                    deadline = time_module.monotonic() + 10
                    while monitor._recovery.running_threads() and time_module.monotonic() < deadline:
                        time_module.sleep(0.01)
                elif op == "poll":
                    storage_chain.answers = list(step["answers"])
                    monitor.polling_observer(step["storage"], [Path(path) for path in step["paths"]])
                elif op == "event":
                    event = DirectoryChangeEvent(change_type=None, src_path=step["path"],
                                                 is_directory=step.get("directory", False))
                    monitor.event_handler(event, "新增", step["path"], file_size=step["size"])
                elif op == "unreadable":
                    monitor.event_unreadable(Path(step["path"]))
                elif op == "unreadable_many":
                    for _ in range(step["count"]):
                        monitor.event_unreadable(Path(step["path"]))
                elif op == "event_unstable":
                    monitor.event_unstable(Path(step["path"]))
                elif op == "event_stable":
                    monitor.event_stable(Path(step["path"]))
                elif op == "stop":
                    result = monitor.stop()
                clock.now += 60
                steps.append({"op": raw_step["op"], "result": result,
                              "messages": [[t, _rel(m, root)] for t, m in messages],
                              "starts": list(starts), "stops": list(stops), "probes": list(probes),
                              "transfers": list(chain.calls),
                              "snapshots": [[s, p, last] for s, p, last, _ in storage_chain.calls], **state()})
        finally:
            release.set()
            monitor.close(timeout=10)
            monitor_cls.release_existing_instance(monitor)
            shutil.rmtree(tmp)
        results.append({**scenario, "now": wall.now, "results": steps})
    return {"recovery_timeout": monitor_cls.RECOVERY_TIMEOUT, "scenarios": results}


CHILDREN = {
    "units": child_units,
    "dispatcher": child_dispatcher,
    "poller": child_poller,
    "watcher": child_watcher,
    "monitor": child_monitor,
}


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpmonc-")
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
    path.write_text(json.dumps(document, ensure_ascii=False, indent=1, sort_keys=True) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    units = _run_child("units", python_repo)
    dispatcher = _run_child("dispatcher", python_repo)
    poller = _run_child("poller", python_repo)
    watcher = _run_child("watcher", python_repo)
    monitor = _run_child("monitor", python_repo)

    unit_counts = {key: len(value) for key, value in units.items()}
    _write(output / "units.json", {"meta": _meta(python_repo, ("watchfiles", "cachetools"), {"counts": unit_counts}),
                                   **units})
    _write(output / "dispatcher.json", {"meta": _meta(python_repo, ("cachetools",), {
        "scenarios": len(dispatcher["scenarios"]),
        "steps": sum(len(item["steps"]) for item in dispatcher["scenarios"])}), **dispatcher})
    _write(output / "poller.json", {"meta": _meta(python_repo, (), {
        "scenarios": len(poller["scenarios"]), "steps": sum(len(item["steps"]) for item in poller["scenarios"])}),
        **poller})
    _write(output / "watcher.json", {"meta": _meta(python_repo, ("watchfiles",), {
        "scenarios": len(watcher["scenarios"]), "runs": len(watcher["runs"]),
        "steps": sum(len(item["steps"]) for item in watcher["scenarios"])}), **watcher})
    _write(output / "monitor.json", {"meta": _meta(python_repo, ("apscheduler",), {
        "scenarios": len(monitor["scenarios"]), "steps": sum(len(item["steps"]) for item in monitor["scenarios"])}),
        **monitor})
    total = sum(unit_counts.values())
    print(f"目录监控契约：单元 {total} 项、分发 {len(dispatcher['scenarios'])} 个场景、轮询 {len(poller['scenarios'])} 个、"
          f"监控线程 {len(watcher['scenarios'])} 个 + 退避 {len(watcher['runs'])} 个、门面 {len(monitor['scenarios'])} 个，"
          f"已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
