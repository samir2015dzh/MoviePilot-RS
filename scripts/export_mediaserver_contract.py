#!/usr/bin/env python3
"""
从 Python 版导出媒体服务器接入契约（工单 #76）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 Emby：

    /path/to/MoviePilot/.venv/bin/python scripts/export_mediaserver_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/mediaserver \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：``MediaServerChain``、``DownloadChain.get_no_exists_info``、``EmbyModule``、``FileManagerModule`` 本地媒体库
检查、``ModuleInvocationDispatcher``（按优先级分派两个模块）、``TransactionalMediaServerRepository`` 与
``app/api/endpoints/mediaserver.py``。Emby 用 ``export_emby_contract.py`` 的本机回环模拟服务，凭据是固定的假值；数据库是
一次性库；本地媒体库是临时目录。按来源编号识别换成查表。

输出：

- ``units.json``：图片地址签名、条目类型归一、按服务器登记的周期任务。
- ``sync.json``：每个场景执行一到多轮 ``sync``，记录进度、请求与条目表快照。``stop_after`` 为第几次进度后置停止标志。
- ``existence.json``：``media_exists``（宽松与严格）的结果，含本地媒体库目录树。
- ``api.json``：``/mediaserver`` 8 个接口的请求与响应。

规范化：Emby 端口写成 ``<port>``、关闭端口写成 ``<closed_port>``、临时根目录写成 ``<root>``；图片签名覆盖了端口，核对后改成
对占位地址的签名。本地目录的列举顺序固定为目录
在前、同类按路径字节序（Python 取决于文件系统）。Python 内部异常的文本不属于契约，写成 ``<内部异常>``。重复导出逐字节一致。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import sys
import tempfile
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_mediaserver_contract.py"
SCRIPTS = Path(__file__).resolve().parent
SECRET = "contract-resource-secret-key-000000000000"
INTERNAL = "<内部异常>"


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


emby = _load("export_emby_contract")
site_contract = _load("export_site_contract")
transfer = site_contract.transfer

PRINCIPALS = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}},
    "family": {"id": 2, "name": "family", "is_superuser": False, "permissions": {}},
}

UA, ADMIN = emby.UA, emby.ADMIN_ID
_json, _lib_items, _episode, _movie = emby._json, emby._lib_items, emby._episode, emby._movie  # noqa: SLF001


def server(name: str = "家里", **overrides: Any) -> dict[str, Any]:
    """一条 ``MediaServers`` 配置。"""
    return {"name": name, "type": "emby", "enabled": True, "config": dict(emby.BASE_CONFIG), "sync_libraries": ["all"],
            **overrides}


DOWN = {"host": "http://127.0.0.1:<closed_port>", "apikey": emby.APIKEY}

# ---------------------------------------------------------------------------
# 单元
# ---------------------------------------------------------------------------
SIGN_INPUTS = [
    "", "http://emby.example:8096/Items/1/Images/Primary", "https://emby.example/Items/1/Images/Primary?tag=a&b=1",
    "https://example.org/a#old", "https://example.org", "https://example.org/?", "https://example.org/a;p?q#f",
    "HTTPS://Example.org/A", "http://例子.example/图片.jpg?名=值", "/relative/a.jpg", "ftp://example.org/a", "http:///x",
    "data:image/png;base64,AAAA", "https://u:p@example.org:8443/a b", "https://[::1]:80/a",
]
TYPE_INPUTS = [None, "", "Movie", "电影", "电视剧", " TV ", "Series", "SHOW", "tvshow", "Video"]
SCHEDULE_INPUTS = [
    {"default": 6, "configs": [
        {"name": "default", "type": "emby", "enabled": True}, {"name": "custom", "type": "emby", "enabled": True, "sync_interval": 12},
        {"name": "off", "type": "emby", "enabled": True, "sync_interval": 0},
        {"name": "negative", "type": "emby", "enabled": True, "sync_interval": -1},
        {"name": "disabled", "type": "emby", "enabled": False, "sync_interval": 3},
        {"name": "", "type": "emby", "enabled": True}, {"name": "无类型", "enabled": True},
        {"name": "My Plex", "type": "plex", "enabled": True, "sync_interval": 8},
        {"name": "custom", "type": "emby", "enabled": True, "sync_interval": 3}]},
    {"default": 0, "configs": [{"name": "a", "type": "emby", "enabled": True},
                               {"name": "b", "type": "emby", "enabled": True, "sync_interval": 1}]},
    {"default": 6, "configs": None},
]

# ---------------------------------------------------------------------------
# 同步
# ---------------------------------------------------------------------------
TV_ITEMS = [emby.SERIES, {**emby.SERIES_2024, "Name": None}]


def rows_sql(*rows: dict[str, Any]) -> list[str]:
    """条目缓存的预置行。"""
    out = []
    for row in rows:
        cols = ", ".join(row)
        vals = ", ".join("NULL" if v is None else "'" + str(v).replace("'", "''") + "'" for v in row.values())
        out.append(f"INSERT INTO mediaserveritem ({cols}) VALUES ({vals})")
    return out


OLD = "2020-01-01 00:00:00.000000"
OLD_ROWS = rows_sql(
    {"server": "家里", "library": "3", "item_id": "1001", "item_type": "电影", "title": "旧标题", "seasoninfo": "{}", "lst_mod_date": OLD},
    {"server": "家里", "library": "3", "item_id": "gone", "item_type": "电影", "title": "已删除", "seasoninfo": "{}", "lst_mod_date": OLD},
    {"server": "家里", "item_id": "nodate", "title": "没有时间"},
    {"server": "旧服务器", "item_id": "x", "title": "已移除的服务器", "lst_mod_date": OLD},
    {"server": None, "item_id": "y", "title": "没有服务器"},
)
KNOWN_ROUTES = {
    f"GET {UA}?Limit=0&ParentId=3": _json({"Items": [], "TotalRecordCount": 4}),
    f"GET {UA}?Limit=0&ParentId=4": _json({"Items": [], "TotalRecordCount": 2}),
    f"GET {UA}?ParentId=4": _json(_lib_items(TV_ITEMS)),
}


def sync_scenarios() -> list[dict[str, Any]]:
    def one(name: str, configs: Any, *runs: dict[str, Any], routes: Any = None, seed: Any = ()) -> dict[str, Any]:
        return {"name": name, "configs": configs, "routes": routes or {}, "seed": list(seed), "runs": list(runs) or [{}]}

    return [
        one("not_configured", None, seed=OLD_ROWS),
        one("empty_list", [], seed=OLD_ROWS),
        one("only_disabled", [server(enabled=False)], {}, {"server": "家里"}, seed=OLD_ROWS),
        one("unknown_counts_all_libraries", [server()], seed=OLD_ROWS, routes={
            f"GET {UA}?ParentId=4": _json(_lib_items(TV_ITEMS)), f"GET {UA}?ParentId=5": _json(_lib_items([])),
            f"GET {UA}?ParentId=6": _json(_lib_items([])), f"GET {UA}?ParentId=7": _json(_lib_items([]))}),
        one("known_counts", [server(sync_libraries=["3", "4"])], {}, {}, routes=KNOWN_ROUTES, seed=OLD_ROWS),
        one("more_items_than_counted", [server(sync_libraries=["3"])], routes={
            f"GET {UA}?Limit=0&ParentId=3": _json({"Items": [], "TotalRecordCount": 2})}),
        one("zero_counts", [server(sync_libraries=["3"])], routes={
            f"GET {UA}?Limit=0&ParentId=3": _json({"Items": [], "TotalRecordCount": 0})}),
        one("no_library_selected", [server(sync_libraries=["不存在"])], seed=OLD_ROWS),
        one("empty_selection_means_all", [server(sync_libraries=[])], routes={
            f"GET /emby/Users/{ADMIN}/Views": _json({"Items": emby.VIEWS["Items"][:1]})}),
        one("two_servers", [server(sync_libraries=["3"]), server("停用", enabled=False), server("书房", sync_libraries=["4"])],
            {}, {"server": "书房"}, {"server": "不存在"}, {"server": "停用"}, {"server": ""}, routes=KNOWN_ROUTES),
        one("unreachable_server_is_skipped", [server("离线", config=DOWN), server(sync_libraries=["3"])], routes=KNOWN_ROUTES,
            seed=rows_sql({"server": "离线", "item_id": "keep", "title": "保留", "lst_mod_date": OLD})),
        one("unsupported_type_is_skipped", [server("别的", type="plex"), server(sync_libraries=["3"])], routes=KNOWN_ROUTES,
            seed=rows_sql({"server": "别的", "item_id": "keep", "title": "保留", "lst_mod_date": OLD})),
        one("no_libraries", [server()], routes={f"GET /emby/Users/{ADMIN}/Views": _json({"Items": []})}, seed=OLD_ROWS),
        one("views_fail", [server()], routes={f"GET /emby/Users/{ADMIN}/Views": emby.SERVER_ERROR}, seed=OLD_ROWS),
        one("library_read_fails", [server(sync_libraries=["3", "4"])], seed=OLD_ROWS, routes={
            **KNOWN_ROUTES, f"GET {UA}?ParentId=4": emby.SERVER_ERROR}),
        one("subfolder_read_fails", [server(sync_libraries=["3"])], seed=OLD_ROWS, routes={
            **KNOWN_ROUTES, f"GET {UA}?ParentId=301": emby.SERVER_ERROR}),
        one("episodes_fail", [server(sync_libraries=["4"])], routes={
            **KNOWN_ROUTES, "GET /emby/Shows/2001/Episodes": emby.SERVER_ERROR}),
        one("stopped_midway", [server(sync_libraries=["3", "4"])], {"stop_after": 4}, routes=KNOWN_ROUTES, seed=OLD_ROWS),
        one("stopped_after_last_item", [server(sync_libraries=["4"]), server("书房", sync_libraries=["4"])], {"stop_after": 5},
            routes=KNOWN_ROUTES, seed=OLD_ROWS),
        one("duplicate_names", [server(sync_libraries=["3"]), server(sync_libraries=["4"]), server("", sync_libraries=["3"])],
            routes=KNOWN_ROUTES),
    ]


# ---------------------------------------------------------------------------
# 存在性
# ---------------------------------------------------------------------------
def library_dir(path: str = "<root>/tv", **overrides: Any) -> dict[str, Any]:
    """一条整理目录配置。"""
    return {"name": path, "priority": 1, "storage": "local", "download_path": "<root>/downloads", "library_storage": "local",
            "library_path": path, "media_type": "", "media_category": "", "library_type_folder": False,
            "library_category_folder": False, **overrides}


MOVIE = {"type": "电影", "title": "流浪地球", "year": "2019", "media_source": "themoviedb", "media_id": "535167"}
TV = {"type": "电视剧", "title": "三体", "year": "2023", "media_source": "themoviedb", "media_id": "108545"}
LOCAL_MOVIE = {"type": "电影", "title": "本地电影", "year": "2020", "media_source": "themoviedb", "media_id": "700"}
LOCAL_TV = {"type": "电视剧", "title": "本地剧", "year": "2021", "media_source": "themoviedb", "media_id": "701"}
TREE = [
    "movies/本地电影 (2020)/本地电影 (2020) - 1080p.mkv", "movies/本地电影 (2020)/poster.jpg",
    "movies/只有图片 (2020)/poster.jpg", "movies/空目录 (2020)/",
    "tv/本地剧 (2021)/Season 1/本地剧 - S01E01 - 第 1 集.mkv", "tv/本地剧 (2021)/Season 1/本地剧 - S01E02-E03.MKV",
    "tv/本地剧 (2021)/Season 1/本地剧 - S01E02.mp4", "tv/本地剧 (2021)/Season 1/本地剧 - S01E01.nfo",
    "tv/本地剧 (2021)/Season 2/本地剧 - S02E05.ts", "tv/本地剧 (2021)/Specials/本地剧 - S00E01.mkv",
    "tv/本地剧 (2021)/本地剧 - E09.mkv", "tv/本地剧 (2021)/花絮.mkv", "tv/无集号 (2021)/花絮.mkv",
    "more/本地剧 (2021)/Season 1/本地剧 - S01E07.mkv", "more/本地剧 (2021)/Season 3/本地剧 - S03E01.mkv",
    "typed/电影/本地电影 (2020)/本地电影.mkv", "typed/电视剧/本地剧 (2021)/Season 4/本地剧 - S04E04.mkv",
]
MOVIES = library_dir("<root>/movies")
SHOWS = library_dir("<root>/tv")
SERIES_FAIL = {"GET /emby/Items?IncludeItemTypes=Series&SearchTerm=三体": emby.SERVER_ERROR,
               "GET /emby/Items?IncludeItemTypes=Series": emby.SERVER_ERROR}


def existence_scenarios() -> list[dict[str, Any]]:
    def one(name: str, configs: Any, directories: Any, *calls: dict[str, Any], **extra: Any) -> dict[str, Any]:
        return {"name": name, "configs": configs, "directories": directories, "routes": extra.pop("routes", {}),
                "settings": extra, "calls": list(calls)}

    both = [MOVIES, SHOWS]
    local = [{"media": LOCAL_MOVIE}, {"media": LOCAL_TV}, {"media": {**LOCAL_TV, "title": "无集号"}},
             {"media": {**LOCAL_MOVIE, "title": "只有图片"}}, {"media": {**LOCAL_MOVIE, "title": "空目录"}},
             {"media": {**LOCAL_MOVIE, "title": "没有"}}]
    return [
        one("emby_first", [server()], both, {"media": MOVIE}, {"media": TV}, {"media": TV, "server": "家里"},
            {"media": TV, "server": "家里", "itemid": "2001"}, {"media": {**TV, "season": 1}}, {"media": TV, "server": "不存在"}),
        one("emby_miss_uses_local", [server()], both, *local, {"media": LOCAL_TV, "server": "家里"},
            {"media": LOCAL_MOVIE, "server": "家里"}, {"media": LOCAL_TV, "raise": True}),
        one("local_only", [], both, *local, {"media": LOCAL_TV, "server": "家里"}, {"media": {**LOCAL_TV, "year": None}},
            {"media": {**LOCAL_TV, "type": "系列"}}, {"media": {**LOCAL_TV, "type": None}}, {"media": {"type": "电影"}}),
        one("local_disabled", [], both, {"media": LOCAL_MOVIE}, {"media": LOCAL_TV}, LOCAL_EXISTS_SEARCH=False),
        one("no_directories", [], [], {"media": LOCAL_MOVIE}),
        one("directory_options", [], [
            library_dir("<root>/more", priority=5), library_dir("<root>/tv", priority=2),
            library_dir("<root>/typed", priority=1, library_type_folder=True), library_dir("<root>/missing"),
            library_dir("", priority=0), library_dir("<root>/movies", library_storage="")],
            {"media": LOCAL_TV}, {"media": LOCAL_MOVIE}),
        one("typed_directory", [], [library_dir("<root>/typed", library_type_folder=True, media_type="电视剧")],
            {"media": LOCAL_TV}, {"media": LOCAL_MOVIE}),
        one("query_failure", [server()], both, {"media": TV}, {"media": TV, "raise": True}, {"media": LOCAL_TV},
            {"media": LOCAL_TV, "raise": True}, {"media": LOCAL_TV, "raise": True, "server": "家里"}, routes=SERIES_FAIL),
        one("offline_server", [server("离线", config=DOWN)], both, {"media": LOCAL_TV}, {"media": LOCAL_TV, "raise": True}),
        one("two_servers", [server("离线", config=DOWN), server()], both, {"media": TV}, {"media": MOVIE}),
        one("flat_format", [], both, {"media": LOCAL_MOVIE}, {"media": LOCAL_TV},
            MOVIE_RENAME_FORMAT="{{title}} ({{year}}){{fileExt}}", TV_RENAME_FORMAT="{{title}} - {{season_episode}}{{fileExt}}"),
        one("nested_format", [], [library_dir("<root>/typed")], {"media": LOCAL_MOVIE}, {"media": LOCAL_TV},
            MOVIE_RENAME_FORMAT="{{type}}/{{title}} ({{year}})/{{title}}{{fileExt}}",
            TV_RENAME_FORMAT="{{type}}/{{title}} ({{year}})/Season {{season}}/{{title}} - {{season_episode}}{{fileExt}}"),
        one("format_escapes_library", [], both, {"media": LOCAL_MOVIE}, MOVIE_RENAME_FORMAT="../{{title}}/{{title}}{{fileExt}}"),
    ]


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
ITEM_ROWS = rows_sql(
    {"server": "家里", "library": "3", "item_id": "1001", "item_type": "电影", "title": "流浪地球", "year": "2019",
     "media_source": "themoviedb", "media_id": "535167", "seasoninfo": "{}"},
    {"server": "家里", "library": "4", "item_id": "2001", "item_type": "电视剧", "title": "三体", "year": "2023",
     "media_source": "themoviedb", "media_id": "108545", "seasoninfo": '{"1": [1, 2], "0": [1]}'},
    {"server": "书房", "item_id": "3001", "item_type": None, "title": "无类型", "year": "2000", "media_source": "imdb",
     "media_id": "tt1", "seasoninfo": None},
    {"server": None, "item_id": "4001", "item_type": "电影", "title": "无服务器", "year": "2001"},
)
TMDB_TV = {"type": "电视剧", "title": "三体", "year": "2023", "media_source": "themoviedb", "media_id": "108545",
           "seasons": {"0": [1], "1": [1, 2, 3, 4, 5, 6, 7, 8], "2": [1, 2, 3]}}
MEDIA = {"themoviedb:108545": TMDB_TV,
         "themoviedb:701": {**LOCAL_TV, "seasons": {"1": [1, 2, 3, 4], "2": [5]}}}


def req(method: str, path: str, user: str = "admin", **rest: Any) -> dict[str, Any]:
    """一次请求；关键字 ``query``/``body``/``raw``。"""
    return {"method": method, "path": f"/mediaserver/{path}", "user": user, **rest}


def get(path: str, user: str = "admin", **query: Any) -> dict[str, Any]:
    return req("GET", path, user, query={k: str(v) for k, v in query.items()})


def post(path: str, body: Any, **query: Any) -> dict[str, Any]:
    return req("POST", path, body=body, **({"query": {k: str(v) for k, v in query.items()}} if query else {}))


def api_scenarios() -> list[dict[str, Any]]:
    one_server = [server()]
    many = [{"Id": f"m{i}", "Type": "Movie", "Name": f"电影 {i}", "Path": "/media/movies/a.mkv"} for i in range(6)]
    seasons = [{"season": 1}, {"season": 0}, {"season": 9}]
    return [
        {"name": "clients", "configs": [server(), server("停用", enabled=False), server("别的", type="plex"), {"enabled": True},
                                        {"name": "真值", "type": "jellyfin", "enabled": 1}],
         "requests": [get("clients"), get("clients", "family", page=1, count=2), get("clients", page=2, count=2),
                      get("clients", page=0), get("clients", page="x")]},
        {"name": "clients_not_configured", "configs": None, "requests": [get("clients")]},
        {"name": "library", "configs": one_server, "requests": [
            get("library", server="家里"), get("library", "family", server="家里"), get("library", server="家里", hidden="true"),
            get("library", server="家里", page=1, count=2), get("library", server="家里", page=2, count=2),
            get("library", server="不存在"), get("library", server=""), get("library"), get("library", server="家里", hidden="也许")]},
        {"name": "library_hidden", "configs": [server(sync_libraries=["3", "5"])], "requests": [
            get("library", server="家里"), get("library", server="家里", hidden="1"), get("library", server="家里", hidden="false")]},
        {"name": "latest", "configs": one_server, "requests": [
            get("latest", server="家里"), get("latest", "family", server="家里"), get("latest", server="家里", count=2),
            get("latest", server="家里", count=0), get("latest", server="家里", page=0), get("latest", server="家里", page=-1, count=3),
            get("latest", server="家里", page=1, count=2), get("latest", server="家里", page=2, count=2),
            get("latest", server="家里", page=5, count=2), get("latest", server="家里", page=1, count=0),
            get("latest", server="家里", page=1, count=-3), get("latest", server="家里", page=2, count=500),
            get("latest", server="家里", page=5, count=50), get("latest", server="家里", page=10, count=20),
            get("latest", server="家里", page=11, count=20), get("latest", server="不存在", page=11, count=20),
            get("latest", server="不存在"), get("latest"), get("latest", server="家里", count="x", page="y")]},
        {"name": "latest_many", "configs": one_server, "routes": {f"GET /Users/{ADMIN}/Items/Latest": _json(many)}, "requests": [
            get("latest", server="家里", page=1, count=4), get("latest", server="家里", page=2, count=4),
            get("latest", server="家里", count=4)]},
        {"name": "playing", "configs": one_server, "requests": [
            get("playing", server="家里"), get("playing", "family", server="家里"), get("playing", server="家里", count=1),
            get("playing", server="家里", count=0), get("playing", server="不存在"), get("playing"),
            get("playing", server="家里", count="1.5")]},
        {"name": "server_errors", "configs": one_server, "routes": {
            f"GET /Users/{ADMIN}/Items/Latest": emby.SERVER_ERROR, f"GET /Users/{ADMIN}/Items/Resume": emby.SERVER_ERROR,
            f"GET /emby/Users/{ADMIN}/Views": emby.SERVER_ERROR}, "requests": [
            get("library", server="家里"), get("latest", server="家里"), get("playing", server="家里")]},
        {"name": "offline", "configs": [server("离线", config=DOWN)], "requests": [
            get("library", server="离线"), get("latest", server="离线"), get("playing", server="离线"),
            get("episodes", itemid="2001"), get("episodes", itemid="2001", server="离线")]},
        {"name": "not_configured", "configs": None, "requests": [
            get("library", server="家里"), get("latest", server="家里"), get("playing", server="家里"), get("episodes", itemid="2001")]},
        {"name": "episodes", "configs": [server("别的", type="plex"), server(), server("停用", enabled=False)], "requests": [
            get("episodes", itemid="2001"), get("episodes", itemid="2001", server="家里"), get("episodes", itemid="2001", server=""),
            get("episodes", itemid="2001", server="停用"), get("episodes", itemid="2001", server="别的"), get("episodes", itemid="2002"),
            get("episodes", itemid="404"), get("episodes", itemid=""), get("episodes")]},
        {"name": "episodes_fail", "configs": one_server, "routes": {"GET /emby/Shows/2001/Episodes": emby.SERVER_ERROR},
         "requests": [get("episodes", itemid="2001")]},
        {"name": "season_episodes_fail", "configs": one_server,
         "routes": {"GET /emby/Shows/2001/Episodes?Season=1": emby.SERVER_ERROR}, "requests": [get("episodes", itemid="2001")]},
        {"name": "exists", "configs": None, "seed": ITEM_ROWS, "requests": [
            get("exists"), get("exists", "family", title="流浪地球"), get("exists", title="流浪地球.The.Wandering.Earth.2019.1080p"),
            get("exists", title="三体", year="2023", mtype="电视剧"), get("exists", title="三体", year="1999"),
            get("exists", title="三体", mtype="电影"), get("exists", title="三体", season=1), get("exists", title="三体", season=0),
            get("exists", title="三体", season=2), get("exists", title="三体 第1季"), get("exists", title="三体 S02"),
            get("exists", title="三体 S02", season=1), get("exists", media_source="themoviedb", media_id="108545", mtype="电视剧"),
            get("exists", media_source="themoviedb", media_id="108545"), get("exists", media_source="themoviedb", media_id="108545", mtype=""),
            get("exists", media_source="imdb", media_id="tt1"), get("exists", media_source="imdb", media_id="tt1", mtype=""),
            get("exists", media_source="douban", media_id="1", title="三体", year="2023", mtype="电视剧"),
            get("exists", media_source="douban", media_id="1", title="三体", mtype="电视剧"),
            get("exists", media_source="themoviedb", media_id="999", title="三体", year="2023", mtype="电视剧"),
            get("exists", title="无服务器"), get("exists", title="无类型"), get("exists", title="没有"), get("exists", title=""),
            get("exists", media_source="themoviedb"), get("exists", media_id="1"), get("exists", media_source="themoviedb", media_id=""),
            get("exists", media_source="", media_id="1"), get("exists", media_source="未知", media_id="1", season="x")]},
        {"name": "exists_remote", "configs": one_server, "requests": [
            post("exists_remote", {**TV}), post("exists_remote", {**TV, "season": 1}), post("exists_remote", {**TV, "season": 9}),
            post("exists_remote", {**TV, "season": 0}), post("exists_remote", MOVIE), post("exists_remote", {**MOVIE, "season": 1}),
            post("exists_remote", LOCAL_TV), post("exists_remote", {**LOCAL_TV, "season": 2}), post("exists_remote", LOCAL_MOVIE),
            post("exists_remote", {**LOCAL_MOVIE, "title": "没有"}), post("exists_remote", {}), post("exists_remote", {**TV, "type": "tv"}),
            post("exists_remote", {**TV, "media_id": None}), post("exists_remote", {**TV, "media_source": ""}),
            post("exists_remote", []), req("POST", "exists_remote", raw="{"), req("POST", "exists_remote")]},
        {"name": "exists_remote_fails", "configs": one_server, "routes": SERIES_FAIL,
         "requests": [post("exists_remote", TV), post("exists_remote", LOCAL_TV)]},
        {"name": "notexists_movie", "configs": one_server, "seed": ITEM_ROWS, "requests": [
            post("notexists", MOVIE), post("notexists", {**MOVIE, "type": "movie"}), post("notexists", LOCAL_MOVIE),
            post("notexists", {**LOCAL_MOVIE, "title": "没有"}), post("notexists", {**LOCAL_MOVIE, "title": "没有"}, page=1, count=1),
            post("notexists", {**LOCAL_MOVIE, "title": "没有"}, page=2, count=1), post("notexists", {**MOVIE, "type": "动画"})]},
        {"name": "notexists_tv", "configs": one_server, "seed": ITEM_ROWS, "requests": [
            post("notexists", TMDB_TV), post("notexists", {**TMDB_TV, "type": " TV "}), *[post("notexists", {**TMDB_TV, **s}) for s in seasons],
            post("notexists", TV), post("notexists", {**TV, "type": None}), post("notexists", {**TV, "type": None, "season": 1}),
            post("notexists", TMDB_TV, page=1, count=1), post("notexists", TMDB_TV, page=2, count=1),
            post("notexists", {**LOCAL_TV, "seasons": {"1": [1, 2, 3, 4], "2": [5]}}), post("notexists", LOCAL_TV),
            post("notexists", {**LOCAL_TV, "media_id": "999"}), post("notexists", {"title": "三体", "type": "电视剧"}),
            post("notexists", {}), post("notexists", {"media_source": "themoviedb"}), post("notexists", "x")]},
        {"name": "notexists_offline", "configs": [server("离线", config=DOWN)], "requests": [
            post("notexists", TMDB_TV), post("notexists", MOVIE)]},
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
class Runtime:
    """真实模块与分派器：替换系统配置、运行设置、识别与链的上下文装配。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        self.system_config: dict[str, Any] = {}
        transfer._bootstrap(payload_["python_repo"], self.system_config)  # noqa: SLF001
        from app.runtime.config import settings  # noqa: PLC0415
        from app.runtime.settings import configure_runtime_setting_provider  # noqa: PLC0415

        self.settings, self.overrides = settings, {}
        fixed = {"FS_PROXY_ENABLED": False, "SUPERUSER": "admin"}

        def setting(key: str, *_default: Any) -> Any:
            if key in self.overrides:
                return self.overrides[key]
            if key == "RENAME_FORMAT":
                return self._rename_format
            return fixed[key] if key in fixed else getattr(settings, key)

        configure_runtime_setting_provider(setting)
        from app.chain.base import ChainBase  # noqa: PLC0415
        from app.modules.emby import EmbyModule  # noqa: PLC0415
        from app.modules.filemanager.module import FileManagerModule  # noqa: PLC0415
        from app.modules.filemanager.storages.local import LocalStorage  # noqa: PLC0415
        from app.runtime.extensions.module.dispatcher import ModuleInvocationDispatcher  # noqa: PLC0415
        from app.application.service import configure_service_directory  # noqa: PLC0415
        from app.runtime.extensions.service import ServiceConfigHelper, configure_service_config_reader  # noqa: PLC0415

        configure_service_config_reader(lambda key: self.system_config.get(getattr(key, "value", key)))
        configure_service_directory(configs=ServiceConfigHelper.get_configs, modules=lambda _type: [])
        real_list = LocalStorage.list

        def ordered_list(storage: Any, fileitem: Any) -> Any:
            """固定列举顺序：目录在前，同类按路径字节序。"""
            return sorted(real_list(storage, fileitem), key=lambda i: (i.type != "dir", os.fsencode(i.path)))

        LocalStorage.list = ordered_list  # type: ignore[assignment]
        files = FileManagerModule()
        files.init_module()
        self.emby = EmbyModule()
        runtime = self

        class Catalog:
            """运行中的模块。"""

            @staticmethod
            def get_running_modules(method: str) -> list[Any]:
                modules = [files, *([runtime.emby] if runtime.emby.get_instances() else [])]
                return [m for m in modules if hasattr(m, method)]

            @staticmethod
            def get_plugin_modules() -> dict[Any, Any]:
                return {}

        dispatcher = ModuleInvocationDispatcher(
            module_catalog=Catalog(), plugin_catalog=Catalog(), plugin_error_handler=lambda *a, **k: None,
            system_error_handler=lambda *a, **k: None, rate_limit_handler=lambda *a, **k: None)

        def init(chain: Any, *_args: Any, **_kwargs: Any) -> None:
            chain._module_dispatcher = dispatcher  # noqa: SLF001
            chain.media_server_repository = runtime.repository

        ChainBase.__init__ = init  # type: ignore[assignment,method-assign]
        self.repository: Any = None
        self.engine: Any = None
        if payload_.get("db_url"):
            from app.db.adapters.mediaserver import TransactionalMediaServerRepository  # noqa: PLC0415

            self.engine, factory, _aengine, self.afactory = site_contract._engines(payload_["db_url"])  # noqa: SLF001
            self.repository = TransactionalMediaServerRepository(factory)

    def _rename_format(self, media_type: Any) -> str:
        """同 ``Settings.RENAME_FORMAT``，模板可由场景覆盖。"""
        from app.schemas.types import MediaType  # noqa: PLC0415

        key = "TV_RENAME_FORMAT" if media_type == MediaType.TV else "MOVIE_RENAME_FORMAT"
        return self.overrides.get(key) or self.settings.RENAME_FORMAT(media_type)

    def start(self, scenario: dict[str, Any], root: str = "") -> Any:
        """按场景启动模拟 Emby 并初始化模块，返回 (记录器, 收尾函数)。"""
        recorder = emby._Recorder()  # noqa: SLF001
        service, port = emby._start_mock({**emby.BASE_ROUTES, **scenario.get("routes", {})}, recorder)  # noqa: SLF001
        closed = emby._closed_port()  # noqa: SLF001
        self.overrides.clear()
        self.overrides.update(scenario.get("settings", {}))
        self.system_config.clear()
        self.system_config["MediaServers"] = emby._substitute(scenario["configs"], port, closed)  # noqa: SLF001
        self.system_config["Directories"] = json.loads(
            json.dumps(scenario.get("directories", []), ensure_ascii=False).replace("<root>", root))
        try:
            self.emby.init_module()
        except Exception:  # noqa: BLE001, S110
            pass  # 模块管理器记录初始化失败后继续
        if self.engine is not None:
            self.execute("TRUNCATE mediaserveritem RESTART IDENTITY", *scenario.get("seed", []))

        def finish(record: Any) -> Any:
            service.shutdown()
            service.server_close()
            record = resign(record, lambda url: emby._normalize(url, port, closed))  # noqa: SLF001
            text = emby._normalize({**record, "exchanges": recorder.exchanges}, port, closed)  # noqa: SLF001
            return json.loads(json.dumps(text, ensure_ascii=False).replace(root, "<root>")) if root else text

        return finish

    def execute(self, *statements: str) -> None:
        with self.engine.begin() as conn:
            for statement in statements:
                conn.exec_driver_sql(statement)

    def table(self) -> list[dict[str, Any]]:
        """条目表快照，全部列按文本。"""
        with self.engine.connect() as conn:
            cols = [r[0] for r in conn.exec_driver_sql(
                "SELECT column_name FROM information_schema.columns WHERE table_name = 'mediaserveritem' ORDER BY ordinal_position")]
            rows = conn.exec_driver_sql(f"SELECT {', '.join(f'{c}::text' for c in cols)} FROM mediaserveritem ORDER BY id")  # noqa: S608
            return [dict(zip(cols, row, strict=True)) for row in rows]


