#!/usr/bin/env python3
"""
从 Python 版导出 Emby 媒体服务器客户端契约（工单 #38，Rust 重写 P3）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不连真实 Emby：

    /path/to/MoviePilot/.venv/bin/python scripts/export_emby_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/emby

子进程（``-I -B -X utf8`` 隔离，环境变量只保留必需项）在 127.0.0.1 上起一个脚本化的 Emby 模拟服务（按
Emby 4.8 的 JSON 形态应答用户、媒体库、条目、剧集、图片、刷新、认证等接口，校验 ``api_key``），让 Python
仓真实的 ``app.modules.emby``（``Emby`` 客户端与 ``EmbyModule``）对它发请求。场景覆盖成功路径、空结果、
HTTP 错误与不可达主机（查询失败）、API 密钥错误（认证失败）以及 Webhook 样例。凭据全部是固定的假值。

输出：

- ``scenarios.json``：客户端场景。每个场景记录构造参数、``SUPERUSER`` 设置、构造后的用户/媒体库目录/
  服务器 ID、按顺序执行的调用与参数、Python 发出的每个请求（方法、路径、原始查询串、相关请求头、正文）
  和模拟服务的响应、每步返回值（或抛出的异常类名）。
- ``module.json``：``EmbyModule`` 场景（按 ``MediaServers`` 初始化、存在性检查、Webhook 路由、统计、
  媒体库与条目查询、``test``/``scheduler_job``、辅助认证）。
- ``units.json``：不发请求的纯函数样例（条目转换、ProviderIds 身份、身份兼容、分集区间、查询投影参数、
  观看状态、地址标准化、``MediaServers`` 配置校验）。

规范化：模拟服务端口写成 ``<port>``，关闭端口写成 ``<closed_port>``。重复导出逐字节一致。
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

GENERATOR = "scripts/export_emby_contract.py"
BASE_PATH = "/usr/bin:/bin"
APIKEY = "emby-test-api-key-0000"
ACCESS_TOKEN = "emby-test-access-token-0001"
PASSWORDS = {"admin": "admin-test-password", "family": "", "张三": "zhang-test-password"}

# 关心的请求头：其余（User-Agent、Accept、Accept-Encoding、Connection）属于 HTTP 库实现细节，不参与对拍
# （RequestUtils 把 User-Agent 置空后 urllib3 会补上 python-urllib3/x.y）。
RECORDED_REQUEST_HEADERS = ("Host", "Content-Type", "Content-Length", "X-Emby-Authorization")

SERVER_ID = "0f1e2d3c4b5a69788796a5b4c3d2e1f0"
ADMIN_ID = "a1b2c3d4e5f60718293a4b5c6d7e8f90"
FAMILY_ID = "f0e1d2c3b4a5968778695a4b3c2d1e0f"
MP_ID = "11112222333344445555666677778888"

# ---------------------------------------------------------------------------
# 模拟数据（Emby 4.8 形态）
# ---------------------------------------------------------------------------


def _policy(admin: bool) -> dict[str, Any]:
    """用户策略的常见字段。"""
    return {"IsAdministrator": admin, "IsHidden": False, "IsHiddenRemotely": False, "IsDisabled": False,
            "EnableRemoteAccess": True, "EnableMediaPlayback": True, "EnableContentDeletion": admin}


def _user(name: str, user_id: str, admin: bool) -> dict[str, Any]:
    """一条 /Users 返回的用户记录。"""
    return {"Name": name, "ServerId": SERVER_ID, "Prefix": name[:1].upper(), "DateCreated": "2024-01-01T00:00:00.0000000Z",
            "Id": user_id, "HasPassword": True, "HasConfiguredPassword": True,
            "LastLoginDate": "2026-11-30T10:00:00.0000000Z", "LastActivityDate": "2026-12-01T10:00:00.0000000Z",
            "Configuration": {"PlayDefaultAudioTrack": True, "SubtitleMode": "Smart"}, "Policy": _policy(admin)}


USERS = [_user("family", FAMILY_ID, False), _user("admin", ADMIN_ID, True), _user("moviepilot", MP_ID, False)]

SYSTEM_INFO = {
    "SystemUpdateLevel": "Release", "OperatingSystemDisplayName": "Linux", "HasPendingRestart": False,
    "IsShuttingDown": False, "OperatingSystem": "Linux", "SupportsLibraryMonitor": True, "WebSocketPortNumber": 8096,
    "CanSelfRestart": True, "CanSelfUpdate": False, "ProgramDataPath": "/config", "HttpServerPortNumber": 8096,
    "SupportsHttps": False, "HasUpdateAvailable": False, "ServerName": "emby-test", "Version": "4.8.10.0",
    "Id": SERVER_ID,
}

FOLDERS = [
    {"Name": "电影", "Id": "3", "Guid": "6b8f1c2a0e4d4f6a9b7c5d3e1f2a4b6c",
     "SubFolders": [{"Name": "movies", "Id": "31", "Path": "/media/movies"}]},
    {"Name": "电视剧", "Id": "4", "Guid": "7c9a2d3b1f5e4a7b8c6d4e2f0a1b3c5d",
     "SubFolders": [{"Name": "tv", "Id": "41", "Path": "/media/tv"}, {"Name": "动漫", "Id": "42", "Path": "/media/动漫"}]},
    {"Name": "纪录片", "Id": "8", "SubFolders": [{"Name": "doc", "Id": "81", "Path": "/mnt/other/纪录片"}, {"Name": "x"}]},
]

VIRTUAL_FOLDERS = {"Items": [
    {"Name": "电影", "CollectionType": "movies", "ItemId": "3", "Id": "3", "Locations": ["/media/movies"],
     "LibraryOptions": {"EnableArchiveMediaFiles": False, "PathInfos": [{"Path": "/media/movies"}]}},
    {"Name": "电视剧", "CollectionType": "tvshows", "ItemId": "4", "Id": "4",
     "LibraryOptions": {"PathInfos": [{"Path": "/media/tv"}, {"Path": "/media/动漫", "NetworkPath": "\\\\nas\\动漫"}]}},
    {"Name": "空库", "CollectionType": "movies", "ItemId": "9", "Id": "9", "LibraryOptions": {"PathInfos": []}},
], "TotalRecordCount": 3}

VIEWS = {"Items": [
    {"Name": "电影", "ServerId": SERVER_ID, "Id": "3", "Etag": "a1", "DateCreated": "2024-01-01T00:00:00.0000000Z",
     "CanDelete": False, "CanDownload": False, "SortName": "电影", "ExternalUrls": [], "Path": "/media/movies",
     "ProviderIds": {}, "IsFolder": True, "ParentId": "2", "Type": "CollectionFolder", "ChildCount": 3,
     "CollectionType": "movies", "ImageTags": {"Primary": "8a2c1f0e"}, "BackdropImageTags": [], "LockData": False},
    {"Name": "电视剧", "Id": "4", "Path": "/media/tv", "IsFolder": True, "Type": "CollectionFolder",
     "CollectionType": "tvshows", "ImageTags": {}},
    {"Name": "合集", "ServerId": SERVER_ID, "Id": "5", "IsFolder": True, "Type": "CollectionFolder",
     "CollectionType": "boxsets", "ImageTags": {"Primary": "b0x5e7"}},
    {"Name": "音乐", "ServerId": SERVER_ID, "Id": "6", "Type": "CollectionFolder", "CollectionType": "music"},
    {"Name": "播放列表", "ServerId": SERVER_ID, "Id": "7", "Type": "UserView", "CollectionType": "playlists"},
], "TotalRecordCount": 5}


def _movie(item_id: str, name: str, year: Any, providers: dict[str, Any], **extra: Any) -> dict[str, Any]:
    """一条接近真实 Emby 返回的电影条目。"""
    item: dict[str, Any] = {
        "Name": name, "ServerId": SERVER_ID, "Id": item_id, "DateCreated": "2024-03-01T08:00:00.0000000Z",
        "Container": "mkv", "OriginalTitle": extra.pop("OriginalTitle", name), "ProductionYear": year,
        "Path": extra.pop("Path", f"/media/movies/{name} ({year})/{name} ({year}).mkv"), "ProviderIds": providers,
        "IsFolder": False, "ParentId": extra.pop("ParentId", "31"), "Type": "Movie",
        "ImageTags": {"Primary": f"p{item_id}"}, "BackdropImageTags": [f"bd{item_id}"], "MediaType": "Video",
    }
    item.update(extra)
    return item


MOVIE_WE = _movie("1001", "流浪地球", 2019, {"Tmdb": "535167", "Imdb": "tt7605074"}, OriginalTitle="The Wandering Earth",
                  UserData={"PlaybackPositionTicks": 0, "PlayCount": 2, "IsFavorite": False,
                            "LastPlayedDate": "2024-05-01T12:34:56.0000000Z", "Played": True})
MOVIE_WE_DOUBAN = _movie("1003", "流浪地球", 2019, {"Douban": "26266893"},
                         UserData={"PlaybackPositionTicks": 3600000000, "PlayCount": 0, "PlayedPercentage": 12.5,
                                   "IsFavorite": True, "Played": False})
MOVIE_WE_CONFLICT = _movie("1004", "流浪地球", 2019, {"Tmdb": "999999"})
MOVIE_WE2 = _movie("1002", "流浪地球2", 2023, {"Tmdb": "842675"})
MOVIE_WE_NOYEAR = {"Name": "流浪地球", "Id": "1005", "Type": "Movie", "ProviderIds": {"Tmdb": " "},
                   "UserData": {"PlaybackPositionTicks": 0, "Played": False, "LastPlayedDate": "2024-05-02T01:02:03+08:00"}}
MOVIE_BAD_ID = {"Name": "流浪地球", "Id": 1006, "Type": "Movie", "ProductionYear": 2019}

MOVIE_SEARCH = {"Items": [MOVIE_WE, MOVIE_WE2, {}, MOVIE_WE_DOUBAN, MOVIE_WE_CONFLICT, MOVIE_WE_NOYEAR, MOVIE_BAD_ID],
                "TotalRecordCount": 7}
PARTIAL_SEARCH = {"Items": [MOVIE_WE, MOVIE_WE2], "TotalRecordCount": 2}
EMPTY_ITEMS = {"Items": [], "TotalRecordCount": 0}

SERIES = {
    "Name": "三体", "ServerId": SERVER_ID, "Id": "2001", "DateCreated": "2024-02-01T00:00:00.0000000Z",
    "OriginalTitle": "Three-Body", "ProductionYear": 2023, "Path": "/media/tv/三体 (2023)",
    "ProviderIds": {"Tmdb": "108545", "Tvdb": "421555"}, "IsFolder": True, "ParentId": "41", "Type": "Series",
    "Status": "Ended", "UserData": {"UnplayedItemCount": 28, "PlaybackPositionTicks": 0, "PlayCount": 0,
                                    "IsFavorite": True, "Played": False},
    "ImageTags": {"Primary": "5e71e500"}, "BackdropImageTags": ["5e71bd00"],
}
SERIES_2024 = {**SERIES, "Id": "2002", "ProductionYear": 2024, "ProviderIds": {"Tmdb": "204541"},
               "Path": "/media/tv/三体 (2024)"}
SERIES_SEARCH = {"Items": [
    {"Name": "三体", "ServerId": SERVER_ID, "Id": "2001", "ProductionYear": 2023, "Type": "Series"},
    {"Name": "三体", "ServerId": SERVER_ID, "Id": "2002", "ProductionYear": 2024, "Type": "Series"},
    {"Name": "三体前传", "ServerId": SERVER_ID, "Id": "2003", "ProductionYear": 2023, "Type": "Series"},
], "TotalRecordCount": 3}


def _episode(item_id: str, season: Any, episode: Any, end: Any = None, **extra: Any) -> dict[str, Any]:
    """一条分集记录。"""
    item: dict[str, Any] = {"Name": f"第 {episode} 集", "ServerId": SERVER_ID, "Id": item_id, "Type": "Episode",
                            "SeriesName": "三体", "SeriesId": "2001", "SeasonId": f"s{season}",
                            "ParentIndexNumber": season, "IndexNumber": episode, "IsFolder": False}
    if end is not None:
        item["IndexNumberEnd"] = end
    item.update(extra)
    return item


EPISODES = {"Items": [
    _episode("3101", 1, 1), _episode("3102", 1, 2), _episode("3103", 1, 3),
    _episode("3104", 1, 4, 5), _episode("3106", 1, 6, 99999), _episode("3107", 1, 8, 7),
    _episode("3001", 0, 1), _episode("3201", 2, 1), _episode("3202", 2, 2, None, Id=""),
    {"Name": "无集号", "Id": "3999", "Type": "Episode", "ParentIndexNumber": 1, "IndexNumber": None},
    {"Name": "无季号", "Id": "3998", "Type": "Episode", "IndexNumber": 9},
], "TotalRecordCount": 11}
EPISODES_S1 = {"Items": [_episode("3101", 1, 1), _episode("3102", 1, 2), _episode("3104", 1, 4, 5),
                         _episode("3201", 2, 1)], "TotalRecordCount": 4}

COUNTS = {"MovieCount": 120, "SeriesCount": 15, "EpisodeCount": 980, "GameCount": 0, "ArtistCount": 0,
          "ProgramCount": 0, "GameSystemCount": 0, "TrailerCount": 0, "SongCount": 0, "AlbumCount": 0,
          "MusicVideoCount": 0, "BoxSetCount": 3, "BookCount": 0, "ItemCount": 1118}
USERS_QUERY = {"Items": USERS, "TotalRecordCount": 3}

REMOTE_IMAGES_MOVIE = {"Images": [
    {"ProviderName": "TheMovieDb", "Url": "https://image.tmdb.org/t/p/original/fake-primary.jpg", "Height": 3000,
     "Width": 2000, "CommunityRating": 5.3, "VoteCount": 12, "Language": "zh", "Type": "Primary", "RatingType": "Score"},
    {"ProviderName": "FanArt", "Url": "https://assets.fanart.tv/fake-backdrop.jpg", "Type": "Backdrop"},
    {"ProviderName": "TheMovieDb", "Url": "https://image.tmdb.org/t/p/original/fake-backdrop.jpg", "Height": 1080,
     "Width": 1920, "Type": "Backdrop", "RatingType": "Score"},
], "TotalRecordCount": 3, "Providers": ["TheMovieDb", "FanArt"]}
REMOTE_IMAGES_SERIES = {"Images": [
    {"ProviderName": "TheTVDB", "Url": "https://artworks.thetvdb.com/fake.jpg", "Type": "Backdrop"},
], "TotalRecordCount": 1, "Providers": ["TheTVDB"]}

RESUME = {"Items": [
    {**MOVIE_WE, "UserData": {"PlayedPercentage": 42.5, "PlaybackPositionTicks": 30000000000, "Played": False}},
    _movie("1010", "无背景电影", 2020, {}, BackdropImageTags=[], ImageTags={"Primary": "nobd"},
           UserData={"PlayedPercentage": 3}),
    _movie("1011", "无图电影", None, {}, BackdropImageTags=[], ImageTags={}),
    _episode("3103", 1, 3, Path="/media/tv/三体 (2023)/Season 1/S01E03.mkv", SeriesPrimaryImageTag="sp2001",
             UserData={"PlayedPercentage": 66.6}),
    _episode("3104", 1, 4, Path="/media/动漫/三体/S01E04.mkv", SeriesId="2002", UserData={}),
    {"Name": "一首歌", "Id": "9001", "Type": "Audio", "Path": "/media/music/a.flac"},
    _movie("1012", "库外电影", 2021, {}, Path="/other/库外电影.mkv"),
    _movie("1013", "无路径电影", 2022, {}, Path=None),
    _episode("3105", 1, 5, Path="/media/tv/x.mkv", SeriesId=None, SeriesPrimaryImageTag=None),
], "TotalRecordCount": 9}

LATEST = [
    _movie("1001", "流浪地球", 2019, {}, UserData={"Played": True, "UnplayedItemCount": 3}),
    {**SERIES, "UserData": {"Played": False, "UnplayedItemCount": 5}},
    {**SERIES_2024, "UserData": {"Played": "no", "UnplayedItemCount": -1}},
    _episode("3101", 1, 1, Path="/media/tv/三体 (2023)/S01E01.mkv"),
    _movie("1012", "库外电影", 2021, {}, Path="/other/库外电影.mkv"),
    {"Name": "合集", "Id": "5001", "Type": "BoxSet"},
    _movie("1014", "无年份", None, {}, ImageTags=None, BackdropImageTags=None, UserData=[]),
    {**SERIES, "Id": "2004", "Name": "无用户数据", "UserData": {"UnplayedItemCount": True}},
]


def _lib_items(items: list[dict[str, Any]], total: Any = "auto") -> dict[str, Any]:
    """媒体库列表页。"""
    payload: dict[str, Any] = {"Items": items}
    if total == "auto":
        payload["TotalRecordCount"] = len(items)
    elif total is not None:
        payload["TotalRecordCount"] = total
    return payload


LIB3_ITEMS = [
    _movie("1001", "流浪地球", 2019, {"Tmdb": "535167"}),
    {"Name": "收藏夹", "Id": "301", "Type": "Folder", "IsFolder": True},
    {"Name": "视频", "Id": "302", "Type": "Video"},
    {},
    {"Name": "合集", "Id": "5001", "Type": "BoxSet"},
    {**SERIES, "ParentId": "3"},
    {"Name": "子库", "Id": "303", "Type": "CollectionFolder"},
]
FOLDER301_ITEMS = [_movie("1002", "流浪地球2", 2023, {"Tmdb": "842675"}, ParentId="301")]
FOLDER303_ITEMS = [_movie("1020", "子库电影", 2020, {"Douban": "1"}, ParentId="303")]
BIG_PAGE_1 = [{"Id": f"m{i}", "Type": "Movie", "Name": f"电影 {i}"} for i in range(200)]
BIG_PAGE_2 = [{"Id": "m200", "Type": "Movie", "Name": "电影 200"}]

AUTH_OK = {"User": {"Name": "admin", "ServerId": SERVER_ID, "Id": ADMIN_ID, "Policy": _policy(True)},
           "SessionInfo": {"UserId": ADMIN_ID, "Client": "MoviePilot", "DeviceName": "MoviePilot"},
           "AccessToken": ACCESS_TOKEN, "ServerId": SERVER_ID}


def _json(body: Any, status: int = 200) -> dict[str, Any]:
    return {"status": status, "type": "json", "body": body}


def _text(status: int, body: str = "", ctype: str = "text/plain; charset=utf-8") -> dict[str, Any]:
    return {"status": status, "type": "text", "body": body, "ctype": ctype}


def _redirect(location: str) -> dict[str, Any]:
    return {"status": 302, "type": "text", "body": "", "ctype": "text/plain", "location": location}


NO_CONTENT = {"status": 204, "type": "empty", "body": ""}
SERVER_ERROR = _text(500, "Internal Server Error")
NOT_FOUND = _text(404, "Not Found")
IMAGE = {"status": 200, "type": "text", "body": "fake-jpeg-bytes", "ctype": "image/jpeg"}

UA = f"/emby/Users/{ADMIN_ID}/Items"
UF = f"/emby/Users/{FAMILY_ID}/Items"

BASE_ROUTES: dict[str, Any] = {
    "GET /Users": _json(USERS),
    "GET /emby/Library/SelectableMediaFolders": _json(FOLDERS),
    "GET /System/Info": _json(SYSTEM_INFO),
    "GET /emby/System/Info": _json(SYSTEM_INFO),
    "GET /emby/Library/VirtualFolders/Query": _json(VIRTUAL_FOLDERS),
    f"GET /emby/Users/{ADMIN_ID}/Views": _json(VIEWS),
    f"GET /emby/Users/{FAMILY_ID}/Views": _json({"Items": VIEWS["Items"][:2], "TotalRecordCount": 2}),
    f"GET /emby/Users/{MP_ID}/Views": _json({"Items": [VIEWS["Items"][2]], "TotalRecordCount": 1}),
    "GET /emby/Items/Counts": _json(COUNTS),
    "GET /emby/Users/Query": _json(USERS_QUERY),
    "GET /emby/Items?IncludeItemTypes=Movie&SearchTerm=流浪地球": _json(MOVIE_SEARCH),
    "GET /emby/Items?IncludeItemTypes=Movie&SearchTerm=流浪": _json(PARTIAL_SEARCH),
    "GET /emby/Items?IncludeItemTypes=Movie": _json(EMPTY_ITEMS),
    "GET /emby/Items?IncludeItemTypes=Series&SearchTerm=三体": _json(SERIES_SEARCH),
    "GET /emby/Items?IncludeItemTypes=Series": _json(EMPTY_ITEMS),
    f"GET {UA}/2001": _json(SERIES),
    f"GET {UA}/2002": _json(SERIES_2024),
    f"GET {UA}/1001": _json(MOVIE_WE),
    f"GET {UA}?Ids=2001": _json({"Items": [SERIES], "TotalRecordCount": 1}),
    f"GET {UA}?Ids=1001": _json({"Items": [MOVIE_WE], "TotalRecordCount": 1}),
    f"GET {UA}?Ids=404": _json({"Items": [], "TotalRecordCount": 0}),
    f"GET {UA}/404": _text(404, "Item not found"),
    f"GET {UA}?Limit=0&ParentId=3": _json({"Items": [], "TotalRecordCount": 42}),
    f"GET {UA}?Limit=0&ParentId=4": _json({"Items": [], "TotalRecordCount": 7}),
    f"GET {UA}?Limit=0&ParentId=5": _json({"Items": [], "TotalRecordCount": "3"}),
    f"GET {UA}?Limit=0&ParentId=6": _json({"Items": []}),
    f"GET {UA}?Limit=0&ParentId=7": SERVER_ERROR,
    f"GET {UA}?Limit=0&ParentId=88": _json({"Items": [], "TotalRecordCount": 12.9}),
    f"GET {UA}?ParentId=3": _json(_lib_items(LIB3_ITEMS)),
    f"GET {UA}?ParentId=301": _json(_lib_items(FOLDER301_ITEMS)),
    f"GET {UA}?ParentId=303": _json(_lib_items(FOLDER303_ITEMS, None)),
    f"GET {UA}?ParentId=big&StartIndex=0": _json(_lib_items(BIG_PAGE_1, 201)),
    f"GET {UA}?ParentId=big&StartIndex=200": _json(_lib_items(BIG_PAGE_2, 201)),
    f"GET {UA}?ParentId=nototal&StartIndex=0": _json(_lib_items(BIG_PAGE_1[:3], None)),
    f"GET {UA}?ParentId=broken": SERVER_ERROR,
    f"GET {UA}?ParentId=badfolder": _json(_lib_items([{"Id": "broken", "Type": "Folder"}])),
    f"GET {UA}?ParentId=notype": _json(_lib_items([{"Id": "x1", "Name": "无类型"}])),
    f"GET {UA}?ParentId=emptyfolder": _json(_lib_items([{"Id": "", "Type": "Folder"}])),
    f"GET {UA}?ParentId=dictitems": _json({"Items": {"a": 1}, "TotalRecordCount": 1}),
    f"GET {UA}?ParentId=empty": _json(_lib_items([])),
    "GET /emby/Shows/2001/Episodes?Season=1": _json(EPISODES_S1),
    "GET /emby/Shows/2001/Episodes": _json(EPISODES),
    "GET /emby/Shows/2002/Episodes": _json(EMPTY_ITEMS),
    "GET /emby/Items/1001/RemoteImages": _json(REMOTE_IMAGES_MOVIE),
    "GET /emby/Items/2001/RemoteImages": _json(REMOTE_IMAGES_SERIES),
    "GET /emby/Items/2002/RemoteImages": SERVER_ERROR,
    "GET /play/Items/2001/Images/Backdrop": _redirect("http://127.0.0.1:<port>/play/cache/2001-backdrop.jpg"),
    "GET /play/cache/2001-backdrop.jpg": IMAGE,
    "GET /play/Items/1001/Images/Primary": IMAGE,
    f"GET /Users/{ADMIN_ID}/Items/Resume": _json(RESUME),
    f"GET /Users/{FAMILY_ID}/Items/Resume": _json({"Items": []}),
    f"GET /Users/{ADMIN_ID}/Items/Latest": _json(LATEST),
    f"GET /Users/{FAMILY_ID}/Items/Latest": _json([]),
    "POST /emby/Items/2001/Refresh": NO_CONTENT,
    "POST /emby/Items/3/Refresh": NO_CONTENT,
    "POST /emby/Items/4/Refresh": NO_CONTENT,
    "POST /emby/Library/Refresh": NO_CONTENT,
    "POST /emby/Users/AuthenticateByName": "auth",
    "GET /custom/endpoint": _json({"ok": True}),
    "POST /custom/endpoint": _text(200, "posted"),
}

BASE_CONFIG = {"host": "http://127.0.0.1:<port>", "apikey": APIKEY, "play_host": "http://127.0.0.1:<port>/play"}


def _s(name: str, steps: list[list[Any]], config: dict[str, Any] | None = None, settings: dict[str, Any] | None = None,
       routes: dict[str, Any] | None = None, sync_libraries: list[str] | None = None) -> dict[str, Any]:
    """组装一个客户端场景定义。"""
    return {"id": name, "config": dict(BASE_CONFIG if config is None else config),
            "sync_libraries": sync_libraries, "settings": settings or {"SUPERUSER": "admin"},
            "routes": routes or {}, "steps": steps}


def _wh(event: dict[str, Any]) -> dict[str, Any]:
    """Webhook 表单：data 字段为 JSON 文本（Emby 以 multipart 表单推送）。"""
    return {"form": {"data": json.dumps(event, ensure_ascii=False)}, "args": {}}


LONG_OVERVIEW = "太阳即将毁灭，人类在地球表面建造出巨大的推进器，寻找新的家园。然而宇宙之路危机四伏，为了拯救地球，流浪地球时代的年轻人再次挺身而出，展开争分夺秒的生死之战。这是一段超过一百个字符的简介文本。"

WEBHOOK_SESSION = {"RemoteEndPoint": "192.168.1.10", "Client": "Emby Web", "DeviceName": "Firefox",
                   "DeviceId": "fake-device-id", "ApplicationVersion": "4.8.10.0", "Id": "fake-session"}
WEBHOOK_USER = {"Name": "admin", "Id": ADMIN_ID}
WEBHOOK_SERVER = {"Name": "emby-test", "Id": SERVER_ID, "Version": "4.8.10.0"}

WEBHOOKS = {
    "library_new_movie": {"Title": "流浪地球 已添加到 emby-test", "Date": "2026-12-01T10:00:00.0000000Z",
                          "Event": "library.new", "Severity": "Info", "Server": WEBHOOK_SERVER,
                          "Item": {**MOVIE_WE, "Overview": LONG_OVERVIEW, "RunTimeTicks": 75600000000}},
    "playback_start_episode": {"Title": "admin 开始播放", "Event": "playback.start", "User": WEBHOOK_USER,
                               "Item": {**_episode("3103", 1, 3), "Overview": "短简介", "RunTimeTicks": 72000000000,
                                        "Path": "/media/tv/三体 (2023)/Season 1/S01E03.mkv",
                                        "ProviderIds": {"Tmdb": "7750138"}},
                               "Session": WEBHOOK_SESSION, "Server": WEBHOOK_SERVER,
                               "PlaybackInfo": {"PositionTicks": 12345678900, "PlaylistIndex": 0, "PlaylistLength": 1}},
    "playback_stop_transcoding": {"Event": "playback.stop", "User": WEBHOOK_USER,
                                  "Item": {**_episode("3104", 1, 4, 5), "SeriesId": "2002"},
                                  "Session": WEBHOOK_SESSION, "TranscodingInfo": {"CompletionPercentage": 87.5},
                                  "PlaybackInfo": {"PositionTicks": 100, "PlayedToCompletion": True}},
    "season_without_index": {"Event": "library.new", "Item": {"Type": "Season", "Name": "第 1 季", "SeriesName": "三体",
                                                              "SeriesId": "404", "ParentIndexNumber": None,
                                                              "IndexNumber": 1, "Id": "s1"}},
    "series_without_series_name": {"Event": "item.markplayed", "Item": {"Type": "Series", "Name": "三体", "Id": "2001",
                                                                        "SeriesId": "2001",
                                                                        "ProviderIds": {"Tmdb": "108545"}}},
    "rate_movie_douban": {"Event": "item.rate", "User": {"Name": "family"},
                          "Item": {"Type": "Movie", "Name": "测试电影", "ProductionYear": 2026, "Id": "1002",
                                   "ProviderIds": {"Douban": "2002", "Tmdb": ""}, "Overview": ""},
                          "PlaybackInfo": {"PositionTicks": 5}},
    "movie_without_year": {"Event": "playback.pause", "Item": {"Type": "Movie", "Name": "无年份", "Id": "2002",
                                                               "RunTimeTicks": 0},
                           "PlaybackInfo": {"PositionTicks": 50}, "Session": {"Client": "Infuse"}},
    "audio_ignored": {"Event": "playback.start", "Item": {"Type": "Audio", "Name": "一首歌", "Id": "9001"}},
    "missing_event": {"Title": "无事件", "Item": {"Type": "Movie", "Name": "x"}},
    "user_authenticated": {"Event": "user.authenticated", "User": WEBHOOK_USER, "Session": WEBHOOK_SESSION},
    "virtual_item": {"Event": "library.new", "item_isvirtual": True, "item_type": "TV", "item_name": "虚拟剧 S01E02",
                     "item_path": "/media/tv/虚拟剧/S01E02.mkv", "tmdb_id": "12345", "season_id": 1, "episode_id": 2},
    "virtual_item_no_tmdb": {"Event": "library.new", "item_isvirtual": "yes", "item_type": "MOV", "item_name": "虚拟电影"},
    "episode_series_lookup_fails": {"Event": "playback.start",
                                    "Item": {"Type": "Episode", "Id": "episode-item-1", "Name": "第 24 集",
                                             "SeriesId": "404", "SeriesName": "生逢其时", "ParentIndexNumber": 1,
                                             "IndexNumber": 24, "ProviderIds": {"Tmdb": "7750138"}}},
    "numeric_overview": {"Event": "library.new", "Item": {"Type": "Movie", "Name": "数字简介", "Overview": ["a"] * 101}},
    "zero_percentage": {"Event": "playback.progress", "Item": {"Type": "Movie", "Name": "进度", "RunTimeTicks": 400},
                        "TranscodingInfo": {"CompletionPercentage": 0}, "PlaybackInfo": {"PositionTicks": 100}},
}

ALL_QUERY = {"fields": None}
EXISTENCE_QUERY = {"fields": ["identity", "year"]}
EMPTY_QUERY = {"fields": []}

SCENARIOS: list[dict[str, Any]] = [
    # ---- 连接、用户与服务器信息 ----
    _s("init_superuser_admin", [
        ["is_inactive", {}],
        ["get_user", {}],
        ["get_user", {"user_name": "moviepilot"}],
        ["get_user", {"user_name": "nobody"}],
        ["get_server_id", {}],
        ["get_user_count", {}],
        ["get_medias_count", {}],
        ["get_emby_virtual_folders", {}],
        ["get_user_library_folders", {}],
        ["reconnect", {}],
        ["is_inactive", {}],
    ]),
    _s("init_configured_username", [
        ["is_inactive", {}],
        ["get_user", {}],
        ["reconnect", {}],
    ], config={**BASE_CONFIG, "username": "family", "extra_option": 1}, settings={"SUPERUSER": "admin"}),
    _s("init_admin_fallback", [
        ["get_user", {"user_name": "family"}],
        ["get_user", {}],
    ], config={"host": "127.0.0.1:<port>", "apikey": APIKEY}, settings={"SUPERUSER": "nobody"}),
    _s("init_users_retry_then_reconnect", [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["is_inactive", {}],
    ], routes={"GET /Users": [SERVER_ERROR, _json(USERS)],
               "GET /System/Info": _json({"ServerName": "no-id"}),
               "GET /emby/Library/SelectableMediaFolders": [_json({"not": "a list"}), _json(FOLDERS)]}),
    _s("init_odd_payloads", [
        ["is_inactive", {}],
        ["get_server_id", {}],
        ["get_user_count", {}],
        ["get_medias_count", {}],
        ["get_emby_virtual_folders", {}],
        ["get_user_library_folders", {}],
        ["get_user", {"user_name": "数字用户"}],
    ], routes={"GET /Users": [_json([{"Name": "admin", "Id": 7, "Policy": {"IsAdministrator": True}}]),
                              _json([{"Name": "数字用户", "Id": 3.5}])],
               "GET /System/Info": _json({"Id": 12345}),
               "GET /emby/System/Info": _text(200, "not json"),
               "GET /emby/Library/SelectableMediaFolders": _json([{"Id": "3"}, "bad"]),
               "GET /emby/Users/Query": _json({"TotalRecordCount": "3"}),
               "GET /emby/Items/Counts": _json({"MovieCount": None, "SeriesCount": "15", "EpisodeCount": 2.0}),
               "GET /emby/Library/VirtualFolders/Query": _json({"Items": [{"Name": "坏库", "ItemId": "x",
                                                                          "LibraryOptions": {}}]})}),
    _s("init_server_id_fallback_path", [
        ["get_server_id", {}],
    ], routes={"GET /System/Info": NOT_FOUND, "GET /emby/System/Info": _json({"ServerId": "fallback-server-id"})}),
    _s("missing_host", [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["get_user", {}],
        ["get_librarys", {}],
        ["get_movies", {"title": "流浪地球"}],
        ["get_tv_episodes", {"title": "三体"}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1}],
        ["get_iteminfo", {"itemid": "1001"}],
        ["get_items", {"parent": "3"}],
        ["get_items_count", {"parent": "3"}],
        ["get_resume", {}],
        ["get_latest", {}],
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Backdrop"}],
        ["generate_external_image_link", {"item_id": "1001", "image_type": "Backdrop"}],
        ["get_backdrop_url", {"item_id": "1001", "image_tag": "t"}],
        ["refresh_root_library", {}],
        ["get_user_count", {}],
        ["get_medias_count", {}],
        ["authenticate", {"username": "admin", "password": "x"}],
        ["get_data", {"url": "[HOST]custom/endpoint"}],
        ["get_user_library_folders", {}],
    ], config={"host": "", "apikey": APIKEY}),
    _s("unreachable_host", [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["is_inactive", {}],
        ["get_librarys", {}],
        ["get_librarys", {"username": "admin"}],
        ["get_movies", {"title": "流浪地球", "year": "2019"}],
        ["get_tv_episodes", {"title": "三体", "year": 2023}],
        ["get_tv_episodes", {"item_id": "2001", "title": "三体"}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1}],
        ["get_iteminfo", {"itemid": "1001"}],
        ["get_items", {"parent": "3"}],
        ["get_items_count", {"parent": "3"}],
        ["get_user_count", {}],
        ["get_medias_count", {}],
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Backdrop"}],
        ["refresh_root_library", {}],
        ["authenticate", {"username": "admin", "password": PASSWORDS["admin"]}],
        ["get_data", {"url": "[HOST]custom/endpoint?api_key=[APIKEY]&user=[USER]"}],
        ["post_data", {"url": "[HOST]custom/endpoint", "data": "x=1"}],
    ], config={"host": "http://127.0.0.1:<closed_port>", "apikey": APIKEY,
               "play_host": "http://127.0.0.1:<closed_port>"}),
    _s("auth_failure_wrong_apikey", [
        ["is_inactive", {}],
        ["reconnect", {}],
        ["get_librarys", {}],
        ["get_movies", {"title": "流浪地球"}],
        ["get_tv_episodes", {"title": "三体"}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1}],
        ["get_items", {"parent": "3"}],
        ["get_items_count", {"parent": "3"}],
        ["get_user_count", {}],
        ["get_medias_count", {}],
        ["refresh_root_library", {}],
        ["authenticate", {"username": "admin", "password": PASSWORDS["admin"]}],
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Backdrop"}],
    ], config={**BASE_CONFIG, "apikey": "emby-wrong-api-key"}),

    # ---- 认证 ----
    _s("authenticate_users", [
        ["authenticate", {"username": "admin", "password": PASSWORDS["admin"]}],
        ["authenticate", {"username": "family", "password": ""}],
        ["authenticate", {"username": "张三", "password": PASSWORDS["张三"]}],
        ["authenticate", {"username": "admin", "password": "wrong-password"}],
        ["authenticate", {"username": "admin", "password": PASSWORDS["admin"]}],
        ["authenticate", {"username": "admin", "password": PASSWORDS["admin"]}],
    ], routes={"POST /emby/Users/AuthenticateByName": ["auth", "auth", "auth", "auth",
                                                       _json({"AccessToken": 5}), _json([1])]}),

    # ---- 媒体库 ----
    _s("libraries", [
        ["get_librarys", {}],
        ["get_librarys", {"hidden": True}],
        ["get_librarys", {"username": "moviepilot"}],
        ["get_librarys", {"username": "nobody-here"}],
        ["get_librarys", {"query": EMPTY_QUERY}],
        ["get_librarys", {"hidden": True, "query": {"fields": ["images", "path"]}}],
        ["get_items_count", {"parent": "3"}],
        ["get_items_count", {"parent": "5", "include_item_types": "BoxSet"}],
        ["get_items_count", {"parent": "6"}],
        ["get_items_count", {"parent": "7"}],
        ["get_items_count", {"parent": "88"}],
        ["get_items_count", {"parent": ""}],
    ], sync_libraries=["3", "5"]),
    _s("libraries_sync_all", [
        ["get_librarys", {"hidden": True, "query": EMPTY_QUERY}],
    ], sync_libraries=["all"]),
    _s("libraries_query_failed", [
        ["get_librarys", {}],
        ["get_librarys", {}],
        ["get_librarys", {}],
    ], routes={f"GET /emby/Users/{ADMIN_ID}/Views": [SERVER_ERROR, _json({"Items": None}), _text(200, "{oops")]}),

    # ---- 条目查询 ----
    _s("movies_search", [
        ["get_movies", {"title": "流浪地球"}],
        ["get_movies", {"title": "流浪地球", "year": "2019"}],
        ["get_movies", {"title": "流浪地球", "year": 2019, "media_source": "themoviedb", "media_id": "535167"}],
        ["get_movies", {"title": "流浪地球", "media_source": "douban", "media_id": "26266893"}],
        ["get_movies", {"title": "流浪地球", "year": 2019, "query": EXISTENCE_QUERY}],
        ["get_movies", {"title": "流浪", "year": 2019}],
        ["get_movies", {"title": "不存在的电影"}],
        ["get_movies", {"title": "流浪地球 2"}],
    ]),
    _s("movies_search_failed", [
        ["get_movies", {"title": "流浪地球"}],
        ["get_movies", {"title": "流浪地球"}],
        ["get_movies", {"title": "流浪地球"}],
    ], routes={"GET /emby/Items?IncludeItemTypes=Movie&SearchTerm=流浪地球": [
        SERVER_ERROR, _text(200, "<html>"), _json({"Items": [{"Name": "流浪地球", "UserData": {"PlaybackPositionTicks": "x"}}]})]}),
    _s("iteminfo", [
        ["get_iteminfo", {"itemid": "1001"}],
        ["get_iteminfo", {"itemid": "2001"}],
        ["get_iteminfo", {"itemid": "404"}],
        ["get_iteminfo", {"itemid": ""}],
        ["get_iteminfo", {"itemid": "2001", "query": EXISTENCE_QUERY}],
        ["get_iteminfo", {"itemid": "1001", "query": {"fields": ["library", "original_title", "path", "user_state"]}}],
        ["get_iteminfo", {"itemid": "404", "query": EMPTY_QUERY}],
        ["get_iteminfo", {"itemid": "1001", "query": ALL_QUERY}],
    ]),
    _s("tv_episodes_found", [
        ["get_tv_episodes", {"title": "三体", "year": 2023}],
        ["get_tv_episodes", {"title": "三体", "year": "2024"}],
        ["get_tv_episodes", {"title": "三体"}],
        ["get_tv_episodes", {"item_id": "2001", "season": 1}],
        ["get_tv_episodes", {"item_id": "2001", "season": 2, "query": EXISTENCE_QUERY}],
        ["get_tv_episodes", {"item_id": "2001", "media_source": "themoviedb", "media_id": "108545"}],
        ["get_tv_episodes", {"item_id": "2001", "media_source": "tvdb", "media_id": "1"}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1, "query": EXISTENCE_QUERY}],
        ["get_season_episode_ids", {"item_id": "2002", "season": 1}],
        ["get_season_episode_ids", {"item_id": "", "season": 1}],
    ]),
    _s("tv_episodes_not_found", [
        ["get_tv_episodes", {"title": "不存在的剧", "year": 2020}],
        ["get_tv_episodes", {"title": "三体", "year": 1999}],
        ["get_tv_episodes", {"title": "三体", "media_source": "themoviedb", "media_id": "1"}],
        ["get_tv_episodes", {"item_id": "2002"}],
        ["get_tv_episodes", {"item_id": "404", "title": "不存在的剧"}],
    ]),
    _s("tv_episodes_stale_item_id", [
        ["get_tv_episodes", {"item_id": "404", "title": "三体", "year": 2023, "season": 1}],
        ["get_tv_episodes", {"item_id": "404"}],
        ["get_tv_episodes", {"item_id": "404", "title": "三体", "year": 2023, "query": EXISTENCE_QUERY}],
    ]),
    _s("tv_episodes_query_failed", [
        ["get_tv_episodes", {"title": "三体", "year": 2023}],
        ["get_tv_episodes", {"title": "三体", "year": 2023}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_tv_episodes", {"item_id": "2001"}],
        ["get_season_episode_ids", {"item_id": "2001", "season": 1}],
        ["get_tv_episodes", {"item_id": "404", "title": "三体", "year": 2023}],
    ], routes={
        "GET /emby/Items?IncludeItemTypes=Series&SearchTerm=三体": [SERVER_ERROR, _json({"Items": None}),
                                                                   _text(503, "busy")],
        "GET /emby/Shows/2001/Episodes": [SERVER_ERROR, _json({"Items": "bad"}), _json({"Items": [1]}),
                                          _json({"Items": [{"ParentIndexNumber": 1, "IndexNumber": "x"}]}),
                                          _text(401, "Access token is invalid or expired."),
                                          SERVER_ERROR],
        f"GET {UA}/2001": [_json(SERIES), _json(SERIES), _json(SERIES), _json(SERIES), SERVER_ERROR],
    }),

    # ---- 媒体库条目遍历 ----
    _s("items_iteration", [
        ["get_items", {"parent": "3"}],
        ["get_items", {"parent": "3", "start_index": 1, "limit": 2}],
        ["get_items", {"parent": "3", "limit": None, "query": {"fields": ["identity", "path"]}}],
        ["get_items", {"parent": "big"}],
        ["get_items", {"parent": "nototal"}],
        ["get_items", {"parent": "empty"}],
        ["get_items", {"parent": "3", "start_index": 5, "limit": 0}],
    ]),
    _s("items_iteration_failures", [
        ["get_items", {"parent": ""}],
        ["get_items", {"parent": "broken"}],
        ["get_items", {"parent": "badfolder"}],
        ["get_items", {"parent": "notype"}],
        ["get_items", {"parent": "emptyfolder"}],
        ["get_items", {"parent": "dictitems"}],
        ["get_items", {"parent": "3"}],
    ], routes={f"GET {UA}?ParentId=broken-child": SERVER_ERROR,
               f"GET {UA}?ParentId=badfolder": _json(_lib_items([_movie("1001", "流浪地球", 2019, {}),
                                                                 {"Id": "broken-child", "Type": "Folder"}])),
               f"GET {UA}?ParentId=301": SERVER_ERROR}),

    # ---- 继续观看与最近入库 ----
    _s("resume_and_latest", [
        ["get_resume", {}],
        ["get_resume", {"num": 2}],
        ["get_resume", {"num": None, "query": {"fields": []}}],
        ["get_resume", {"username": "family"}],
        ["get_latest", {}],
        ["get_latest", {"num": 1}],
        ["get_latest", {"query": {"fields": ["user_state"]}}],
        ["get_latest", {"query": {"fields": ["images"]}}],
        ["get_latest", {"username": "family"}],
        ["get_latest", {"username": "nobody-here"}],
    ], sync_libraries=["3", "4"]),
    _s("resume_and_latest_failures", [
        ["get_resume", {}],
        ["get_latest", {}],
        ["get_resume", {}],
        ["get_latest", {}],
        ["get_resume", {}],
    ], routes={f"GET /Users/{ADMIN_ID}/Items/Resume": [SERVER_ERROR, _json({"Items": None}), _json(RESUME)],
               f"GET /Users/{ADMIN_ID}/Items/Latest": [_text(502, "Bad Gateway"), _json(LATEST)],
               "GET /emby/Library/VirtualFolders/Query": [_json(VIRTUAL_FOLDERS), SERVER_ERROR,
                                                          _json({"Items": [{"Name": "坏", "LibraryOptions": None}]})]}),

    # ---- 图片 ----
    _s("images", [
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Backdrop"}],
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Primary"}],
        ["get_remote_image_by_id", {"item_id": "1001", "image_type": "Logo"}],
        ["get_remote_image_by_id", {"item_id": "2001", "image_type": "Backdrop"}],
        ["get_remote_image_by_id", {"item_id": "2002", "image_type": "Backdrop"}],
        ["generate_external_image_link", {"item_id": "1001", "image_type": "Primary"}],
        ["generate_external_image_link", {"item_id": "404", "image_type": "Primary"}],
        ["get_backdrop_url", {"item_id": "1001", "image_tag": "bd1001"}],
        ["get_backdrop_url", {"item_id": "1001", "image_tag": "bd1001", "remote": True}],
        ["get_backdrop_url", {"item_id": "", "image_tag": "bd1001"}],
        ["get_backdrop_url", {"item_id": "1001", "image_tag": ""}],
    ], routes={"GET /emby/Items/1001/RemoteImages": [_json(REMOTE_IMAGES_MOVIE), _json(REMOTE_IMAGES_MOVIE),
                                                     _json(REMOTE_IMAGES_MOVIE)],
               "GET /play/Items/1001/Images/Logo": NOT_FOUND}),
    _s("images_without_play_host", [
        ["get_remote_image_by_id", {"item_id": "2001", "image_type": "Backdrop"}],
        ["get_backdrop_url", {"item_id": "1001", "image_tag": "bd1001", "remote": True}],
    ], config={"host": "http://127.0.0.1:<port>/", "apikey": APIKEY}),

    # ---- 刷新 ----
    _s("refresh", [
        ["refresh_root_library", {}],
        ["refresh_library_by_items", {"items": []}],
        ["refresh_library_by_items", {"items": [
            {"title": "三体", "year": "2023", "type": "电视剧", "target_path": "/media/tv/三体 (2023)/Season 1"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "流浪地球", "year": "2019", "type": "电影", "target_path": "/media/movies/流浪地球 (2019)"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "新电影", "year": "2025", "type": "电影", "target_path": "/media/movies/新电影 (2025)"},
            {"title": "新剧", "year": "2025", "type": "电视剧", "target_path": "/media/tv//新剧 (2025)/./Season 1"},
            {"title": "三体", "year": "2023", "type": "电视剧", "target_path": "/media/tv/三体 (2023)"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "某动漫", "year": "2025", "type": "电视剧", "category": "动漫",
             "target_path": "/mnt/elsewhere/某动漫 (2025)"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "三体", "year": "2023", "type": "电视剧", "target_path": "/media/tv/三体 (2023)"},
            {"title": "某剧", "type": "电视剧", "target_path": "/srv/unknown/某剧"}]}],
        ["refresh_library_by_items", {"items": [{"title": "无路径", "year": "2025", "type": "电影"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "新电影", "year": "2025", "type": "电影", "target_path": "/media/movies/新电影 (2025)"}]}],
        ["refresh_library_by_items", {"items": [
            {"title": "纪录", "type": "电影", "target_path": "/mnt/other/纪录片/x"}]}],
    ], routes={"POST /emby/Items/3/Refresh": [NO_CONTENT, _text(500, "boom")]}),
    _s("refresh_failures", [
        ["refresh_root_library", {}],
        ["refresh_library_by_items", {"items": [
            {"title": "某剧", "type": "电视剧", "target_path": "/srv/unknown/某剧"}]}],
    ], routes={"POST /emby/Library/Refresh": _text(401, "Access token is invalid or expired.")}),

    # ---- Webhook ----
    _s("webhooks", [
        ["get_webhook_message", _wh(WEBHOOKS["library_new_movie"])],
        ["get_webhook_message", _wh(WEBHOOKS["playback_start_episode"])],
        ["get_webhook_message", _wh(WEBHOOKS["playback_stop_transcoding"])],
        ["get_webhook_message", _wh(WEBHOOKS["season_without_index"])],
        ["get_webhook_message", _wh(WEBHOOKS["series_without_series_name"])],
        ["get_webhook_message", _wh(WEBHOOKS["rate_movie_douban"])],
        ["get_webhook_message", _wh(WEBHOOKS["movie_without_year"])],
        ["get_webhook_message", _wh(WEBHOOKS["audio_ignored"])],
        ["get_webhook_message", _wh(WEBHOOKS["missing_event"])],
        ["get_webhook_message", _wh(WEBHOOKS["user_authenticated"])],
        ["get_webhook_message", _wh(WEBHOOKS["virtual_item"])],
        ["get_webhook_message", _wh(WEBHOOKS["virtual_item_no_tmdb"])],
        ["get_webhook_message", _wh(WEBHOOKS["episode_series_lookup_fails"])],
        ["get_webhook_message", _wh(WEBHOOKS["numeric_overview"])],
        ["get_webhook_message", _wh(WEBHOOKS["zero_percentage"])],
        ["get_webhook_message", {"form": {"data": "{not json"}, "args": {}}],
        ["get_webhook_message", {"form": {"data": "[1, 2]"}, "args": {}}],
        ["get_webhook_message", {"form": {"data": json.dumps({"Event": 5})}, "args": {}}],
        ["get_webhook_message", {"form": {"data": json.dumps({"Event": "x", "Item": "str"})}, "args": {}}],
        ["get_webhook_message", {"form": {"data": json.dumps({"Event": "x", "Session": "str"})}, "args": {}}],
        ["get_webhook_message", {"form": {"data": json.dumps({"Event": "x", "Item": {"Type": "Movie"},
                                                              "TranscodingInfo": None})}, "args": {}}],
        ["get_webhook_message", {"form": {}, "args": {"Event": "system.notificationtest", "source": "emby1"}}],
        ["get_webhook_message", {"form": {"data": ""}, "args": {"source": "emby1"}}],
        ["get_webhook_message", {"form": None, "args": {}}],
    ]),

    # ---- 自定义请求 ----
    _s("custom_requests", [
        ["get_data", {"url": "[HOST]custom/endpoint?api_key=[APIKEY]&user=[USER]"}],
        ["post_data", {"url": "[HOST]custom/endpoint?api_key=[APIKEY]", "data": "名称=值&x=1"}],
        ["post_data", {"url": "[HOST]custom/endpoint?api_key=[APIKEY]", "data": "{\"a\": 1}",
                       "headers": {"Content-Type": "application/json", "X-Emby-Authorization": "MediaBrowser Token=\"t\""}}],
        ["get_data", {"url": "[HOST]missing?api_key=[APIKEY]"}],
    ]),
]

# ---- 模块场景 ----


def _m(name: str, configs: list[dict[str, Any]], steps: list[list[Any]], settings: dict[str, Any] | None = None,
       routes: dict[str, Any] | None = None, intercept: list[str] | None = None) -> dict[str, Any]:
    """组装一个模块场景定义。"""
    return {"id": name, "configs": configs, "settings": settings or {"SUPERUSER": "admin"}, "routes": routes or {},
            "intercept": intercept or [], "steps": steps}


EMBY1 = {"name": "emby1", "type": "emby", "enabled": True, "sync_libraries": ["3", "4"],
         "config": {"host": "http://127.0.0.1:<port>", "apikey": APIKEY, "play_host": "http://127.0.0.1:<port>/play",
                    "username": ""}}
EMBY_BROKEN = {"name": "emby-broken", "type": "emby", "enabled": True,
               "config": {"host": "http://127.0.0.1:<closed_port>", "apikey": APIKEY}}
EMBY_OFF = {"name": "emby-off", "type": "emby", "enabled": False, "config": {"host": "http://127.0.0.1:<port>"}}
JELLYFIN = {"name": "jf", "type": "jellyfin", "enabled": True, "config": {"host": "http://127.0.0.1:<port>"}}

MOVIE_WE_INFO = {"type": "电影", "title": "流浪地球", "year": "2019", "media_source": "themoviedb", "media_id": "535167"}
TV_INFO = {"type": "电视剧", "title": "三体", "year": "2023", "media_source": "themoviedb", "media_id": "108545"}

MODULE_SCENARIOS: list[dict[str, Any]] = [
    _m("module_queries", [EMBY1, EMBY_OFF, JELLYFIN, EMBY_BROKEN], [
        ["media_exists", {"mediainfo": MOVIE_WE_INFO}],
        ["media_exists", {"mediainfo": MOVIE_WE_INFO, "itemid": "1001"}],
        ["media_exists", {"mediainfo": MOVIE_WE_INFO, "itemid": "404", "server": "emby1"}],
        ["media_exists", {"mediainfo": {"type": "电影", "title": "不存在的电影", "year": "2020"}}],
        ["media_exists", {"mediainfo": TV_INFO}],
        ["media_exists", {"mediainfo": TV_INFO, "query": EXISTENCE_QUERY}],
        ["media_exists", {"mediainfo": TV_INFO, "itemid": "2001", "server": "emby1"}],
        ["media_exists", {"mediainfo": {"type": "电视剧", "title": "不存在的剧", "year": "2020"}}],
        ["media_exists", {"mediainfo": {"type": "电视剧", "title": "不存在的剧", "year": "2020"},
                          "raise_on_query_failure": True}],
        ["media_exists", {"mediainfo": TV_INFO, "server": "emby-broken"}],
        ["media_exists", {"mediainfo": TV_INFO, "server": "emby-broken", "raise_on_query_failure": True}],
        ["media_exists", {"mediainfo": TV_INFO, "server": "missing", "raise_on_query_failure": True}],
        ["media_statistic", {}],
        ["media_statistic", {"server": "emby1"}],
        ["media_statistic", {"server": "missing"}],
        ["mediaserver_librarys", {"server": "emby1"}],
        ["mediaserver_librarys", {"server": "emby1", "hidden": True, "query": EMPTY_QUERY}],
        ["mediaserver_librarys", {"server": "", "username": "family", "query": EMPTY_QUERY}],
        ["mediaserver_librarys", {"server": "emby-broken"}],
        ["mediaserver_librarys", {"server": "jf"}],
        ["mediaserver_items", {"server": "emby1", "library_id": "3"}],
        ["mediaserver_items", {"server": "emby1", "library_id": "3", "start_index": 0, "limit": 3}],
        ["mediaserver_items", {"server": "emby-broken", "library_id": "3"}],
        ["mediaserver_items", {"server": "missing", "library_id": "3"}],
        ["mediaserver_items_count", {"server": "emby1", "library_id": "4"}],
        ["mediaserver_items_count", {"server": "missing", "library_id": "4"}],
        ["mediaserver_iteminfo", {"server": "", "item_id": "1001"}],
        ["mediaserver_iteminfo", {"server": "emby1", "item_id": "2001", "query": EXISTENCE_QUERY}],
        ["mediaserver_tv_episodes", {"server": "emby1", "item_id": 2001}],
        ["mediaserver_tv_episodes", {"server": "emby1", "item_id": "2002"}],
        ["mediaserver_tv_episodes", {"server": "emby-broken", "item_id": "2001"}],
        ["mediaserver_tv_episodes", {"server": "missing", "item_id": "2001"}],
        ["mediaserver_playing", {"server": "emby1"}],
        ["mediaserver_playing", {"server": "emby1", "count": 1, "username": "family"}],
        ["mediaserver_playing", {"server": "emby-broken"}],
        ["mediaserver_season_episode_ids", {"server": "emby1", "item_id": 2001, "season": 1}],
        ["mediaserver_season_episode_ids", {"server": "missing", "item_id": 2001, "season": 1}],
        ["mediaserver_latest", {}],
        ["mediaserver_latest", {"server": "emby1", "count": 2, "query": {"fields": ["user_state"]}}],
        ["mediaserver_latest", {"server": "emby-broken"}],
    ]),
    _m("module_webhook_and_health", [EMBY1, EMBY_BROKEN], [
        ["webhook_parser", {"body": None, "form": _wh(WEBHOOKS["library_new_movie"])["form"],
                            "args": {"source": "emby1"}}],
        ["webhook_parser", {"body": None, "form": _wh(WEBHOOKS["rate_movie_douban"])["form"], "args": {}}],
        ["webhook_parser", {"body": None, "form": _wh(WEBHOOKS["audio_ignored"])["form"], "args": {}}],
        ["webhook_parser", {"body": None, "form": _wh(WEBHOOKS["library_new_movie"])["form"],
                            "args": {"source": "missing"}}],
        ["webhook_parser", {"body": None, "form": {}, "args": {"source": "emby1", "Event": "system.notificationtest"}}],
        ["webhook_parser", {"body": None, "form": {"data": "{bad"}, "args": {"source": "emby-broken"}}],
        ["test", {}],
        ["scheduler_job", {}],
        ["user_authenticate", {"credentials": {"grant_type": "password", "username": "admin",
                                               "password": PASSWORDS["admin"]}}],
        ["user_authenticate", {"credentials": {"grant_type": "password", "username": "admin",
                                               "password": "wrong-password"}}],
        ["user_authenticate", {"credentials": {"grant_type": "password", "username": "admin",
                                               "password": PASSWORDS["admin"]}, "service_name": "emby-broken"}],
        ["user_authenticate", {"credentials": {"grant_type": "password", "username": "admin",
                                               "password": PASSWORDS["admin"]}, "service_name": "missing"}],
        ["user_authenticate", {"credentials": {"grant_type": "authorization_code", "code": "x"}}],
    ]),
    _m("module_auth_intercepted", [EMBY1], [
        ["user_authenticate", {"credentials": {"grant_type": "password", "username": "admin",
                                               "password": PASSWORDS["admin"]}}],
    ], intercept=["emby1"]),
    _m("module_healthy_test", [EMBY1], [
        ["test", {}],
        ["scheduler_job", {}],
    ], routes={"GET /Users": [SERVER_ERROR, _json(USERS), _json(USERS)]}),
    _m("module_init_errors", [
        {"name": "no-config", "type": "emby", "enabled": True, "config": None},
        {**EMBY1, "name": "emby2"},
    ], [
        ["test", {}],
        ["mediaserver_latest", {"server": "no-config"}],
    ]),
    _m("module_all_init_failed", [{"name": "no-config", "type": "emby", "enabled": True, "config": None}], [
        ["test", {}],
    ]),
    _m("module_empty", [EMBY_OFF, {"name": "bad", "type": "emby", "enabled": "maybe"}], [
        ["test", {}],
        ["media_statistic", {}],
        ["media_exists", {"mediainfo": MOVIE_WE_INFO}],
        ["mediaserver_latest", {}],
        ["webhook_parser", {"body": None, "form": _wh(WEBHOOKS["rate_movie_douban"])["form"], "args": {}}],
    ]),
]

# ---- 纯函数样例 ----
FORMAT_ITEM_CASES: list[Any] = [
    MOVIE_WE, MOVIE_WE_DOUBAN, MOVIE_WE_NOYEAR, MOVIE_BAD_ID, SERIES, {}, {"Id": "1"},
    {"Id": "1", "ProductionYear": "2019", "ParentId": 31},
    {"Id": "1", "ProductionYear": 2019.0},
    {"Id": "1", "ProductionYear": 2019.5},
    {"Id": "1", "ProductionYear": True},
    {"Id": "1", "Name": 5},
    {"Id": "1", "ServerId": None, "Path": ["a"]},
    {"Id": "1", "ProviderIds": {"Imdb": "tt1", "Tvdb": "2"}},
    {"Id": "1", "ProviderIds": {"tmdb": 0}},
    {"Id": "1", "ProviderIds": {"AniList": "77", "Bangumi": "  "}},
    {"Id": "1", "ProviderIds": "bad"},
    {"Id": "1", "UserData": {"Played": "yes", "PlayCount": "3", "PlayedPercentage": "12.5"}},
    {"Id": "1", "UserData": {"Played": 1, "PlayCount": 2.0, "PlayedPercentage": 7}},
    {"Id": "1", "UserData": {"Played": "maybe"}},
    {"Id": "1", "UserData": {"PlayCount": 2.5}},
    {"Id": "1", "UserData": {"PlaybackPositionTicks": -5, "LastPlayedDate": "2024-05-01"}},
    {"Id": "1", "UserData": {"PlaybackPositionTicks": 5, "LastPlayedDate": "2024-05-01 08:09:10.5"}},
    {"Id": "1", "UserData": {"LastPlayedDate": "bad-date"}},
    {"Id": "1", "UserData": {"LastPlayedDate": ""}},
    {"Id": "1", "UserData": {"PlaybackPositionTicks": "5"}},
    {"Id": "1", "UserData": {"PlaybackPositionTicks": None, "Played": None}},
    {"Id": "1", "UserData": {"PlaybackPositionTicks": 0}},
    {"Id": "1", "UserData": {}},
    {"Id": "1", "UserData": {"PlayedPercentage": True}},
]
PROVIDER_CASES: list[Any] = [
    None, {}, "x", {"Tmdb": "1"}, {"TMDB": " 2 "}, {"tmdb_id": 3}, {"Imdb": "tt1", "Douban": "5"},
    {"Tvdb": "7", "AniList": "8"}, {"Bangumi": "", "bangumi_id": "9"}, {"Tmdb": None, "Imdb": "tt9"},
    {"Douban": False}, {"Tmdb": 0}, {"Anilist": "a"}, {"IMDb": "tt2"}, {"TVDB": "3"},
]
COMPAT_CASES: list[Any] = [
    [{"media_source": "themoviedb", "media_id": "1"}, "themoviedb", "1"],
    [{"media_source": "themoviedb", "media_id": "1"}, "themoviedb", "2"],
    [{"media_source": "themoviedb", "media_id": "1"}, "douban", "2"],
    [{"media_source": "themoviedb", "media_id": "1"}, None, None],
    [{"media_source": "themoviedb", "media_id": "1"}, "tmdb", "1"],
    [{"media_source": "themoviedb", "media_id": "1"}, "TheMovieDb", "2"],
    [{"media_source": "themoviedb", "media_id": "1"}, "themoviedb", "0"],
    [{"media_source": "themoviedb", "media_id": "1"}, "themoviedb", " 1 "],
    [{"media_source": "themoviedb", "media_id": "1"}, "unknown", "1"],
    [{}, "themoviedb", "1"],
]
EPISODE_NUMBER_CASES: list[Any] = [
    {}, {"IndexNumber": 1}, {"IndexNumber": 1, "IndexNumberEnd": 3}, {"IndexNumber": 5, "IndexNumberEnd": 2},
    {"IndexNumber": 1, "IndexNumberEnd": 1001}, {"IndexNumber": 1, "IndexNumberEnd": 1000},
    {"IndexNumber": "2", "IndexNumberEnd": "4"}, {"IndexNumber": 2.9}, {"IndexNumber": True},
    {"IndexNumber": 0}, {"IndexNumber": "x"}, {"IndexNumber": 3, "IndexNumberEnd": None},
    {"IndexNumber": " 7 "}, {"IndexNumber": -2, "IndexNumberEnd": 1},
]
QUERY_PARAM_CASES: list[Any] = [
    None, {"fields": None}, {"fields": []}, {"fields": ["identity", "year"]},
    {"fields": ["library", "original_title", "year", "identity", "path", "user_state", "images", "counts"]},
    {"fields": ["images"]}, {"fields": ["user_state", "path"]},
]
WATCH_STATE_CASES: list[Any] = [
    [{"Type": "Series", "UserData": {"Played": True, "UnplayedItemCount": 3}}, None],
    [{"Type": "Season", "UserData": {"Played": False, "UnplayedItemCount": 0}}, None],
    [{"Type": "Movie", "UserData": {"Played": True, "UnplayedItemCount": 3}}, None],
    [{"Type": "Series", "UserData": {"Played": "true", "UnplayedItemCount": -1}}, None],
    [{"Type": "Series", "UserData": {"UnplayedItemCount": True}}, None],
    [{"Type": "Series", "UserData": {"UnplayedItemCount": 2.0}}, None],
    [{"Type": "Series", "UserData": None}, None],
    [{"Type": "Series"}, None],
    [{"Type": "Series", "UserData": {"Played": True}}, {"fields": ["images"]}],
    [{"Type": "Series", "UserData": {"Played": True, "UnplayedItemCount": 1}}, {"fields": ["user_state"]}],
]
BASE_URL_CASES: list[Any] = ["", "emby.local:8096", "http://emby.local:8096", "https://emby.local/", "HTTP://X",
                             "emby.local/emby", "ftp://x"]
CONF_CASES: list[Any] = [
    EMBY1, EMBY_OFF, {"name": "x"}, {"name": "x", "enabled": "yes", "sync_libraries": None},
    {"name": "x", "enabled": 1, "sync_interval": " 6 "}, {"name": "x", "sync_interval": ""},
    {"name": "x", "sync_interval": "abc"}, {"name": "x", "sync_interval": 2.5}, {"name": "x", "sync_interval": True},
    {"name": "x", "sync_libraries": [1]}, {"name": "x", "config": None}, {"name": "x", "config": []},
    {"name": 5}, {"type": "emby", "enabled": "maybe"}, "bad", {"name": "x", "sync_libraries": ["a", "b"]},
    {"name": "x", "enabled": None, "sync_interval": None},
]

# ---------------------------------------------------------------------------
# 子进程：模拟服务与录制
# ---------------------------------------------------------------------------


def _jsonable(value: Any) -> Any:
    """把 Python 返回值（含 pydantic 模型、枚举、元组、响应对象）转换为 JSON 值。"""
    from collections.abc import Mapping  # noqa: PLC0415
    from enum import Enum  # noqa: PLC0415
    from pathlib import PurePath  # noqa: PLC0415

    import requests  # noqa: PLC0415

    if isinstance(value, requests.Response):
        return {"status": value.status_code, "url": value.url, "body": value.text}
    if hasattr(value, "model_dump"):
        return _jsonable(value.model_dump(mode="json", warnings=False))
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, Mapping):
        return {str(k): _jsonable(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, range)):
        return [_jsonable(v) for v in value]
    if isinstance(value, PurePath):
        return value.as_posix()
    return value


class _Recorder:
    """记录模拟服务收到的请求、返回的响应，以及当前执行到第几步。"""

    def __init__(self) -> None:
        self.exchanges: list[dict[str, Any]] = []
        self.step: int = -1


def _route_key_match(key: str, method: str, path: str, query: dict[str, str]) -> int:
    """判断路由键是否匹配；匹配时返回条件数（越多越具体），否则 -1。"""
    key_method, _, rest = key.partition(" ")
    if key_method != method:
        return -1
    key_path, _, key_query = rest.partition("?")
    if key_path != path:
        return -1
    conditions = [pair.partition("=") for pair in key_query.split("&") if pair]
    for name, _, value in conditions:
        if query.get(name) != value:
            return -1
    return len(conditions)


def _start_mock(routes: dict[str, Any], recorder: _Recorder) -> tuple[Any, int]:
    """按路由表启动模拟 Emby，返回服务对象与端口。"""
    import threading  # noqa: PLC0415
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer  # noqa: PLC0415
    from urllib.parse import parse_qsl, urlsplit  # noqa: PLC0415

    table = {key: (list(value) if isinstance(value, list) else value) for key, value in routes.items()}

    class Handler(BaseHTTPRequestHandler):
        """脚本化的 Emby 处理器。"""

        protocol_version = "HTTP/1.1"
        server_version = "MockEmby"
        sys_version = ""

        def log_message(self, *_args: Any) -> None:  # noqa: D102
            pass

        def _authenticate(self, body: bytes) -> dict[str, Any]:
            auth = self.headers.get("X-Emby-Authorization") or ""
            if f'Token="{APIKEY}"' not in auth:
                return _text(401, "Access token is invalid or expired.")
            try:
                payload = json.loads(body.decode("utf-8"))
            except ValueError:
                return _text(400, "Bad Request")
            user = payload.get("Username")
            if user in PASSWORDS and PASSWORDS[user] == payload.get("Pw"):
                result = json.loads(json.dumps(AUTH_OK))
                result["User"]["Name"] = user
                return _json(result)
            return _text(401, "Invalid username or password entered.")

        def _route(self, path: str, query: dict[str, str], body: bytes) -> dict[str, Any]:
            if "/Images/" not in path and not path.startswith("/play/") and not path.startswith("/custom") \
                    and not path.endswith("/AuthenticateByName"):
                if query.get("api_key") != APIKEY:
                    return _text(401, "Access token is invalid or expired.")
            best_key, best_score = None, -1
            for key in table:
                score = _route_key_match(key, self.command, path, query)
                if score > best_score:
                    best_key, best_score = key, score
            if best_key is None:
                return NOT_FOUND
            value = table[best_key]
            if isinstance(value, list):
                value = value.pop(0) if len(value) > 1 else value[0]
            if value == "auth":
                return self._authenticate(body)
            return value

        def _handle(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length) if length else b""
            split = urlsplit(self.path)
            query = dict(parse_qsl(split.query, keep_blank_values=True))
            request: dict[str, Any] = {"method": self.command, "path": split.path, "query": split.query}
            headers = {}
            for name in RECORDED_REQUEST_HEADERS:
                value = self.headers.get(name)
                if value is not None:
                    headers[name] = value
            request["headers"] = headers
            request["body"] = body.decode("utf-8")
            response = self._route(split.path, query, body)
            port = self.server.server_address[1]
            if response["type"] == "json":
                out = json.dumps(response["body"], ensure_ascii=False).encode()
                ctype = "application/json; charset=utf-8"
            else:
                out = response["body"].encode()
                ctype = response.get("ctype")
            resp_headers = []
            if ctype:
                resp_headers.append(["Content-Type", ctype])
            if response.get("location"):
                resp_headers.append(["Location", response["location"]])
            recorder.exchanges.append({
                "step": recorder.step,
                "request": request,
                "response": {"status": response["status"], "headers": resp_headers, "body": out.decode("utf-8")},
            })
            self.send_response(response["status"])
            for name, value in resp_headers:
                self.send_header(name, value.replace("<port>", str(port)))
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(out)

        do_GET = do_POST = do_HEAD = _handle

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def _closed_port() -> int:
    import socket  # noqa: PLC0415

    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def _substitute(value: Any, port: int, closed: int) -> Any:
    """把场景定义中的端口占位符换成实际端口。"""
    if isinstance(value, dict):
        return {k: _substitute(v, port, closed) for k, v in value.items()}
    if isinstance(value, list):
        return [_substitute(v, port, closed) for v in value]
    if isinstance(value, str):
        return value.replace("<closed_port>", str(closed)).replace("<port>", str(port))
    return value


def _normalize(value: Any, port: int, closed: int) -> Any:
    """把录制结果中的实际端口换回占位符。"""
    if isinstance(value, dict):
        return {k: _normalize(v, port, closed) for k, v in value.items()}
    if isinstance(value, list):
        return [_normalize(v, port, closed) for v in value]
    if isinstance(value, str):
        return value.replace(f"127.0.0.1:{closed}", "127.0.0.1:<closed_port>").replace(
            f"127.0.0.1:{port}", "127.0.0.1:<port>")
    return value


def _query(spec: Any) -> Any:
    from app.schemas.mediaserver import MediaServerField, MediaServerQueryOptions  # noqa: PLC0415

    fields = spec.get("fields")
    if fields is None:
        return MediaServerQueryOptions(fields=None)
    return MediaServerQueryOptions(fields=frozenset(MediaServerField(f) for f in fields))


def _step_args(kwargs: dict[str, Any]) -> dict[str, Any]:
    from app.schemas.mediaserver import RefreshMediaItem  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    args = dict(kwargs)
    if "query" in args:
        args["query"] = _query(args["query"])
    if args.get("media_source"):
        args["media_source"] = MediaSource(args["media_source"])
    if "items" in args:
        args["items"] = [RefreshMediaItem(**{**item, **({"type": MediaType(item["type"])} if "type" in item else {})})
                         for item in args["items"]]
    return args


def _consume(gen: Any) -> dict[str, Any]:
    """逐个消费生成器，记录已产出的条目与随后抛出的异常。"""
    items: list[Any] = []
    if gen is None:
        return {"result": None}
    try:
        for item in gen:
            items.append(_jsonable(item))
    except Exception as exc:  # noqa: BLE001
        return {"result": items, "raised": type(exc).__name__}
    return {"result": items}


def _call(fn: Any, name: str, kwargs: dict[str, Any]) -> dict[str, Any]:
    try:
        args = _step_args(kwargs)
        if name == "get_webhook_message":
            return {"result": _jsonable(fn(args["form"], args["args"]))}
        if name in ("get_items", "mediaserver_items"):
            return _consume(fn(**args))
        return {"result": _jsonable(fn(**args))}
    except Exception as exc:  # noqa: BLE001
        return {"raised": type(exc).__name__}


def _patch_settings(settings: dict[str, Any]) -> Any:
    import app.modules.emby.emby as emby_mod  # noqa: PLC0415

    original = emby_mod.get_runtime_setting

    def _setting(key: str, default: Any = None) -> Any:
        if key in settings:
            return settings[key]
        return original(key, default)

    emby_mod.get_runtime_setting = _setting
    return original


def child_scenarios(_payload: dict[str, Any]) -> list[dict[str, Any]]:
    import app.modules.emby.emby as emby_mod  # noqa: PLC0415
    from app.modules.emby.emby import Emby  # noqa: PLC0415

    out = []
    for scenario in SCENARIOS:
        recorder = _Recorder()
        server, port = _start_mock({**BASE_ROUTES, **scenario["routes"]}, recorder)
        closed = _closed_port()
        original = _patch_settings(scenario["settings"])
        try:
            config = _substitute(scenario["config"], port, closed)
            record: dict[str, Any] = {"id": scenario["id"], "config": scenario["config"],
                                      "sync_libraries": scenario["sync_libraries"], "settings": scenario["settings"]}
            client = Emby(**config, sync_libraries=scenario["sync_libraries"])
            record["init"] = {"user": client.user, "folders": getattr(client, "folders", None),
                              "serverid": getattr(client, "serverid", None)}
            steps = []
            for index, (name, kwargs) in enumerate(scenario["steps"]):
                recorder.step = index
                steps.append({"call": name, "args": kwargs, **_call(getattr(client, name), name, kwargs)})
            record["steps"] = steps
            record["exchanges"] = recorder.exchanges
            out.append(_normalize(record, port, closed))
        finally:
            emby_mod.get_runtime_setting = original
            server.shutdown()
            server.server_close()
    return out


def child_module(_payload: dict[str, Any]) -> list[dict[str, Any]]:
    import app.modules._base.mediaserver as base_mod  # noqa: PLC0415
    import app.modules.emby.emby as emby_mod  # noqa: PLC0415
    from app.domain.context import MediaInfo  # noqa: PLC0415
    from app.modules.emby import EmbyModule  # noqa: PLC0415
    from app.runtime.extensions.service import configure_service_config_reader  # noqa: PLC0415
    from app.schemas.event import AuthCredentials, AuthInterceptCredentials  # noqa: PLC0415
    from app.schemas.types import MediaSource, MediaType  # noqa: PLC0415

    original_events = base_mod.eventmanager
    out = []
    for scenario in MODULE_SCENARIOS:
        recorder = _Recorder()
        server, port = _start_mock({**BASE_ROUTES, **scenario["routes"]}, recorder)
        closed = _closed_port()
        original = _patch_settings(scenario["settings"])
        intercepted: list[dict[str, Any]] = []

        class _Events:
            """替换认证拦截事件：记录事件数据，并按场景取消指定服务。"""

            @staticmethod
            def send_event(etype: Any, data: Any = None, **_kwargs: Any) -> Any:
                intercepted.append({"type": etype.value, "data": _jsonable(data)})
                if data.service in scenario["intercept"]:
                    event = type("E", (), {})()
                    event.event_data = AuthInterceptCredentials(**{**data.model_dump(), "cancel": True})
                    return event
                return None

        base_mod.eventmanager = _Events
        try:
            configs = _substitute(scenario["configs"], port, closed)
            configure_service_config_reader(lambda _key, _configs=configs: _configs)
            record: dict[str, Any] = {"id": scenario["id"], "configs": scenario["configs"],
                                      "settings": scenario["settings"], "intercept": scenario["intercept"]}
            module = EmbyModule()
            try:
                module.init_module()
                record["init"] = {"instances": [str(k) for k in module.get_instances()],
                                  "errors": module.get_init_errors()}
            except Exception as exc:  # noqa: BLE001
                record["init"] = {"raised": type(exc).__name__, "instances": [], "errors": module.get_init_errors()}
            steps = []
            for index, (name, kwargs) in enumerate(scenario["steps"]):
                recorder.step = index
                intercepted.clear()
                args = dict(kwargs)
                if "mediainfo" in args:
                    info = MediaInfo()
                    spec = args["mediainfo"]
                    info.type = MediaType(spec["type"])
                    info.title = spec.get("title")
                    info.year = spec.get("year")
                    if spec.get("media_source"):
                        info.media_source = MediaSource(spec["media_source"])
                        info.media_id = spec.get("media_id")
                    args["mediainfo"] = info
                if "credentials" in args:
                    args["credentials"] = AuthCredentials(**args["credentials"])
                fn = getattr(module, name)
                if name == "mediaserver_items":
                    result = _consume_maybe(fn, _step_args(args))
                elif name == "user_authenticate":
                    try:
                        result = {"result": _jsonable(fn(**args))}
                    except Exception as exc:  # noqa: BLE001
                        result = {"raised": type(exc).__name__}
                else:
                    try:
                        result = {"result": _jsonable(fn(**_step_args(args)))}
                    except Exception as exc:  # noqa: BLE001
                        result = {"raised": type(exc).__name__}
                step = {"call": name, "args": kwargs, **result}
                if name == "user_authenticate":
                    step["intercept_events"] = list(intercepted)
                steps.append(step)
            record["steps"] = steps
            record["exchanges"] = recorder.exchanges
            out.append(_normalize(record, port, closed))
        finally:
            base_mod.eventmanager = original_events
            emby_mod.get_runtime_setting = original
            server.shutdown()
            server.server_close()
    return out


def _consume_maybe(fn: Any, args: dict[str, Any]) -> dict[str, Any]:
    try:
        gen = fn(**args)
    except Exception as exc:  # noqa: BLE001
        return {"raised": type(exc).__name__}
    return _consume(gen)


def child_units(_payload: dict[str, Any]) -> dict[str, Any]:
    from app.application.mediaserver import MediaServerIdentityHelper, format_emby_item  # noqa: PLC0415
    from app.foundation.url import UrlUtils  # noqa: PLC0415
    from app.modules._base.mediaserver import (  # noqa: PLC0415
        emby_episode_numbers,
        emby_latest_watch_state,
        emby_query_params,
    )
    from app.schemas.mediaserver import MediaServerItem  # noqa: PLC0415
    from app.schemas.system import MediaServerConf  # noqa: PLC0415

    def wrap(fn: Any, *args: Any) -> dict[str, Any]:
        try:
            return {"result": _jsonable(fn(*args))}
        except Exception as exc:  # noqa: BLE001
            return {"raised": type(exc).__name__}

    def compat(item: dict[str, Any], source: Any, media_id: Any) -> bool:
        return MediaServerIdentityHelper.is_compatible(MediaServerItem(**item), source, media_id)

    return {
        "format_emby_item": [{"input": v, **wrap(lambda x: format_emby_item(x, server="emby"), v)}
                             for v in FORMAT_ITEM_CASES],
        "from_provider_ids": [{"input": v, **wrap(MediaServerIdentityHelper.from_provider_ids, v)}
                              for v in PROVIDER_CASES],
        "is_compatible": [{"item": i, "media_source": s, "media_id": m, **wrap(compat, i, s, m)}
                          for i, s, m in COMPAT_CASES],
        "episode_numbers": [{"input": v, **wrap(emby_episode_numbers, v)} for v in EPISODE_NUMBER_CASES],
        "query_params": [{"query": q, **wrap(lambda x: emby_query_params(_query(x) if x is not None else None), q)}
                         for q in QUERY_PARAM_CASES],
        "latest_watch_state": [{"item": i, "query": q,
                                **wrap(lambda a, b: emby_latest_watch_state(a, _query(b) if b is not None else None),
                                       i, q)} for i, q in WATCH_STATE_CASES],
        "standardize_base_url": [{"input": v, **wrap(UrlUtils.standardize_base_url, v)} for v in BASE_URL_CASES],
        "mediaserver_conf": [{"input": v, **wrap(lambda x: MediaServerConf.model_validate(x), v)} for v in CONF_CASES],
    }


CHILDREN = {"scenarios": child_scenarios, "module": child_module, "units": child_units}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------


def _run_child(mode: str, python_repo: str) -> Any:
    tmp = tempfile.mkdtemp(prefix="mpemby-")
    try:
        env = {"PATH": BASE_PATH, "HOME": tmp, "TZ": "UTC", "CONFIG_DIR": tmp + "/config",
               "MOVIEPILOT_SECRETS_DIR": "false", "LC_ALL": "C.UTF-8"}
        os.mkdir(tmp + "/config")
        process = subprocess.run(
            [sys.executable, "-I", "-B", "-X", "utf8", os.path.abspath(__file__), "--child", mode,
             "--python-repo", python_repo],
            input="{}", env=env, cwd=tmp, capture_output=True, text=True, check=False,
        )
        if process.returncode != 0:
            raise SystemExit(f"子进程失败（{mode}）：\n{process.stderr}")
        return json.loads(process.stdout.rstrip("\n").split("\n")[-1])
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
        "packages": {name: metadata.version(name) for name in ("requests", "urllib3", "pydantic")},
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
        sys.path.insert(0, python_repo)
        sys.stdin.read()
        result = CHILDREN[args.child]({})
        # 日志会写到标准输出；最后一行只放 ASCII JSON。
        sys.stdout = sys.__stdout__
        print(json.dumps(result))
        return 0

    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    normalization = {
        "port": "模拟服务端口写成 <port>，关闭端口写成 <closed_port>",
        "request_headers": list(RECORDED_REQUEST_HEADERS),
        "query": "查询串按收到的原文记录（requests 的 urlencode/quote_plus 编码）",
        "credentials": {"apikey": APIKEY, "access_token": ACCESS_TOKEN, "passwords": PASSWORDS},
    }
    scenarios = _run_child("scenarios", python_repo)
    module = _run_child("module", python_repo)
    units = _run_child("units", python_repo)
    _write(output / "scenarios.json", {
        "meta": _meta(python_repo, {"count": len(scenarios), "normalization": normalization}),
        "scenarios": scenarios,
    })
    _write(output / "module.json", {
        "meta": _meta(python_repo, {"count": len(module), "normalization": normalization}),
        "scenarios": module,
    })
    _write(output / "units.json", {"meta": _meta(python_repo, {"counts": {k: len(v) for k, v in units.items()}}),
                                   **units})
    exchanges = sum(len(s["exchanges"]) for s in scenarios + module)
    print(f"客户端场景 {len(scenarios)} 个、模块场景 {len(module)} 个（共 {exchanges} 次请求），纯函数样例已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
