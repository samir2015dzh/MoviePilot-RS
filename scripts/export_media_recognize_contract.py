#!/usr/bin/env python3
"""导出识别、手动刮削与过滤规则测试接口的契约（工单 #90），供 Rust 移植对照。

在 Python 版（MoviePilot 5e9c74d）的虚拟环境中运行，调用真实端点、识别链、刮削链与过滤模块：

- ``recognize.json``：``/media/recognize``、``/media/recognize2``、``/media/recognize_file``、
  ``/media/recognize_file2``。TMDB、豆瓣与图床由本机模拟代理按场景应答；第三方客户端用的两个接口走真实的
  API 令牌校验（固定值），另覆盖登录令牌、缺少令牌与参数校验；
- ``scrape.json``：``POST /media/scrape/{storage}``。每次请求前按场景重建目录树，记录响应、发出的请求与请求后的
  目录树（NFO 全文，图片摘要）。标了 ``deviation`` 的场景 Rust 有意不同，文件与差异见该字段；
- ``ruletest.json``：``/system/ruletest``。规则组与自定义规则由配置替身给出，过滤走真实 ``FilterModule``。

不访问外网，不需要数据库。

用法::

    /home/user/MoviePilot/.venv/bin/python scripts/export_media_recognize_contract.py \
        --python-repo /home/user/MoviePilot --output-dir contracts/media_recognize
"""

import argparse
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


api = _load("export_media_api_contract")
scraping = _load("export_scraping_contract")
rec, transfer = api.rec, api.transfer

GENERATOR = "scripts/export_media_recognize_contract.py"
MOVIE, TV, TMDB, DOUBAN = api.MOVIE, api.TV, api.TMDB, api.DOUBAN
ANONYMOUS = api.ANONYMOUS
API_KEY = "test-api-key-0123456789"
ADMIN, MANAGER, USER = "admin", "manager", "user"
PRINCIPALS = {name: {"id": i, "name": name, "is_superuser": name == ADMIN, "permissions": {"manage": True} if name == MANAGER else {}}
              for i, name in enumerate((ADMIN, MANAGER, USER), 1)}
api.PRINCIPALS = PRINCIPALS
ROOT = "<root>"
SCRAPE_BASELINE = {"FANART_ENABLE": False, "SCRAP_SOURCE": TMDB, "SCRAP_SEASON_IMAGE_TO_ROOT": True, "SCRAP_IMAGE_ALIAS": True,
                   "SCRAP_4K_BACKGROUND": True, "TMDB_SCRAP_ORIGINAL_IMAGE": False}
FIGHT = rec.FIGHT_CLUB_TITLE
EMPTY = [rec.tmdb(f"/search/{kind}", rec.EMPTY_SEARCH) for kind in ("movie", "tv", "multi")]
get = api.get


# ---------------------------------------------------------------------------
# recognize：输入
# ---------------------------------------------------------------------------
def by_title(title: str, *query: tuple[str, str], path: str = "/media/recognize", **extra: Any) -> dict[str, Any]:
    return get(path, ("title", title), *query, **extra)


def by_file(name: str, *query: tuple[str, str], path: str = "/media/recognize_file", **extra: Any) -> dict[str, Any]:
    return get(path, ("path", name), *query, **extra)


def third_party(path: str, *query: tuple[str, str]) -> list[dict[str, Any]]:
    """API 令牌接口：令牌正确、错误、缺失，以及只带登录令牌。"""
    return [get(path, *query, ("token", API_KEY), user=ANONYMOUS), get(path, *query, ("token", "wrong"), user=ANONYMOUS),
            get(path, *query, ("token", ""), user=ANONYMOUS), get(path, *query, user=ANONYMOUS),
            get(path, *query, ("apikey", API_KEY), user=ANONYMOUS), get(path, *query, user=USER),
            get(path, *query, user=ANONYMOUS, headers={"X-API-KEY": API_KEY}),
            get(path, *query, ("token", API_KEY), user=ANONYMOUS, headers={"X-API-KEY": "wrong"}),
            get(path, ("token", API_KEY), user=ANONYMOUS), get(path, user=ANONYMOUS)]