def resign(value: Any, port_text: Any) -> Any:
    """签名覆盖随机端口：先核对真实签名，再对占位后的地址重新签名。"""
    from app.application.security.url import SecurityUtils  # noqa: PLC0415

    if isinstance(value, dict):
        return {k: resign(v, port_text) for k, v in value.items()}
    if isinstance(value, list):
        return [resign(v, port_text) for v in value]
    if isinstance(value, str) and "#mp_sig=" in value:
        url = value.partition("#")[0]
        if SecurityUtils.sign_url(url) != value:
            raise SystemExit(f"签名不可复现：{value}")
        return SecurityUtils.sign_url(port_text(url))
    return value


def make_tree(root: str) -> None:
    for name in TREE:
        path = Path(root) / name
        (path if name.endswith("/") else path.parent).mkdir(parents=True, exist_ok=True)
        if not name.endswith("/"):
            path.write_bytes(b"x")


def child_units(payload_: dict[str, Any]) -> dict[str, Any]:
    Runtime(payload_)
    from app.application.mediaserver import get_mediaserver_configs  # noqa: PLC0415
    from app.application.security.url import SecurityUtils  # noqa: PLC0415
    from app.chain.mediaserver import MediaServerChain  # noqa: PLC0415
    from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415
    from app.scheduler.facade import Scheduler  # noqa: PLC0415

    schedules = []
    for case in SCHEDULE_INPUTS:
        configure_service_config_reader(lambda _key, case=case: case["configs"])
        schedules.append({**case, "schedules": Scheduler._build_mediaserver_sync_schedules(  # noqa: SLF001
            mediaservers=get_mediaserver_configs(include_disabled=True), default_interval=case["default"]),
            "enabled": [c.name for c in get_mediaserver_configs()]})
    return {
        "secret": SECRET,
        "sign": [{"url": url, "signed": SecurityUtils.sign_url(url)} for url in SIGN_INPUTS],
        "types": [{"input": v, "type": MediaServerChain._normalize_item_type(v)} for v in TYPE_INPUTS],  # noqa: SLF001
        "schedules": schedules,
    }


