#!/usr/bin/env python3
"""
从 Python 版导出整理批次的刮削事件契约（工单 #113：整理后自动刮削）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_transfer_scrape_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/transfer_scrape \\
        --pg-url postgresql://postgres:postgres@127.0.0.1:5432/postgres --pg-prefix t113

输出 ``transfer_scrape.json``。每个场景新建临时目录树（``tree``）与一次性数据库，用真实的 ``TransferChain`` 完成
准入、入队、工作线程、识别后的规划、文件整理与原子结算；按发生顺序记录：

- ``notify``：成功通知进入聚合器（``schedule``）。``batch`` 表示等待本批次，``loop`` 表示立即开始静默窗口；
- ``release``：批次结束释放成功通知（``release_batch``）。``loop`` 表示释放后仍走静默窗口；
- ``scrape``：``EventType.MetadataScrape`` 的载荷（``meta``、``mediainfo`` 为 ``to_dict()``）。

场景的 ``steps`` 依次执行：``transfer`` 为一次 ``do_transfer``（``cancel`` 选取消时机），``worker`` 启动一个整理线程并
等到队列清空，``restart`` 模拟重启（释放租约、丢弃内存状态、换新的链对象并回放持久登记），``detached`` 把后续任务的批次
标识去掉再入队（等同恢复回放的任务，但能固定“先全部入队再执行”的顺序），``lose_leases`` 清空本进程的租约登记（工作线程
取不到租约）。``left`` 为全部步骤结束后仍留在内存里的批次数。

固定部分：识别按文件名查表（``media``），站点、插件、下载器与通知渠道都不接；目录列举顺序固定为目录在前、同类按路径
字节序。目标目录的时间与大小、文件标识写成占位符，临时根目录写为 ``<root>``。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any

GENERATOR = "scripts/export_transfer_scrape_contract.py"
SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


workflow = _load("export_transfer_workflow_contract")
tasks = _load("export_download_tasks_contract")

MB = 1024 * 1024
MASKED_TIME = "<time>"

# 按文件名解析出的名称查识别结果。
MEDIA: dict[str, dict[str, Any]] = {
    "Movie": {"type": "电影", "title": "Movie", "year": "2026", "tmdb_id": 550, "media_source": "themoviedb",
              "media_id": "550", "original_title": "Movie", "category": "外语电影",
              "poster_path": "https://image.example/movie.jpg"},
    "Other": {"type": "电影", "title": "Other", "year": "2025", "tmdb_id": 551, "media_source": "themoviedb",
              "media_id": "551", "original_title": "Other", "category": "外语电影"},
    "Show": {"type": "电视剧", "title": "Show", "year": "2025", "tmdb_id": 100, "media_source": "themoviedb",
             "media_id": "100", "original_title": "Show", "category": "欧美剧"},
}

MOVIE = "downloads/Movie.2026.1080p.mkv"
OTHER = "downloads/Other.2025.1080p.mkv"
UNKNOWN = "downloads/Unknown.2020.1080p.mkv"
E1, E2, E3 = (f"downloads/Show.S01/Show.S01E0{n}.1080p.mkv" for n in (1, 2, 3))


def transfer(source: str, cancel: str | None = None, **args: Any) -> dict[str, Any]:
    return {"op": "transfer", "source": source, "cancel": cancel, "args": args}


def _scenario(name: str, files: list[str], steps: list[dict[str, Any]], **directory: Any) -> dict[str, Any]:
    return {"name": name, "tree": [{"path": path, "size": 100 if path.endswith((".srt", ".bdmv")) else 2 * MB}
                                   for path in files],
            "directory": {"scraping": True, "notify": True, "transfer_type": "copy", "overwrite_mode": "never",
                          **directory}, "steps": steps}


WORKER = {"op": "worker"}
RESTART = {"op": "restart"}
DETACHED = {"op": "detached"}
SHOW = "downloads/Show.S01/"

SCENARIOS: list[dict[str, Any]] = [
    # 单文件：自动（监控）与手动、后台与前台。
    _scenario("file_queued", [MOVIE], [transfer(MOVIE), WORKER]),
    _scenario("file_sync", [MOVIE], [transfer(MOVIE, background=False)]),
    _scenario("file_manual_queued", [MOVIE], [transfer(MOVIE, manual=True), WORKER]),
    _scenario("file_manual_foreground", [MOVIE], [transfer(MOVIE, manual=True, background=False)]),
    _scenario("file_notify_off", [MOVIE], [transfer(MOVIE), WORKER], notify=False),
    # 目录：同一目标目录只发一次；多个媒体各发一次。
    _scenario("season_queued", [E1, E2, E3, "downloads/Show.S01/Show.S01E01.1080p.chs.srt"],
              [transfer(SHOW), WORKER]),
    _scenario("season_sync", [E1, E2, E3], [transfer(SHOW, background=False)]),
    _scenario("two_seasons", ["downloads/Show/S01/Show.S01E01.1080p.mkv", "downloads/Show/S02/Show.S02E01.1080p.mkv"],
              [transfer("downloads/Show/"), WORKER]),
    _scenario("collection", ["downloads/Pack/Movie.2026.1080p.mkv", "downloads/Pack/Other.2025.1080p.mkv"],
              [transfer("downloads/Pack/"), WORKER]),
    # 两次请求在执行前都已入队：每个批次各自发送。
    _scenario("two_requests", [E1, E2], [transfer(E1), transfer(E2), WORKER]),
    _scenario("same_file_twice", [MOVIE], [transfer(MOVIE), transfer(MOVIE), WORKER]),
    # 失败、历史已存在、覆盖裁定与附加文件。
    _scenario("unrecognized", [UNKNOWN], [transfer(UNKNOWN), WORKER]),
    _scenario("partial_failure", ["downloads/Pack/Movie.2026.1080p.mkv", "downloads/Pack/Unknown.2020.1080p.mkv"],
              [transfer("downloads/Pack/"), WORKER]),
    _scenario("last_failed_in_batch", [E1, "downloads/Show.S01/z/Show.S01E01.1080p.mkv"],
              [transfer(SHOW, background=False)]),
    _scenario("history_exists", [MOVIE], [transfer(MOVIE), WORKER, transfer(MOVIE), WORKER]),
    _scenario("history_exists_in_pack", ["downloads/Pack/Movie.2026.1080p.mkv", "downloads/Pack/Other.2025.1080p.mkv"],
              [transfer("downloads/Pack/Movie.2026.1080p.mkv"), WORKER, transfer("downloads/Pack/"), WORKER]),
    _scenario("subtitle_only", ["downloads/Movie.2026.1080p.chs.srt"],
              [transfer("downloads/Movie.2026.1080p.chs.srt"), WORKER]),
    # 原盘：移动模式留下空的 BDMV 目录，结算时仍判定为原盘，同样刮削。
    _scenario("bluray_copy", ["downloads/Movie.2026/BDMV/index.bdmv", "downloads/Movie.2026/BDMV/STREAM/00000.m2ts"],
              [transfer("downloads/Movie.2026/"), WORKER]),
    _scenario("bluray_move", ["downloads/Movie.2026/BDMV/index.bdmv", "downloads/Movie.2026/BDMV/STREAM/00000.m2ts"],
              [transfer("downloads/Movie.2026/"), WORKER], transfer_type="move"),
    _scenario("file_move", [MOVIE], [transfer(MOVIE), WORKER], transfer_type="move"),
    # 刮削开关：目录配置与请求参数。
    _scenario("scraping_off", [MOVIE], [transfer(MOVIE), WORKER], scraping=False),
    _scenario("request_off", [MOVIE], [transfer(MOVIE, manual=True, scrape=False), WORKER]),
    _scenario("request_on", [MOVIE], [transfer(MOVIE, manual=True, scrape=True), WORKER], scraping=False),
    _scenario("request_on_target_path", [MOVIE],
              [transfer(MOVIE, manual=True, background=False, scrape=True, target_storage="local",
                        target_path="<root>/custom", transfer_type="copy")], scraping=False),
    _scenario("preview", [E1, E2], [transfer(SHOW, manual=True, background=False, preview=True)]),
    # 取消：构建任务时与执行途中。
    _scenario("cancel_building_sync", [E1, E2], [transfer(SHOW, cancel="registered", background=False)]),
    _scenario("cancel_building_queued", [E1, E2], [transfer(SHOW, cancel="registered"), WORKER]),
    _scenario("cancel_executing", [E1, E2, E3], [transfer(SHOW, cancel="notified", background=False)]),
    _scenario("lost_leases", [E1, E2], [transfer(SHOW), {"op": "lose_leases"}, WORKER]),
    # 重启：批次随内存丢弃，未执行的任务回放后按作业直接发送。
    _scenario("restart_before_execution", [MOVIE], [transfer(MOVIE), RESTART, WORKER]),
    _scenario("restart_after_settlement", [MOVIE], [transfer(MOVIE), WORKER, RESTART, WORKER]),
    _scenario("detached_season", [E1, E2, E3], [DETACHED, transfer(SHOW), WORKER]),
    _scenario("detached_collection", ["downloads/Pack/Movie.2026.1080p.mkv", "downloads/Pack/Other.2025.1080p.mkv"],
              [DETACHED, transfer("downloads/Pack/"), WORKER]),
    # 作业的最后一个任务失败或是字幕时，整个作业不发送刮削事件（Python 的行为，照搬）。
    _scenario("detached_last_failed", [E1, E2, "downloads/Show.S01/z/Show.S01E01.1080p.mkv"],
              [DETACHED, transfer(E1), transfer(E2), transfer("downloads/Show.S01/z/Show.S01E01.1080p.mkv"), WORKER]),
    _scenario("detached_last_subtitle", [MOVIE, "downloads/Movie.2026.1080p.zh.srt"],
              [DETACHED, transfer(MOVIE), transfer("downloads/Movie.2026.1080p.zh.srt"), WORKER]),
]


def _directories(root: str, options: dict[str, Any]) -> list[dict[str, Any]]:
    return [{**workflow._directories(root)[0], "monitor_type": "downloader", **options}]


def _build_tree(root: Path, tree: list[dict[str, Any]]) -> None:
    workflow.TREE = tree
    workflow._build_tree(root)


def _mask(value: Any) -> Any:
    """事件目标目录的时间由本次整理产生，不固定。"""
    return {key: MASKED_TIME if key in {"modify_time", "modify_time_ns", "change_time_ns"} and item is not None
            else item for key, item in value.items()}


class NameRecognizer:
    """识别替身：按解析出的名称查表；不补充 TMDB 信息。"""

    def recognize_by_meta(self, meta: Any, **_kwargs: Any) -> Any:  # noqa: D102
        spec = MEDIA.get(meta.name)
        return workflow._media(spec) if spec else None

    def recognize_media(self, **_kwargs: Any) -> Any:  # noqa: D102
        return None

    @staticmethod
    def supplement_tmdb_info(mediainfo: Any, _meta: Any) -> Any:  # noqa: D102
        return mediainfo


class Aggregator:
    """记录成功通知的入队与批次释放。"""

    def __init__(self, record: list[dict[str, Any]]) -> None:
        self.record = record

    def schedule(self, *, loop: Any, defer_until: Any, **_kwargs: Any) -> None:  # noqa: D102
        self.record.append({"op": "notify", "batch": defer_until is not None, "loop": loop is not None})

    def release_batch(self, _batch_id: str, *, loop: Any = None) -> None:  # noqa: D102
        self.record.append({"op": "release", "loop": loop is not None})


class Events:
    """只记录刮削事件；其余事件没有处理器。"""

    def __init__(self, record: list[dict[str, Any]], root: str) -> None:
        self.record = record
        self.root = root

    def send_event(self, event_type: Any, data: Any = None, *_args: Any, **_kwargs: Any) -> None:  # noqa: D102
        from pydantic_core import to_jsonable_python  # noqa: PLC0415

        from app.schemas.types import EventType  # noqa: PLC0415

        if event_type is not EventType.MetadataScrape:
            return
        payload = {
            **data,
            "meta": to_jsonable_python(data["meta"].to_dict()) if data["meta"] else None,
            "mediainfo": to_jsonable_python(data["mediainfo"].to_dict()) if data["mediainfo"] else None,
            "fileitem": _mask(data["fileitem"].model_dump(mode="json")),
        }
        self.record.append({"op": "scrape", "payload": workflow._normalize(payload, self.root)})


class Runner:
    """一个场景：同一数据库与目录树上的若干代整理链。"""

    def __init__(self, root: str, factory: Any, record: list[dict[str, Any]]) -> None:
        self.root = root
        self.factory = factory
        self.record = record
        self.detached = False
        self.chain = self.new_chain()

    def new_chain(self) -> Any:
        """
        绕过构造器（单例、站点与下载器依赖）装配真实整理链：仓储、作业视图、队列、租约、步骤执行与结算都是正式实现。
        """
        import queue  # noqa: PLC0415

        from app.application.configuration import get_chain_runtime_config_snapshot  # noqa: PLC0415
        from app.application.transfer.workflow import JobManager  # noqa: PLC0415
        from app.chain.transfer.facade import TransferChain  # noqa: PLC0415
        from app.db.adapters.chain import TransactionalChainDurableEventWriter  # noqa: PLC0415
        from app.db.adapters.history.download import TransactionalDownloadHistoryRepository  # noqa: PLC0415
        from app.db.adapters.history.transfer import TransactionalTransferHistoryRepository  # noqa: PLC0415
        from app.db.adapters.transfer.admission import TransactionalTransferAdmissionRepository  # noqa: PLC0415
        from app.db.adapters.transfer.execution import TransactionalTransferExecutionRepository  # noqa: PLC0415
        from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415

        module = FileManagerModule()
        module.init_module()
        chain = object.__new__(TransferChain)
        chain.transfer_history_repository = TransactionalTransferHistoryRepository(
            sync_session=self.factory, async_session=None)
        chain.download_history_repository = TransactionalDownloadHistoryRepository(
            sync_session=self.factory, async_session=None)
        chain.transfer_admission_repository = TransactionalTransferAdmissionRepository(self.factory)
        chain.transfer_execution_repository = TransactionalTransferExecutionRepository(self.factory)
        chain._transfer_admissions = chain.transfer_admission_repository
        chain._transfer_executions = chain.transfer_execution_repository
        chain.durable_event_writer = TransactionalChainDurableEventWriter(self.factory)
        chain.runtime_config = replace(
            get_chain_runtime_config_snapshot(), transfer_threads=1,
            transfer_success_notification_aggregation=True, transfer_failure_notification_aggregation=True)
        chain._refresh_file_extensions()
        chain.jobview = JobManager()
        chain._scrape_batches = {}
        chain._success_target_files = {}
        chain._queue = queue.Queue()
        chain._transfer_interval = 0.1
        chain._processed_num = chain._fail_num = chain._total_num = chain._active_tasks = 0
        chain._progress = SimpleNamespace(start=lambda: None, end=lambda: None, update=lambda **_kwargs: None)
        chain._worker_lifecycle_lock = threading.RLock()
        chain._TransferChain__ensure_lease_runtime_state()
        # 恢复回放由场景步骤触发，不起后台调度线程；续租线程按正式逻辑启动。
        chain._TransferChain__ensure_recovery_scheduler = lambda *, immediate: None
        chain.success_notification_aggregator = Aggregator(self.record)
        chain.failure_notification_aggregator = SimpleNamespace(schedule=lambda **_kwargs: None)
        chain.eventmanager = Events(self.record, self.root)
        chain._maybe_take_over_failed_transfer = lambda **_kwargs: None
        chain.post_message = lambda *_args, **_kwargs: None

        def run_module(method: str, *args: Any, raise_exception: bool = False, **kwargs: Any) -> Any:  # noqa: ARG001
            return getattr(module, method)(*args, **kwargs)

        chain.run_module = run_module
        chain._module_dispatcher = SimpleNamespace(freeze_plugin_providers=lambda _method: (),
                                                   dispatch_strict=run_module)
        if self.detached:
            self.detach(chain)
        return chain

    def detach(self, chain: Any) -> None:
        put = chain.put_to_queue

        def put_without_batch(task: Any) -> bool:
            task.transfer_batch_id = None
            return put(task)

        chain.put_to_queue = put_without_batch

    def transfer(self, step: dict[str, Any]) -> dict[str, Any]:
        from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415

        chain = self.chain
        args = {"background": True, **workflow._request(step, self.root)}
        if step["cancel"] == "registered":
            args["continue_callback"] = lambda: chain.jobview.pending_total() == 0
        elif step["cancel"] == "notified":
            args["continue_callback"] = lambda: not self.record
        fileitem = LocalStorage().get_item(Path(self.root) / step["source"])
        if fileitem is None:
            raise RuntimeError(f"场景源不存在：{step['source']}")
        state, message = chain.do_transfer(fileitem=fileitem, **args)
        return {"success": state, "cancelled": isinstance(message, str) and "取消" in message}

    def worker(self) -> None:
        """跑一代工作线程，直到队列里的任务全部处理完。"""
        stop = threading.Event()
        thread = threading.Thread(target=self.chain._TransferChain__start_transfer, args=(stop,))
        thread.start()
        self.chain._queue.join()
        stop.set()
        self.chain._queue.put(self.chain._QUEUE_STOP_SENTINEL)
        thread.join()

    def restart(self) -> None:
        self.chain._TransferChain__release_all_owned_leases(error="整理宿主关闭，释放未结算任务租约")
        self.stop()
        self.chain = self.new_chain()
        self.chain._TransferChain__replay_pending()

    def stop(self) -> None:
        self.chain._lease_heartbeat_stop_event.set()

    def step(self, step: dict[str, Any]) -> dict[str, Any] | None:
        if step["op"] == "transfer":
            return self.transfer(step)
        if step["op"] == "worker":
            self.worker()
        elif step["op"] == "restart":
            self.restart()
        elif step["op"] == "detached":
            self.detached = True
            self.detach(self.chain)
        elif step["op"] == "lose_leases":
            self.chain._owned_leases.clear()
        return None


def _histories(engine: Any, root: str) -> list[dict[str, Any]]:
    rows = workflow._table_rows(engine, "transferhistory", root)
    return [{"src": row["src"], "status": row["status"]} for row in rows]


def _install_doubles() -> None:
    """识别、事件循环与存储分发的替身。"""
    import importlib  # noqa: PLC0415

    workflow._install_local_storage_chain()
    local_chain = importlib.import_module("app.chain.transfer.records").StorageChain
    loop = SimpleNamespace(current=object(), require=object)
    for name in ("execution", "history", "plan", "queue", "scrape", "settlement", "workflow"):
        target = importlib.import_module(f"app.chain.transfer.{name}")
        if hasattr(target, "MediaChain"):
            target.MediaChain = NameRecognizer
        if hasattr(target, "TmdbChain"):
            target.TmdbChain = lambda: SimpleNamespace(tmdb_episodes=lambda **_kwargs: [])
        if hasattr(target, "StorageChain"):
            target.StorageChain = local_chain
        if hasattr(target, "main_loop_registry"):
            target.main_loop_registry = loop
        if hasattr(target, "ProgressHelper"):
            target.ProgressHelper = lambda *_args: SimpleNamespace(
                start=lambda: None, end=lambda: None, update=lambda **_kwargs: None)
    transhandler = importlib.import_module("app.modules.filemanager.transhandler")
    transhandler.TransHandler._TransHandler__intercept_transfer = lambda *_args, **_kwargs: (True, "")
    transhandler.eventmanager.send_event = lambda *_args, **_kwargs: None
    local = importlib.import_module("app.modules.filemanager.storages.local").LocalStorage
    local._LocalStorage__should_show_progress = lambda *_args: False


def child(payload: dict[str, Any]) -> dict[str, Any]:
    root = tempfile.mkdtemp(prefix="mp113-")
    try:
        config = {"Storages": workflow.STORAGES, "Directories": [], "TransferExcludeWords": []}
        workflow._bootstrap(payload["python_repo"], config)
        from sqlalchemy import create_engine, text  # noqa: PLC0415
        from sqlalchemy.orm import sessionmaker  # noqa: PLC0415

        from app.application.configuration import (  # noqa: PLC0415
            RuntimeConfiguration,
            TransferRetryConfig,
            configure_runtime_configuration,
            configure_transfer_retry_config,
        )
        from app.application.directory import configure_disk_topology  # noqa: PLC0415
        from app.application.history import retry  # noqa: PLC0415
        from app.adapters.system.host import SystemUtils  # noqa: PLC0415
        from app.application.transfer.jobs import configure_directory_size  # noqa: PLC0415
        from app.runtime.config import settings  # noqa: PLC0415
        from app.startup.composition.configuration import (  # noqa: PLC0415
            build_api_runtime_config,
            build_chain_runtime_config,
            build_scheduler_runtime_config,
        )

        configure_runtime_configuration(RuntimeConfiguration(
            api=lambda: build_api_runtime_config(settings), scheduler=lambda: build_scheduler_runtime_config(settings),
            chain=lambda: build_chain_runtime_config(settings)))
        configure_transfer_retry_config(lambda: TransferRetryConfig(max_failed_retries=3))
        configure_disk_topology(SystemUtils)
        configure_directory_size(SystemUtils)
        _install_doubles()
        engine = create_engine(payload["db_url"].replace("postgresql://", f"postgresql+{tasks._driver()}://", 1))
        factory = sessionmaker(bind=engine, expire_on_commit=False)
        results = []
        for scenario in payload["scenarios"]:
            base = f"{root}/{scenario['name']}"
            _build_tree(Path(base), scenario["tree"])
            config["Directories"] = _directories(base, scenario["directory"])
            retry._failed_retry_counts.clear()
            with engine.begin() as conn:
                conn.execute(text("TRUNCATE transferhistory, transferpending, transferexecutionstep, "
                                  "downloadhistory, downloadfiles RESTART IDENTITY CASCADE"))
            record: list[dict[str, Any]] = []
            runner = Runner(base, factory, record)
            steps = []
            for step in scenario["steps"]:
                start = len(record)
                result = runner.step(step)
                steps.append({**step, "result": result, "events": record[start:]})
            runner.stop()
            results.append({**scenario, "directory": workflow._normalize(config["Directories"][0], base),
                            "steps": steps, "left": len(runner.chain._scrape_batches),
                            "histories": _histories(engine, base)})
        engine.dispose()
        return {"scenarios": results, "media": MEDIA, "storages": workflow.STORAGES,
                "tree_mtime": workflow.TREE_MTIME, "media_extensions": list(settings.RMT_MEDIAEXT),
                "subtitle_extensions": list(settings.RMT_SUBEXT), "audio_extensions": list(settings.RMT_AUDIOEXT)}
    finally:
        shutil.rmtree(root)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t113")
    parser.add_argument("--child", action="store_true")
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        result = child(json.loads(sys.stdin.read()))
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")

    def run(url: str, database: dict[str, str]) -> dict[str, Any]:
        tmp = tempfile.mkdtemp(prefix="mp113c-")
        try:
            os.mkdir(tmp + "/config")
            env = {"PATH": workflow.BASE_PATH, "HOME": tmp, "TZ": workflow.TIMEZONE, "CONFIG_DIR": tmp + "/config",
                   "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8", **database}
            process = subprocess.run(
                [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child",
                 "--python-repo", python_repo],
                input=json.dumps({"python_repo": python_repo, "db_url": url, "scenarios": SCENARIOS}),
                env=env, cwd=tmp, capture_output=True, text=True, check=False)
            if process.returncode != 0:
                raise SystemExit(f"子进程失败：\n{process.stderr[-8000:]}")
            return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
        finally:
            shutil.rmtree(tmp)

    document = tasks._with_database(args.pg_url, args.pg_prefix, run)
    events = [event["op"] for scenario in document["scenarios"] for step in scenario["steps"]
              for event in step["events"]]
    counts = {"scenarios": len(document["scenarios"]), **{op: events.count(op) for op in ("notify", "release", "scrape")}}
    meta = {**workflow._meta(python_repo, counts), "generator": GENERATOR}
    workflow._write(Path(args.output_dir) / "transfer_scrape.json", {"meta": meta, **document})
    print(f"{counts['scenarios']} 个场景：成功通知 {counts['notify']} 次，批次释放 {counts['release']} 次，"
          f"刮削事件 {counts['scrape']} 个，已输出到 {args.output_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
