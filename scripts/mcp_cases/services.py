"""``downloader_operation`` 与 ``mediaserver_operation``：运行 Python 版两个 Skill 脚本的命令入口。

配置换成每个用例自带的一份，服务端是 qBittorrent 与 Emby 契约导出用的模拟服务；每个用例重新连接。
"""

import base64
import contextlib
import io
import json
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

from mcp_export import load, write_ordered

NEEDS_DATABASE = False

H1, H2, H3, H4 = ("1" * 40, "2" * 40, "3" * 40, "4" * 40)
QB = {"host": "http://127.0.0.1:<port>", "username": "admin", "password": "test-password"}
EMBY = {"host": "http://127.0.0.1:<port>", "apikey": "emby-test-api-key-0000", "play_host": "http://127.0.0.1:<port>/play"}


def conf(name: str = "主", kind: str = "qbittorrent", config: dict[str, Any] | None = None, **extra: Any) -> dict[str, Any]:
    base = QB if kind == "qbittorrent" else EMBY
    return {"name": name, "type": kind, "config": dict(base if config is None else config), "enabled": True, **extra}


def text(status: int = 200, body: str = "") -> dict[str, Any]:
    return {"status": status, "type": "text", "body": body}


def reply(body: Any) -> dict[str, Any]:
    return {"status": 200, "type": "json", "body": body}


def case(action: str, arguments: dict[str, Any] | None = None, *, name: str | None = None, configs: list[dict[str, Any]] | None = None,
         version: str = "v50", scripted: dict[str, list[Any]] | None = None, routes: dict[str, Any] | None = None) -> dict[str, Any]:
    result: dict[str, Any] = {"selector": name, "action": action, "arguments": arguments or {}}
    if configs is not None:
        result["configs"] = configs
    result["mock"] = {"version": version, "scripted": scripted or {}, "routes": routes or {}}
    return result