def child_sync(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload_)
    import datetime as dt  # noqa: PLC0415

    from app.chain import mediaserver as chain_module  # noqa: PLC0415

    ticks = [0]

    class FixedDateTime(dt.datetime):
        """每次取当前时间前进一微秒。"""

        @classmethod
        def now(cls, tz: Any = None) -> Any:  # noqa: ARG003
            ticks[0] += 1
            return dt.datetime(2026, 1, 2, 3, 4, 5, ticks[0])  # noqa: DTZ001

    class Stop:
        is_system_stopped = False

    chain_module.datetime, chain_module.runtime_stop_state = FixedDateTime, Stop
    scenarios = []
    for scenario in sync_scenarios():
        finish = runtime.start(scenario)
        ticks[0], runs = 0, []
        for run in scenario["runs"]:
            progress: list[Any] = []
            Stop.is_system_stopped = False

            def report(value: Any = None, text: Any = None, data: Any = None, progress=progress, run=run) -> None:  # noqa: ANN001
                progress.append({"value": float(value), "text": text, "data": data})
                if len(progress) == run.get("stop_after"):
                    Stop.is_system_stopped = True

            result: dict[str, Any] = {**run, "error": None}
            try:
                chain_module.MediaServerChain().sync(report, server=run.get("server"))
            except Exception as err:  # noqa: BLE001
                result["error"] = str(err) if type(err).__name__ == "RuntimeError" else INTERNAL
            runs.append({**result, "progress": progress, "table": runtime.table()})
        scenarios.append(finish({**scenario, "runs": runs}))
    runtime.engine.dispose()
    return {"scenarios": scenarios}