def recognize_scenarios() -> list[dict[str, Any]]:
    movie_path = f"/media/movies/Fight Club (1999)/{FIGHT}.mkv"
    show_path = "/media/tv/Breaking Bad/Season 1/Breaking.Bad.S01E01.mkv"
    broken = [rec.tmdb(f"/search/{kind}", rec.js({"status_message": "x"}, 500)) for kind in ("movie", "tv", "multi")]
    return [
        {"name": "title_movie", "routes": rec.FIGHT_CLUB, "requests": [
            by_title(FIGHT), by_title(FIGHT, ("subtitle", "搏击俱乐部 国英双语 中字")), by_title(FIGHT, ("media_source", TMDB)),
            by_title(FIGHT, ("media_source", "tmdb")), by_title(FIGHT, ("custom_words", "")), by_title(FIGHT, user=ANONYMOUS)]},
        {"name": "title_custom_words", "routes": [*rec.FIGHT_CLUB, *EMPTY], "requests": [
            by_title("XYZ.Movie.1999.1080p", ("custom_words", "XYZ\\.Movie => Fight.Club")),
            by_title("XYZ.Movie.1999.1080p", ("custom_words", "ABC => D\n\nXYZ\\.Movie => Fight.Club"))]},
        {"name": "title_as_path", "routes": rec.FIGHT_CLUB + rec.BREAKING_BAD, "requests": [
            by_title(movie_path), by_title(show_path), by_title(show_path.replace("/", "\\")), by_title(show_path.replace(".mkv", ".MKV")),
            by_title("Breaking Bad/Season 1/Breaking.Bad.S01E02.mkv"), by_title(movie_path, ("custom_words", "1999 => 1999"))]},
        {"name": "title_not_a_media_path", "routes": EMPTY, "requests": [
            by_title("Unknown Show/第2集"), by_title("/media/tv/Unknown Show/notes.txt"), by_title("https://site.example/Unknown.Show.S01E01.mkv")]},
        {"name": "title_not_found", "routes": EMPTY, "requests": [
            by_title("Unknown.Thing.2099.1080p"), by_title("1080p"), by_title(""), by_title("Unknown Thing", ("subtitle", ""))]},
        {"name": "title_douban", "routes": rec.DUNE_DOUBAN, "requests": [by_title("Dune.2021.1080p", ("media_source", DOUBAN))]},
        {"name": "title_douban_tv", "routes": rec.AOT_DOUBAN, "requests": [by_title("进击的巨人.S02E01.2017.1080p", ("media_source", DOUBAN))]},
        {"name": "title_source_failure", "routes": broken, "requests": [by_title(FIGHT)]},
        {"name": "title_validation", "routes": [], "requests": [
            get("/media/recognize"), by_title(FIGHT, ("media_source", "netflix")), by_title(FIGHT, ("media_source", ""))]},
        {"name": "title_api_token", "routes": rec.FIGHT_CLUB, "requests": third_party("/media/recognize2", ("title", FIGHT))},
        {"name": "file_movie", "routes": rec.FIGHT_CLUB, "requests": [
            by_file(movie_path), by_file(movie_path, ("media_source", TMDB)), by_file(movie_path.replace(".mkv", ".zh.srt")),
            by_file(movie_path, user=ANONYMOUS)]},
        {"name": "file_tv", "routes": rec.BREAKING_BAD, "requests": [by_file(show_path), by_file("Breaking Bad/Season 1/Breaking.Bad.S01E02.mkv")]},
        # 磁盘上存在与不存在的路径得到同样形式的结果，都只解析文本。
        {"name": "file_existence_is_not_revealed", "routes": EMPTY, "requests": [
            by_file("/etc/passwd"), by_file("/etc/passwd-does-not-exist"), by_file("/"), by_file("")]},
        {"name": "file_validation", "routes": [], "requests": [get("/media/recognize_file"), by_file(movie_path, ("media_source", "netflix"))]},
        {"name": "file_api_token", "routes": rec.FIGHT_CLUB, "requests": third_party("/media/recognize_file2", ("path", movie_path))},
    ]