def downloader_cases() -> list[dict[str, Any]]:
    many = [conf("甲", default=True), conf("乙"), conf("停用", enabled=False), conf("别的", "transmission", {"host": "x"})]
    result = [
        # 实例选择
        case("instances.list", configs=[*many, conf("映射", path_mapping=[["/a", "/b"], ["/c", "/d"]])]), case("instances.list", configs=[]), case("instances.list", {"x": 1, "a": 2}),
        case("capabilities.list"), case("capabilities.list", {"action_name": "tasks.peers"}), case("capabilities.list", {"action_name": "missing"}), case("capabilities.list", {"action_name": ""}),
        case("capabilities.list", name="主"), case("capabilities.list", name="缺少"), case("capabilities.list", name="别的", configs=many),
        case("capabilities.list", {"action_name": "tasks.peers"}, name="别的", configs=many),
        case("session.stats", configs=many), case("session.stats", name="乙", configs=many), case("session.stats", name="停用", configs=many), case("session.stats", name="别的", configs=many),
        case("session.stats", name="主 "), case("session.stats", name=""), case("session.stats", configs=[]), case("session.stats", configs=[conf("甲"), conf("乙")]),
        case("session.stats", configs=[conf("甲", default=True), conf("乙", default=True)]), case("session.stats", configs=[conf("甲", kind="qbittorrent", enabled=False)]),
        case("session.stats", configs=[conf(config={"host": "http://127.0.0.1:<closed_port>", "username": "admin", "password": "x"})]),
        case("session.stats", configs=[conf(config={**QB, "password": "wrong"})]), case("missing"), case("TASKS.LIST"),
        # 查询
        case("tasks.list"), case("tasks.list", {"limit": 2}), case("tasks.list", {"offset": 1, "limit": 1}), case("tasks.list", {"offset": -5, "limit": 0}), case("tasks.list", {"offset": 99, "limit": 999}),
        case("tasks.list", {"offset": None}), case("tasks.list", {"task_id": H1}), case("tasks.list", {"task_ids": [H1, H3]}), case("tasks.list", {"task_ids": None, "task_id": H1}),
        case("tasks.list", {"status": "completed"}), case("tasks.list", {"tags": "TV"}), case("tasks.list", {"tags": ["TV", "MOVIEPILOT"]}), case("tasks.list", {"tags": 1, "limit": "x", "y": 1}),
        case("tasks.list", scripted={"/api/v2/torrents/info": [text(500, "x")] * 5}), case("tasks.files", {"task_id": H3}), case("tasks.files", {"task_id": H3, "offset": 1, "limit": 1}),
        case("tasks.files", {"task_id": H2}), case("tasks.files"), case("tasks.files", {"task_id": ""}), case("tasks.trackers", {"task_id": H1}), case("tasks.trackers", {"task_id": 1}),
        case("tasks.trackers", {"task_id": H1}, scripted={"/api/v2/torrents/trackers": [text(404, "x")]}),
        case("tasks.tags.get", {"task_id": H1}), case("tasks.tags.get", {"task_id": "0" * 40}), case("tasks.tags.get", {"task_id": H4}, version="v4"),
        case("tasks.peers", {"task_id": H1}, scripted={"/api/v2/sync/torrentPeers": [reply({"full_update": True, "rid": 1, "peers": {"192.0.2.1:6881": {
            "ip": "192.0.2.1", "client": "qB", "progress": 0.5, "_x": 1, "Token": "t", "nested": {"a": {"b": {"c": {"d": [1]}}}}}}, "peers_removed": ["a"]})]}),
        case("tasks.peers", {"task_id": H1}, scripted={"/api/v2/sync/torrentPeers": [text(404, "missing")]}), case("tasks.peers", {"task_id": H1}, scripted={"/api/v2/sync/torrentPeers": [text(200, "x")]}),
        # 单个或多个任务
        *(case(action, {"task_id": H1}) for action in ("tasks.start", "tasks.stop", "tasks.delete", "tasks.recheck")),
        *(case(action, {"task_ids": [H1, H2]}, version="v4") for action in ("tasks.start", "tasks.stop", "tasks.recheck")),
        case("tasks.delete", {"task_ids": [H1, H2], "delete_files": True}), case("tasks.delete", {"task_id": "all"}), case("tasks.start"), case("tasks.start", {"task_id": H1, "task_ids": [H2]}),
        case("tasks.start", {"task_id": "", "task_ids": [H2]}), case("tasks.start", {"task_ids": [" ", ""]}), case("tasks.start", {"task_id": "  "}), case("tasks.start", {"task_ids": [H1, 2]}), case("tasks.start", {"task_ids": H1}),
        case("tasks.start", {"task_ids": None, "task_id": H1}), case("tasks.stop", {"task_id": H1}, scripted={"/api/v2/torrents/stop": [text(500, "x")]}),
        case("tasks.reannounce", {"task_id": H1}, scripted={"/api/v2/torrents/reannounce": [text()]}), case("tasks.reannounce", {"task_ids": [H1, H2]}, scripted={"/api/v2/torrents/reannounce": [text(409, "x")]}),
        *(case("tasks.queue.move", {"task_ids": [H1, H2], "position": position}, scripted={f"/api/v2/torrents/{name}": [text()]})
          for position, name in (("top", "topPrio"), ("up", "increasePrio"), ("down", "decreasePrio"), ("bottom", "bottomPrio"))),
        case("tasks.queue.move", {"task_id": H1, "position": "top"}, scripted={"/api/v2/torrents/topPrio": [text(409, "Torrent queueing must be enabled")]}),
        case("tasks.queue.move", {"task_id": H1, "position": "TOP"}), case("tasks.queue.move", {"task_id": H1}), case("tasks.force_start.set", {"task_id": H1, "enabled": True}),
        case("tasks.force_start.set", {"task_ids": [H1], "enabled": False}), case("tasks.force_start.set", {"task_id": H1}), case("tasks.force_start.set", {"task_id": H1, "enabled": 1}),
        # 修改
        case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [0, 2], "unwanted_file_ids": [1]}), case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [1]}),
        case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": None, "unwanted_file_ids": [1]}), case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [], "unwanted_file_ids": []}),
        case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [1], "unwanted_file_ids": [2, 1]}), case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [True], "unwanted_file_ids": [1]}),
        case("tasks.files.selection.set", {"task_id": H3, "wanted_file_ids": [1], "unwanted_file_ids": [2]}, scripted={"/api/v2/torrents/filePrio": [text(), text(409, "x")]}),
        case("tasks.properties.set", {"task_id": H2, "upload_limit": 100, "download_limit": 1.5}), case("tasks.properties.set", {"task_id": H2, "ratio_limit": 2.5, "seeding_time_limit": 60}),
        case("tasks.properties.set", {"task_id": H2, "upload_limit": 0}), case("tasks.properties.set", {"task_id": H2}), case("tasks.properties.set", {"task_id": H2, "seeding_time_limit": 1.5, "ratio_limit": True}),
        case("tasks.location.set", {"task_id": H1, "location": "/新 位置"}), case("tasks.location.set", {"task_id": H1, "location": "/x"}, scripted={"/api/v2/torrents/setLocation": [text(403, "x")]}),
        case("tasks.category.set", {"task_id": H1, "category": "电影"}), case("tasks.category.set", {"task_id": H1, "category": "电影"}, scripted={"/api/v2/torrents/setCategory": [text(409, "x")]}),
        case("tasks.tags.set", {"task_id": H1, "tags": ["甲", "b"]}), case("tasks.tags.set", {"task_ids": [H1, H2], "tags": ["a"]}), case("tasks.tags.set", {"task_id": H1, "tags": []}), case("tasks.tags.set", {"task_id": H1, "tags": "a"}),
        case("tasks.trackers.update", {"task_id": H1, "trackers": ["https://a.example/announce", "https://b.example/announce"]}), case("tasks.trackers.update", {"task_id": H1}),
        # 直接添加
        case("tasks.add.direct", {"content": "magnet:?xt=urn:btih:" + "a" * 40}), case("tasks.add.direct", {"content": "https://example.org/a.torrent", "paused": True, "download_dir": "/下载", "tags": ["甲", "b"], "category": "电影"}),
        case("tasks.add.direct", {"content": "magnet:?xt=urn:btih:" + "a" * 40, "tags": ["a"]}, version="v4"), case("tasks.add.direct", {"content": "magnet:?x"}, scripted={"/api/v2/torrents/add": [text(200, "Fails.")]}),
        case("tasks.add.direct", {"content": "magnet:?x"}, scripted={"/api/v2/torrents/add": [text(415, "x")]}), case("tasks.add.direct"), case("tasks.add.direct", {"content": "<torrent>", "torrent_file": True}),
        case("tasks.add.direct", {"content": "<missing>", "torrent_file": True}),
        # 会话
        case("session.speed_limits.get"), case("session.speed_limits.set", {"download_limit": 100, "upload_limit": 0}), case("session.speed_limits.set", {"download_limit": 1.5}), case("session.speed_limits.set"),
        case("session.speed_limits.set", {"upload_limit": "1"}), case("session.content_layout"),
        case("session.content_layout", scripted={"/api/v2/app/preferences": [reply({"torrent_content_layout": "Subfolder"})]}),
        case("session.stats", scripted={"/api/v2/transfer/info": [text(500, "x")]}),
    ]
    for item in result:
        item.setdefault("configs", [conf()])
    return result