def child_existence(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload_)
    from app.application.mediaserver import MEDIA_SERVER_EXISTENCE_QUERY, MediaServerQueryError  # noqa: PLC0415
    from app.chain.download import DownloadChain  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415

    scenarios = []
    with tempfile.TemporaryDirectory(prefix="mp76-") as root:
        make_tree(root)
        for scenario in existence_scenarios():
            finish = runtime.start(scenario, root)
            calls = []
            for call in scenario["calls"]:
                media = MediaInfo()
                media.from_dict(dict(call["media"]))
                try:
                    found = DownloadChain().media_exists(
                        media, call.get("itemid"), call.get("server"), query=MEDIA_SERVER_EXISTENCE_QUERY,
                        raise_on_query_failure=call.get("raise", False))
                    result: Any = None if found is None else {
                        "seasons": [[s, e] for s, e in (found.seasons or {}).items()]}
                    calls.append({**call, "result": result})
                except MediaServerQueryError as err:
                    calls.append({**call, "error": str(err)})
                except Exception:  # noqa: BLE001
                    calls.append({**call, "error": INTERNAL})
            scenarios.append(finish({**scenario, "calls": calls}))
    return {"tree": TREE, "scenarios": scenarios}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = Runtime(payload_)
    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security import access  # noqa: PLC0415
    from app.api.dependencies.history import get_mediaserver_query_service  # noqa: PLC0415
    from app.api.endpoints import mediaserver as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.mediaserver import MediaServerQueryService  # noqa: PLC0415
    from app.chain.download import existence  # noqa: PLC0415
    from app.db.oper.mediaserver import MediaServerOper  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415

    class FakeMediaChain:
        """按“来源:编号”查表的识别。"""

        def recognize_media(self, media_source: Any = None, media_id: Any = None, **_kwargs: Any) -> Any:
            found = MEDIA.get(f"{getattr(media_source, 'value', media_source)}:{media_id}")
            if not found:
                return None
            media = MediaInfo()
            media.from_dict({**found, "seasons": {int(k): v for k, v in found.get("seasons", {}).items()}})
            return media

    existence.MediaChain = FakeMediaChain  # type: ignore[assignment,misc]

    async def query_service():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with runtime.afactory() as session:
            yield MediaServerQueryService(MediaServerOper(session))

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        data = PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=data["id"], username=data["name"], super_user=data["is_superuser"], level=1,
                            purpose="authentication")

    token.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/mediaserver")
    app.dependency_overrides[access.verify_token] = token
    app.dependency_overrides[get_mediaserver_query_service] = query_service
    client = TestClient(app, raise_server_exceptions=False)
    scenarios = []
    with tempfile.TemporaryDirectory(prefix="mp76-") as root:
        make_tree(root)
        for scenario in api_scenarios():
            scenario = {"routes": {}, "seed": [], "directories": [MOVIES, SHOWS], **scenario}  # noqa: PLW2901
            finish = runtime.start(scenario, root)
            replies = []
            for request in scenario["requests"]:
                kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}, "params": request.get("query")}
                if "raw" in request or "body" in request:
                    kwargs["content"] = (request["raw"] if "raw" in request else json.dumps(request["body"], ensure_ascii=False)).encode()
                    kwargs["headers"]["content-type"] = "application/json"
                response = client.request(request["method"], "/api/v1" + request["path"], **kwargs)
                headers = {h: response.headers[h] for h in ("x-total-count", "x-result-count", "x-page", "x-page-size")
                           if h in response.headers}
                replies.append({"request": request, "response": {
                    "status": response.status_code, "headers": headers, "json": response.json()}})
            scenarios.append(finish({**{k: v for k, v in scenario.items() if k != "requests"}, "replies": replies}))
    runtime.engine.dispose()
    return {"principals": PRINCIPALS, "secret": SECRET, "tree": TREE, "media": MEDIA, "scenarios": scenarios}


CHILDREN = {"units": child_units, "sync": child_sync, "existence": child_existence, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t76")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    env = {"RESOURCE_SECRET_KEY": SECRET}
    counts = {"units": lambda d: sum(len(d[k]) for k in ("sign", "types", "schedules")),
              "sync": lambda d: sum(len(s["runs"]) for s in d["scenarios"]),
              "existence": lambda d: sum(len(s["calls"]) for s in d["scenarios"]),
              "api": lambda d: sum(len(s["replies"]) for s in d["scenarios"])}
    for mode, count in counts.items():
        if mode in ("sync", "api"):
            data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, pg, m=mode: transfer._run_child(  # noqa: SLF001
                m, python_repo, {"db_url": url}, {**pg, **env}))
        else:
            data = transfer._run_child(mode, python_repo, None, env)  # noqa: SLF001
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": count(data)})  # noqa: SLF001
        (output / f"{mode}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        print(f"{mode}：{count(data)} 项")
    return 0


if __name__ == "__main__":
    sys.exit(main())