# ---------------------------------------------------------------------------
# scrape：输入
# ---------------------------------------------------------------------------
def scrape(path: str | None, *query: tuple[str, str], storage: str = "local", kind: str | None = "dir", user: str = ADMIN,
           **extra: Any) -> dict[str, Any]:
    body: dict[str, Any] = {"storage": extra.pop("item_storage", "local"), "path": path}
    if kind:
        body |= {"type": kind, "name": Path(path or "/").name}
    if kind == "file":
        body |= {"basename": Path(path or "/").stem, "extension": Path(path or "/").suffix[1:]}
    return {"method": "POST", "path": f"/media/scrape/{storage}", "query": [list(pair) for pair in query], "user": user, "body": body, **extra}


def scrape_scenarios() -> list[dict[str, Any]]:
    tmdb, ok, route, img = rec.tmdb, rec.ok, rec.route, scraping._img  # noqa: SLF001
    cdn = "image.tmdb.org"

    def picture(name: str, answer: dict[str, Any]) -> dict[str, Any]:
        return route(cdn, f"/t/p/original/{name}.jpg", answer)

    images = [tmdb("/movie/550/images", ok("tmdb", "movie_550_images"))]
    posters = [picture("qkrH7rjYKU4KOwwIl6wF6H3ISvm", img("jpeg_a")), picture("c6OLXfKAk5BKeR6broC8pYiCquX", img("jpeg_b")),
               route(cdn, "/t/p/original/km7Yl5UOL6TCJhoy64aorGC2c31.png", img("png_b", "image/png"))]
    movie_routes = [*rec.FIGHT_CLUB, *images, *posters]
    by_id = [*movie_routes, tmdb("/tv/550", rec.TMDB_NOT_FOUND)]
    movie = f"{ROOT}/movies/Fight Club (1999)"
    movie_file = f"{movie}/Fight.Club.1999.1080p.mkv"
    tree = {"movies/Fight Club (1999)/Fight.Club.1999.1080p.mkv": "video", "movies/Fight Club (1999)/Fight.Club.1999.1080p.zh.srt": "sub"}
    existing = {**tree, "movies/Fight Club (1999)/Fight.Club.1999.1080p.nfo": "old", "movies/Fight Club (1999)/poster.jpg": "old-poster",
                "movies/Fight Club (1999)/fanart.jpg": "old-fanart"}
    show = f"{ROOT}/tv/Breaking Bad (2008)"
    show_tree = {"tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E01.mkv": "e1", "tv/Breaking Bad (2008)/Season 1/Breaking.Bad.S01E02.mkv": "e2",
                 "tv/Breaking Bad (2008)/Season 1/notes.txt": "n"}
    show_routes = [
        *rec.BREAKING_BAD, tmdb("/search/movie", rec.EMPTY_SEARCH), tmdb("/movie/1396", rec.TMDB_NOT_FOUND), tmdb("/tv/1396/season/1", ok("tmdb", "tv_1396_season_1")),
        tmdb("/tv/1396/images", rec.js({"id": 1396, "backdrops": [], "logos": [], "posters": []})),
        picture("ztkUQFLlC19CCMYHW9o1zWhJRNq", img("jpeg_a")), picture("tsRy63Mu5cu8etL1X7ZLyf7UP1M", img("png_a", "image/png")),
        picture("91EIXdWxmp2mHNRsSuDW3WyDJLj", img("jpeg_c")), picture("ydlY3iPfeOAvu8gVqrxPoMvzNCn", img("webp_a", "image/webp")),
        picture("AbMoecO0ZZio0LcgeLxlzdyGs6X", img("jpeg_b")), picture("rqliuvX7NdknSHu5qaSDfESplQi", img("jpeg_a"))]
    selected = (("media_source", TMDB), ("media_id", "550"))
    return [
        {"name": "movie_dir", "tree": tree, "routes": movie_routes, "requests": [scrape(movie)]},
        {"name": "movie_file", "tree": tree, "routes": movie_routes, "requests": [scrape(movie_file, kind="file")]},
        {"name": "movie_overwrites_existing", "tree": existing, "routes": movie_routes, "requests": [scrape(movie)]},
        {"name": "movie_switches", "tree": existing, "switchs": {"movie_nfo": "missingonly", "movie_poster": "跳过", "movie_backdrop": "覆盖"},
         "routes": movie_routes, "requests": [scrape(movie)]},
        {"name": "movie_by_identity", "tree": {"dl/a.mkv": "v"}, "routes": by_id, "requests": [
            scrape(f"{ROOT}/dl/a.mkv", *selected, ("type_name", MOVIE), kind="file"),
            scrape(f"{ROOT}/dl/a.mkv", ("media_source", " TMDB "), ("media_id", " 550 "), ("type_name", MOVIE), kind="file"),
            scrape(f"{ROOT}/dl/a.mkv", *selected, kind="file")]},
        {"name": "identity_not_found", "tree": {"dl/a.mkv": "v"}, "routes": [tmdb("/movie/999", rec.TMDB_NOT_FOUND), tmdb("/tv/999", rec.TMDB_NOT_FOUND)],
         "requests": [scrape(f"{ROOT}/dl/a.mkv", ("media_source", TMDB), ("media_id", "999"), ("type_name", MOVIE), kind="file")]},
        {"name": "movie_by_source", "tree": tree, "routes": movie_routes, "requests": [scrape(movie, ("media_source", TMDB))]},
        {"name": "movie_by_douban_identity", "tree": {"dl/a.mkv": "v"}, "routes": [
            *rec.DUNE_DOUBAN, route("img9.doubanio.com", "/view/photo/m_ratio_poster/public/p2937593964.webp", img("jpeg_a")),
            rec.frodo("/movie/3001114/photos", rec.js({"photos": [{"image": {"large": {"url": "https://img1.doubanio.com/view/photo/l/public/p1.jpg"}}}]})),
            route("img1.doubanio.com", "/view/photo/l/public/p1.jpg", img("jpeg_b"))], "requests": [
            scrape(f"{ROOT}/dl/a.mkv", ("media_source", DOUBAN), ("media_id", "3001114"), ("type_name", MOVIE), kind="file")]},
        {"name": "tv_episode_group", "tree": {"tv/Shingeki no Kyojin/Season 1/Shingeki.no.Kyojin.S01E01.mkv": "e1"},
         "routes": [*rec.AOT, tmdb("/tv/1429/images", rec.js({"id": 1429, "backdrops": [], "logos": [], "posters": []}))], "requests": [
            scrape(f"{ROOT}/tv/Shingeki no Kyojin/Season 1/Shingeki.no.Kyojin.S01E01.mkv", ("media_source", TMDB), ("media_id", "1429"), ("type_name", TV),
                   ("episode_group", api.AOT_GROUP), kind="file")]},
        {"name": "tv_root", "tree": show_tree, "routes": show_routes, "requests": [scrape(show)]},
        {"name": "tv_season", "tree": show_tree, "routes": show_routes, "requests": [scrape(f"{show}/Season 1")]},
        {"name": "tv_episode", "tree": show_tree, "routes": show_routes, "requests": [
            scrape(f"{show}/Season 1/Breaking.Bad.S01E01.mkv", kind="file"),
            scrape(f"{show}/Season 1/Breaking.Bad.S01E02.mkv", ("media_source", TMDB), ("media_id", "1396"), ("type_name", TV), kind="file")]},
        {"name": "unrecognized", "tree": {"dl/Unknown.Thing.2099.mkv": "v"}, "routes": EMPTY, "requests": [
            scrape(f"{ROOT}/dl/Unknown.Thing.2099.mkv", kind="file")]},
        {"name": "missing_path", "tree": tree, "routes": movie_routes, "requests": [
            scrape(f"{ROOT}/movies/Fight Club (1999)/Fight.Club.1999.2160p.mkv", kind="file"), scrape(f"{ROOT}/gone/Fight Club (1999)")]},
        {"name": "not_a_media_file", "tree": {"movies/Fight Club (1999)/Fight.Club.1999.txt": "x"}, "routes": movie_routes, "requests": [
            scrape(f"{movie}/Fight.Club.1999.txt", kind="file")]},
        {"name": "item_without_details", "tree": tree, "routes": movie_routes, "requests": [
            scrape(movie, kind=None), scrape(movie, item_storage=""), scrape(movie, item_storage=None)]},
        {"name": "invalid_parameters", "tree": tree, "routes": [], "requests": [
            scrape(""), scrape(None), scrape(movie, ("media_id", "")), scrape(movie, ("media_id", "  ")), scrape(movie, ("media_id", "550")),
            scrape(movie, ("media_source", TMDB), ("media_id", "0")), scrape(movie, ("media_source", TMDB), ("media_id", " ")),
            scrape(movie, ("media_source", "imdb"), ("media_id", "0137523")), scrape(movie, ("media_source", "imdb"), ("media_id", "tt")),
            scrape(movie, ("media_source", "imdb"), ("media_id", "ttabc")), scrape(movie, ("media_source", "netflix")),
            scrape(movie, ("type_name", "动画")), scrape(movie, ("type_name", "movie")), {**scrape(movie), "body": []}, {**scrape(movie), "body": {"path": 1}}, {**scrape(movie), "raw": "{"},
            {k: v for k, v in scrape(movie).items() if k != "body"}]},
        {"name": "permissions", "tree": tree, "routes": [], "requests": [scrape(movie, user=USER)]},
        # 以下场景 Rust 有意不同。
        {"name": "image_failure", "tree": tree, "routes": [*rec.FIGHT_CLUB, *images, picture("qkrH7rjYKU4KOwwIl6wF6H3ISvm", rec.js({}, 500)), *posters[1:]],
         "deviation": {"reason": "Python 只把没能下载的图片写进日志，消息里看不出；Rust 在消息里写明数量，是否成功不变。",
                       "message": "Fight Club (1999) 刮削完成，1 张图片未能下载或保存"},
         "requests": [scrape(movie)]},
        {"name": "removed_storage", "tree": tree, "routes": movie_routes,
         "deviation": {"reason": "已裁定去掉的存储在识别之前直接返回不支持；Python 按路径识别后仍会尝试刮削。", "message": "不支持的存储类型：alist",
                       "unchanged": True},
         "requests": [scrape(movie, storage="alist"), scrape(movie, item_storage="alist")]},
    ]