def mediaserver_cases() -> list[dict[str, Any]]:
    many = [conf("甲", "emby"), conf("乙", "emby", sync_libraries=["3"]), conf("停用", "emby", enabled=False), conf("别的", "plex", {"host": "x"})]
    sessions = [{"Id": "s1", "UserName": "admin", "Client": "Web", "DeviceId": "d", "AccessToken": "x", "NowPlayingItem": {"Name": "流浪地球"}}]
    query = {"fields": ["identity", "user_state"]}
    result = [
        case("instances.list", configs=many), case("instances.list", configs=[]), case("capabilities.list"), case("capabilities.list", {"action_name": "library.scan"}), case("capabilities.list", {"action_name": "x"}),
        case("capabilities.list", name="别的", configs=many), case("capabilities.list", {"action_name": "library.scan"}, name="别的", configs=many), case("capabilities.list", name="缺少"),
        case("server.statistics"), case("server.statistics", configs=many), case("server.statistics", name="甲", configs=many), case("server.statistics", name="别的", configs=many), case("server.statistics", name="停用", configs=many),
        case("server.statistics", configs=[]), case("server.statistics", configs=[conf("主", "emby", {**EMBY, "host": "http://127.0.0.1:<closed_port>"})]), case("server.statistics", routes={"GET /emby/Items/Counts": text(500, "x")}),
        case("missing"), case("server.users.count"), case("server.users.count", {"b": 1, "a": 2}), case("server.user.library_folders"),
        case("libraries.list"), case("libraries.list", {"username": "family"}), case("libraries.list", {"hidden": True}, name="乙", configs=many), case("libraries.list", {"hidden": True, "query": {}}),
        case("libraries.list", {"query": {"fields": []}}), case("libraries.list", {"query": {"fields": None}}), case("libraries.list", {"query": query, "hidden": "x"}),
        case("libraries.list", {"query": {"fields": ["x"]}}), case("libraries.list", {"query": {"x": 1}}), case("libraries.list", {"query": {"fields": "external_ids"}}), case("libraries.list", {"query": []}),
        case("items.list", {"parent": "3"}), case("items.list", {"parent": 3, "limit": 1, "offset": 1}), case("items.list", {"parent": "3", "limit": 999}), case("items.list", {"parent": "3", "query": query}), case("items.list"),
        case("items.list", {"parent": ""}), case("items.list", {"parent": 0}), case("items.list", {"parent": "broken"}), case("items.list", {"parent": "empty"}), case("items.list", {"parent": "3", "limit": None}),
        case("items.count", {"parent": "3"}), case("items.count", {"parent": 5}), case("items.count", {"parent": "7"}), case("items.count"),
        case("items.detail", {"item_id": "1001"}), case("items.detail", {"item_id": "404"}), case("items.detail", {"item_id": "2001", "query": {"fields": []}}), case("items.detail"), case("items.detail", {"item_id": 1001}),
        case("items.movies.search", {"title": "流浪地球"}), case("items.movies.search", {"title": "流浪地球", "year": "2019"}), case("items.movies.search", {"title": "流浪地球", "year": 2019, "query": query}),
        case("items.movies.search", {"title": "没有"}), case("items.movies.search"), case("items.season_episodes", {"title": "三体", "year": "2023"}), case("items.season_episodes", {"item_id": "2001"}),
        case("items.season_episodes", {"item_id": "2001", "season": 1}), case("items.season_episodes", {"title": "没有"}), case("items.season_episodes", {"season": 1}), case("items.season_episodes", {"item_id": "2001", "season": "1"}),
        case("activity.latest"), case("activity.latest", {"limit": 2, "username": "admin"}), case("activity.latest", {"username": "family", "query": query}), case("activity.latest", {"limit": 0}),
        case("activity.resume"), case("activity.resume", {"limit": 1}), case("activity.resume", {"username": "missing"}),
        case("playback.sessions", routes={"GET /emby/Sessions": reply(sessions)}), case("playback.sessions", routes={"GET /emby/Sessions": text(500, "x")}), case("playback.sessions", routes={"GET /emby/Sessions": text(200, "x")}),
        case("library.scan"), case("library.scan", routes={"POST /emby/Library/Refresh": text(500, "x")}),
        case("metadata.refresh", {"items": [{"title": "三体", "year": 2023, "type": "电视剧", "target_path": "/media/tv/三体 (2023)"}]}),
        case("metadata.refresh", {"items": [{"title": "流浪地球", "year": "2019", "type": "电影", "category": "电影", "target_path": "/media/movies/x"}, {"title": "没有", "type": "电影", "target_path": "/没有"}]}),
        case("metadata.refresh", {"items": []}), case("metadata.refresh"), case("metadata.refresh", {"items": [1]}), case("metadata.refresh", {"items": [{}]}),
        case("metadata.refresh", {"items": [{"x": 1, "a": 1, "type": "动漫", "title": 1, "category": 2, "target_path": 3, "year": 1.5}, {"year": True}]}),
        case("metadata.refresh", {"items": [{"title": "三体", "year": "2023", "type": "电视剧", "target_path": "/media/tv/三体"}]}, routes={"POST /emby/Items/2001/Refresh": text(500, "x"), "POST /emby/Library/Refresh": text(500, "x")}),
    ]
    for item in result:
        item.setdefault("configs", [conf(kind="emby")])
    return result