# ---------------------------------------------------------------------------
# ruletest：输入
# ---------------------------------------------------------------------------
def group(name: str, rule: str | None, **extra: Any) -> dict[str, Any]:
    return {"name": name, "rule_string": rule, "media_type": "", "category": "", **extra}


RULE_GROUPS = [
    group("清晰度", "4K & BLU > 1080P & BLU > 1080P > 720P"), group("排除", "1080P & !BLU > !4K & !720P"), group("括号", "(4K | 1080P) & (H264 | H265)"),
    group("空规则", ""), group("无规则", None), group("仅电影", "1080P", media_type=MOVIE), group("仅剧集", "720P", media_type=TV),
    group("其他分类", "720P", media_type=MOVIE, category="动画电影"), group("缺少括号", "4K & ("), group("连续运算符", "1080P & & BLU"),
    group("后面层级有错", "1080P > 4K & ("), group("前面层级有错", "( > 1080P"), group("未知规则", "NOPE > 1080P"), group("只有未知规则", "NOPE"),
    group("只有大于号", ">"), group("促销", "FREE"), group("国语", "CNVOI > 1080P"), group("中字", "CNSUB > 1080P"),
    group("自定义", "MINE > 1080P"), group("坏正则", "BADRE"), group("排除坏正则", "BADEX"), group("体积下限", "SIZEMIN"), group("体积上限", "SIZEMAX"),
    group("体积区间", "SIZERANGE"), group("体积无效", "SIZEBAD"), group("体积未知格式", "SIZEODD"), group("做种", "SEED"), group("做种为零", "SEEDZERO"),
    group("做种无效", "SEEDBAD"), group("发布时间", "PUBMIN"), group("发布时间区间", "PUBRANGE"), group("覆盖内置", "BLURAY"),
    # 自定义规则编号含下划线时解析不了；同名规则组返回第一个的定义，过滤用最后一个。
    group("下划线编号", "MY_RULE > 1080P"), group("重名", "1080P"), group("重名", "720P"), {"name": "缺字段", "rule_string": "1080P"},
]