def run(module: Any, option: str, item: dict[str, Any], replace: Any) -> dict[str, Any]:
    argv = ["skill", "call", "--action", item["action"], "--arguments", json.dumps(replace(item["arguments"]))]
    if item["selector"] is not None:
        argv += [option, item["selector"]]
    out, original = io.StringIO(), sys.argv
    sys.argv = argv
    try:
        with contextlib.redirect_stdout(out):
            module.main()
    finally:
        sys.argv = original
    result = json.loads(out.getvalue())
    if result.get("error_type") == "ValidationError":
        result["message"] = "<pydantic>"
    return result


def export(payload: dict[str, Any]) -> dict[str, Any]:
    transfer = load("export_user_contract").transfer
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from app.schemas.system import DownloaderConf, MediaServerConf

    root = Path(payload["python_repo"])
    folder = Path(tempfile.mkdtemp(prefix="mcp-services-"))
    qbittorrent, emby = load("export_qbittorrent_contract"), load("export_emby_contract")
    torrent = folder / "a.torrent"
    torrent.write_bytes(qbittorrent.TORRENT_BYTES)
    qbittorrent._patch_sleep([])  # noqa: SLF001
    emby._patch_settings({"SUPERUSER": "admin"})  # noqa: SLF001
    result: dict[str, Any] = {"torrent": base64.b64encode(qbittorrent.TORRENT_BYTES).decode()}
    parts = (("downloader", "--client", DownloaderConf, qbittorrent, downloader_cases()), ("mediaserver", "--server", MediaServerConf, emby, mediaserver_cases()))
    for name, option, model, source, cases in parts:
        module = load(f"mp-{name}", root / f"skills/{name}-operation/scripts")
        steps = []
        for item in cases:
            mock = item.pop("mock")
            recorder = source._Recorder()  # noqa: SLF001
            if name == "downloader":
                profile = {**(qbittorrent.PROFILE_V4 if mock["version"] == "v4" else qbittorrent.PROFILE_V50), "scripted": mock["scripted"]}
            else:
                profile = {**emby.BASE_ROUTES, **mock["routes"]}
            server, port = source._start_mock(profile, recorder)  # noqa: SLF001
            closed = source._closed_port()  # noqa: SLF001

            def replace(value: Any, port: int = port, closed: int = closed, source: Any = source) -> Any:
                value = source._substitute(value, port, closed)  # noqa: SLF001
                if isinstance(value, dict):
                    files = {"<torrent>": str(torrent), "<missing>": str(folder / "missing")}
                    return {key: files.get(item, item) if isinstance(item, str) else item for key, item in value.items()}
                return value

            configs = [model(**source._substitute(config, port, closed)) for config in item["configs"]]  # noqa: SLF001
            module._load_configs = lambda configs=configs: configs  # noqa: SLF001
            try:
                output = run(module, option, item, replace)
            finally:
                server.shutdown()
                server.server_close()
            exchanges = [{key: value for key, value in exchange.items() if key != "step"} for exchange in recorder.exchanges]
            steps.append(source._normalize({**item, "result": output, "exchanges": exchanges}, port, closed))  # noqa: SLF001
        result[name] = steps
    shutil.rmtree(folder)
    return result


def summary(document: dict[str, Any]) -> dict[str, int]:
    return {name: len(document[name]) for name in ("downloader", "mediaserver")}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    write_ordered(folder / "services.json", {"meta": meta, **document})
    return True