def custom(rule_id: str, **values: Any) -> dict[str, Any]:
    return {"id": rule_id, "name": rule_id, "include": "", "exclude": "", "size_range": "", "seeders": "", "publish_time": "", **values}


CUSTOM_RULES = [
    custom("MINE", include="Fight|俱乐部", exclude="REMUX"), custom("BADRE", include="(1080p"), custom("BADEX", exclude="[z-a]"), custom("SIZEMIN", size_range=">1000"),
    custom("SIZEMAX", size_range="<5000"), custom("SIZERANGE", size_range="1000-5000"), custom("SIZEBAD", size_range="大-小"),
    custom("SIZEODD", size_range="1000"), custom("SEED", seeders="5"), custom("SEEDZERO", seeders="0"), custom("SEEDBAD", seeders="很多"),
    custom("PUBMIN", publish_time="60"), custom("PUBRANGE", publish_time="0-60"), custom("BLURAY", include="不会命中"), custom("MY_RULE", include="Fight"),
]


def rule_test(title: str | None, name: str | None, *query: tuple[str, str], **extra: Any) -> dict[str, Any]:
    pairs = [(key, value) for key, value in (("title", title), ("rulegroup_name", name)) if value is not None]
    return get("/system/ruletest", *pairs, *query, **extra)


def ruletest_scenarios() -> list[dict[str, Any]]:
    uhd, remux = "Fight.Club.1999.2160p.UHD.BluRay.x265-WiKi", "Fight.Club.1999.1080p.BluRay.REMUX.AVC-WiKi"
    web, low = "Fight.Club.1999.1080p.WEB-DL.H264-WiKi", "Fight.Club.1999.720p.BluRay.x264-WiKi"
    names = list(dict.fromkeys(item["name"] for item in RULE_GROUPS))
    return [
        {"name": "movie_each_group", "routes": rec.FIGHT_CLUB, "requests": [rule_test(FIGHT, name) for name in names]},
        {"name": "movie_priorities", "routes": rec.FIGHT_CLUB, "requests": [
            rule_test(title, name) for title in (uhd, remux, web, low) for name in ("清晰度", "排除", "括号", "自定义")]},
        {"name": "subtitle", "routes": rec.FIGHT_CLUB, "requests": [
            rule_test(FIGHT, "中字", ("subtitle", "搏击俱乐部 国语配音 简繁中字")), rule_test(FIGHT, "国语", ("subtitle", "国语配音")),
            rule_test(FIGHT, "国语", ("subtitle", "")), rule_test("Fight.Club.1999", "清晰度", ("subtitle", "1080p BluRay"))]},
        {"name": "tv", "routes": rec.BREAKING_BAD, "requests": [
            rule_test("Breaking.Bad.S01E01.1080p.BluRay.x264-GRP", name) for name in ("清晰度", "仅电影", "仅剧集", "体积上限")]},
        {"name": "group_not_found", "routes": [], "requests": [rule_test(FIGHT, "不存在"), rule_test(FIGHT, ""), rule_test(FIGHT, "清晰度 ")]},
        {"name": "unrecognized", "routes": EMPTY, "requests": [rule_test("Unknown.Thing.2099.1080p", "清晰度"), rule_test("", "清晰度")]},
        {"name": "validation", "routes": [], "requests": [
            rule_test(None, "清晰度"), rule_test(FIGHT, None), rule_test(None, None), rule_test(FIGHT, "清晰度", user=ANONYMOUS), rule_test(None, None, user=ANONYMOUS)]},
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def patch_recognition() -> None:
    """识别契约的模拟代理另加图床主机与图片应答。"""
    hosts = "HOSTS = (" + ", ".join(repr(h) for h in scraping.CHAIN_HOSTS if h != api.FANART) + ', "api.themoviedb.org", '
    for old, new in (('HOSTS = ("api.themoviedb.org", ', hosts),
                     ('        elif "json" in spec:\n',
                      '        elif "image" in spec:\n            body = __import__("base64").b64decode(payload["images"][spec["image"]])\n'
                      '            content_type = spec.get("content_type", "image/jpeg")\n        elif "json" in spec:\n')):
        if rec.CHILD_CODE.count(old) != 1:
            raise SystemExit(f"识别契约脚本已变化：{old}")
        rec.CHILD_CODE = rec.CHILD_CODE.replace(old, new)


class Kit:
    """真实端点与识别、刮削链的接线。"""

    def __init__(self, payload_: dict[str, Any]) -> None:
        patch_recognition()
        self.recognition = api.Recognition(payload_)
        self.scope = scope = self.recognition.scope
        injected = scraping.CHAIN_INJECTION
        body = injected[:injected.index("_orig_run_call = run_call")]
        exec(compile(body, "scraping", "exec"), scope)  # noqa: S102
        # 识别契约只把豆瓣的异步客户端接到模拟代理，手动刮削走同步客户端。
        module, url = scope["apiv2"], scope["PROXY_URL"]
        requests = module.RequestUtils
        module.RequestUtils = lambda **kwargs: requests(**{"proxies": {"http": url, "https": url}, **kwargs})
        from types import SimpleNamespace  # noqa: PLC0415

        from app.adapters.web.security import access  # noqa: PLC0415
        from app.api.endpoints import system  # noqa: PLC0415
        from app.chain.search.facade import SearchChain  # noqa: PLC0415

        self.system = system
        self.recognition.settings.API_TOKEN = API_KEY
        # 真实校验 API 令牌本身；账号有效性由身份服务负责，这里视为有效。
        access._superuser_token_payload_provider = lambda: SimpleNamespace(sub=1, username=ADMIN, super_user=True)  # noqa: SLF001
        endpoint, build, signed_in = api.make_client(None)
        endpoint.MediaChain = system.MediaChain = lambda: scope["make_chain"]("media")
        endpoint.ScrapingChain = scope["_scraping_chain"]
        media_extensions = tuple(self.recognition.settings.RMT_MEDIAEXT)
        endpoint.get_api_runtime_config_snapshot = lambda: SimpleNamespace(media_extensions=media_extensions)

        def search_chain() -> Any:
            chain = object.__new__(SearchChain)
            chain.__dict__.update(scope["make_chain"]("media").__dict__)
            return chain

        system.SearchChain = search_chain
        self.build, self.signed_in = build, signed_in

    def client(self, overrides: dict[Any, Any]) -> Any:
        client = self.build(overrides)
        client.app.include_router(self.system.router, prefix="/api/v1/system")
        return client

    def exchange(self, client: Any, anonymous: Any, request: dict[str, Any]) -> dict[str, Any]:
        if request["user"] == ANONYMOUS and request.get("headers"):
            response = anonymous.request(request["method"], "/api/v1" + request["path"], params=[tuple(p) for p in request["query"]], headers=request["headers"])
            return {"status": response.status_code, "json": response.json()}
        # 第三方接口不认登录令牌：换用真实校验的客户端。
        return api.exchange(anonymous if request["path"].endswith("2") else client, anonymous, request)


def run(payload_: dict[str, Any], prepare: Any, before: Any = None, after: Any = None) -> dict[str, Any]:
    kit = Kit(payload_)
    prepare(kit)
    scenarios = []
    with kit.client(kit.signed_in) as client, kit.client({}) as anonymous:
        for scenario in payload_["scenarios"]:
            kit.recognition.start(scenario)
            if payload_["mode"] == "ruletest":
                kit.scope["CATALOG"].modules.append(kit.filter)
            exchanges = []
            for request in scenario["requests"]:
                sent = before(kit, scenario, request) if before else request
                response = kit.exchange(client, anonymous, sent)
                extra = after(kit) if after else {}
                exchanges.append({"request": request, "response": response, **extra, **kit.recognition.take(scenario["name"])})
            scenarios.append({**{k: v for k, v in scenario.items() if k != "requests"}, "exchanges": exchanges})
    kit.recognition.finish()
    text = json.dumps(scenarios, ensure_ascii=False)
    root = kit.scope["ROOT"][0]
    return {"scenarios": json.loads(text.replace(root, ROOT) if root else text)}


def child_recognize(payload_: dict[str, Any]) -> dict[str, Any]:
    return run(payload_, lambda kit: None)


def child_scrape(payload_: dict[str, Any]) -> dict[str, Any]:
    root = Path(payload_["tmp"]) / "root"

    def before(kit: Any, scenario: dict[str, Any], request: dict[str, Any]) -> dict[str, Any]:
        shutil.rmtree(root, ignore_errors=True)
        root.mkdir()
        kit.scope["ROOT"][0] = str(root)
        kit.scope["SWITCHS"][0] = scenario.get("switchs")
        kit.scope["_build_tree"](scenario["tree"])
        return json.loads(json.dumps(request, ensure_ascii=False).replace(ROOT, str(root)))

    return run(payload_, lambda kit: None, before, lambda kit: {"final_tree": kit.scope["_tree"]()})


def child_ruletest(payload_: dict[str, Any]) -> dict[str, Any]:
    def prepare(kit: Kit) -> None:
        from app.modules.filter import FilterModule  # noqa: PLC0415

        values = {"UserFilterRuleGroups": RULE_GROUPS, "CustomFilterRules": CUSTOM_RULES}

        class Config(kit.scope["_CounterStub"]):  # type: ignore[misc, name-defined]
            def get(self, key: Any = None) -> Any:
                return values.get(getattr(key, "value", key))

        kit.scope["configure_system_config"](Config())
        kit.filter = FilterModule()  # type: ignore[attr-defined]
        kit.filter.init_module()  # type: ignore[attr-defined]

    return {"rule_groups": RULE_GROUPS, "custom_rules": CUSTOM_RULES, **run(payload_, prepare)}


CHILDREN = {"recognize": (recognize_scenarios, child_recognize), "scrape": (scrape_scenarios, child_scrape), "ruletest": (ruletest_scenarios, child_ruletest)}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--only", choices=sorted(CHILDREN))
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read())
        result = CHILDREN[args.child][1](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        sys.stdout.flush()
        os._exit(0)  # 模拟服务的线程不等待
    if not args.output_dir:
        parser.error("需要 --output-dir")
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    images = scraping._image_materials()  # noqa: SLF001
    for mode in CHILDREN if args.only is None else [args.only]:
        scenarios = CHILDREN[mode][0]()
        baseline = {**rec.BASELINE, **(SCRAPE_BASELINE if mode == "scrape" else {})}
        with tempfile.TemporaryDirectory(prefix="mp90c-") as tmp:
            document = transfer._run_child(mode, python_repo, {  # noqa: SLF001
                "tmp": tmp, "material": api.MATERIAL, "images": images, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "fake_uid": rec.FAKE_UID,
                "load_ts": rec.LOAD_TS, "baseline": baseline, "scenarios": scenarios, "mode": mode})
        used = {r["image"] for s in scenarios for route in s["routes"] for r in route["responses"] if "image" in r}
        document = {"environment": {"baseline": baseline, "fake_key": rec.FAKE_KEY, "fake_key2": rec.FAKE_KEY2, "load_ts": rec.LOAD_TS, "call_ts": rec.CALL_TS,
                                    "api_key": API_KEY},
                    "principals": PRINCIPALS, "materials": api._materials(scenarios),  # noqa: SLF001
                    **({"images": {name: images[name] for name in sorted(used)}} if used else {}), **document}
        counts = {"scenarios": len(scenarios), "exchanges": sum(len(s["exchanges"]) for s in document["scenarios"])}
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **counts})  # noqa: SLF001
        transfer._write(Path(args.output_dir) / f"{mode}.json", {"meta": meta, **document})  # noqa: SLF001
        print(f"{mode}：{counts}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
