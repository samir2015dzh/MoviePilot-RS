#!/usr/bin/env python3
"""
从 Python 版导出内置插件“订阅规则自动填充”的契约（工单 #100）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓与插件仓，不联网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_group_contract.py \\
        --python-repo /path/to/MoviePilot --plugin-repo /path/to/thsrite/MoviePilot-Plugins \\
        --output-dir contracts/subscribe_group --pg-url postgresql://postgres@127.0.0.1:55432/postgres

真实代码：插件仓 ``plugins.v3/subscribegroup``（不复制进本仓），主程序的插件基类、``SubscribeOper``、``DownloadHistoryOper``、
``SiteOper``、``SystemConfigOper``、``MetaInfo``、插件配置与数据的存取。数据库是一次性库。替身只有媒体识别，按场景给出二级分类。

输出：

- ``scenarios.json``：每个场景的订阅、下载历史、系统配置、插件配置与数据，每一步事件之后的订阅字段、新增历史、已处理标记与识别调用；
- ``config.json``：登记信息、配置解析结果、识别文字到规则的换算、数据页、表单。

规范化：历史时间检查格式后写成 ``TIME``。数据全部是合成的。
"""

from __future__ import annotations

import argparse
import atexit
import copy
import importlib.util
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_subscribe_group_contract.py"
SCRIPTS = Path(__file__).resolve().parent
FIELDS = ("include", "exclude", "sites", "filter_groups", "resolution", "quality", "effect", "save_path")


def _load(name: str) -> Any:
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
SITES = [
    {"id": 1, "name": "观众", "domain": "alpha.example", "url": "https://alpha.example/", "is_active": True},
    {"id": 2, "name": "红叶PT", "domain": "beta.example", "url": "https://beta.example/", "is_active": True},
    {"id": 3, "name": "停用站", "domain": "gamma.example", "url": "https://gamma.example/", "is_active": False},
]
GROUPS = [{"name": "组一", "rule_string": "4K", "media_type": "", "category": ""}, {"name": "组二", "rule_string": "1080P", "media_type": "", "category": ""}]
DETAILS = ["资源质量", "分辨率", "特效", "制作组", "站点"]
RULES = (
    "category:日番,动漫#include:.*(CR.*简繁|简繁英)#exclude:预告#sites:观众, 红叶pt ,停用站#filter_groups:组二,组一"
    "#resolution:1080p#quality:WEB-DL#effect:HDR#savepath:/媒体/{name}\n"
    "category:电影分类#quality:Remux#savepath:/电影\n"
    "category:只有质量#quality:BluRay"
)


def subscribe(index: int, **rest: Any) -> dict[str, Any]:
    return {"id": index, "name": f"合成剧{index}", "year": "2024", "type": "电视剧", "season": 1, "media_source": "themoviedb",
            "media_id": str(100 + index), "state": "R", "username": "contract", **rest}


def download(index: int, **rest: Any) -> dict[str, Any]:
    """``index`` 号订阅的下载历史。"""
    return {"path": "/downloads", "type": "电视剧", "title": f"合成剧{index}", "media_source": "themoviedb", "media_id": str(100 + index),
            "seasons": "S01", "download_hash": f"{index:040x}", "date": "2026-01-01 00:00:00", **rest}


def config(**rest: Any) -> dict[str, Any]:
    return {"enabled": True, "category": True, "clear": False, "clear_handle": False, "update_details": DETAILS, "update_confs": RULES, **rest}


def subscribed(index: int, category: Any = "日番", **rest: Any) -> dict[str, Any]:
    media = {"type": "电视剧", "title": f"合成剧{index}", "media_source": "themoviedb", "media_id": str(100 + index), "category": category, **rest}
    return {"event": "SubscribeAdded", "data": {"subscribe_id": index, "username": "contract", "mediainfo": media}}


def downloaded(index: int, title: Any = "Synthetic.Show.S01E01.2160p.WEB-DL.H.265-ADWeb", site: Any = 1, **meta: Any) -> dict[str, Any]:
    """``title`` 由真实 ``MetaInfo`` 识别；``meta`` 改写识别结果。"""
    return {"event": "DownloadAdded", "title": title, "site": site, "meta": meta, "data": {"hash": f"{index:040x}"}}


def scene(name: str, steps: list[Any], **rest: Any) -> dict[str, Any]:
    return {"name": name, "config": config(), "data": {}, "subscribes": [subscribe(1)], "downloads": [download(1)], "system": {"RssSites": [1, 2]},
            "categories": {}, "steps": steps, **rest}


MINE = {"include": "我的", "exclude": "不要", "sites": [2], "filter_groups": ["组一"], "resolution": "720p", "quality": "HDTV", "effect": "SDR", "save_path": "/我的"}


def scenarios() -> list[dict[str, Any]]:
    show = "Synthetic.Show.S01E01"
    return [
        # 添加订阅
        scene("添加：空字段全部填上", [subscribed(1)]),
        scene("添加：分类名忽略大小写与空格", [subscribed(1, " anime ")], config=config(update_confs="category: ANIME #quality:remux")),
        scene("添加：电影", [subscribed(1, "电影分类", type="电影")], subscribes=[subscribe(1, type="电影", season=None)]),
        scene("添加：路径里的名称没有年份", [subscribed(1)], subscribes=[subscribe(1, year=None)]),
        scene("添加：只写规则里有的字段", [subscribed(1, "只有质量")], subscribes=[subscribe(1, **{**MINE, "quality": None})]),
        scene("添加：自己填的字段", [subscribed(1)], subscribes=[subscribe(1, **MINE)]),
        scene("添加：默认设置带来的字段", [subscribed(1)], subscribes=[subscribe(1, include="默认", quality="WEB-?DL|WEB-?RIP", sites=[1])],
              system={"RssSites": [1], "DefaultTvSubscribeConfig": {"include": "默认", "quality": "WEB-?DL|WEB-?RIP", "sites": [1]}}),
        scene("添加：分类没有规则", [subscribed(1, "纪录片")]),
        scene("添加：开关关着", [subscribed(1)], config=config(category=False)),
        scene("添加：没有规则", [subscribed(1)], config=config(update_confs="")),
        scene("添加：订阅不存在", [subscribed(9)]),
        scene("添加：事件缺内容", [{"event": "SubscribeAdded", "data": {"subscribe_id": 1}}, {"event": "SubscribeAdded", "data": {"mediainfo": {"category": "日番"}}}]),
        scene("添加：识别出分类", [subscribed(1, None)], categories={"101": "日番"}),
        scene("添加：识别到了但没有分类", [subscribed(1, "")], categories={"101": ""}),
        scene("添加：没有媒体身份", [subscribed(1, None, media_id="")], categories={"101": "日番"}),
        scene("添加：类型不认识", [subscribed(1, None, type="综艺")], categories={"101": "日番"}),
        scene("添加：两个订阅各记一条历史", [subscribed(1), subscribed(2, "只有质量")], subscribes=[subscribe(1), subscribe(2)]),
        # 添加下载
        scene("下载：空字段全部填上", [downloaded(1)]),
        scene("下载：重复投递", [downloaded(1), downloaded(1, f"{show}.1080p.BluRay.x264-Other", 2)]),
        scene("下载：已填的不动", [downloaded(1)], subscribes=[subscribe(1, include="我的", resolution="720p", sites=[2])]),
        scene("下载：全部已填", [downloaded(1)], subscribes=[subscribe(1, **MINE)]),
        scene("下载：空串与空列表算没填", [downloaded(1)], subscribes=[subscribe(1, include="", quality="", resolution="", effect="", sites=[])]),
        scene("下载：只勾选制作组", [downloaded(1)], config=config(update_details=["制作组"])),
        scene("下载：没有勾选", [downloaded(1)], config=config(update_details=[])),
        scene("下载：旧配置是一段文字", [downloaded(1)], config=config(update_details="分辨率,站点")),
        scene("下载：开关关着", [downloaded(1)], config=config(enabled=False)),
        scene("下载：没有下载历史", [downloaded(5)]),
        scene("下载：历史没有媒体身份", [downloaded(1)], downloads=[download(1, media_source=None, media_id=None)]),
        scene("下载：电影", [downloaded(1)], subscribes=[subscribe(1, type="电影", season=None)], downloads=[download(1, type="电影", seasons=None)]),
        scene("下载：订阅是电影", [downloaded(1)], subscribes=[subscribe(1, type="电影", season=None)], downloads=[download(1, seasons=None)]),
        scene("下载：以前处理过", [downloaded(1)], data={"history_handle": ["电视剧:tmdb:101"]}),
        scene("下载：单季只填这一季", [downloaded(1)], subscribes=[subscribe(1), subscribe(2, media_id="101", season=2)]),
        scene("下载：多季都填", [downloaded(1)], subscribes=[subscribe(1), subscribe(2, media_id="101", season=2)], downloads=[download(1, seasons="S01-S02")]),
        scene("下载：季号对不上", [downloaded(1)], downloads=[download(1, seasons="S03")]),
        scene("下载：后面的季不再填", [downloaded(1), downloaded(2)], subscribes=[subscribe(1), subscribe(2, media_id="101", season=2)],
              downloads=[download(1), download(2, media_id="101", seasons="S02")]),
        scene("下载：站点不在订阅范围", [downloaded(1, site=2)], system={"RssSites": [1]}),
        scene("下载：订阅范围是文字编号", [downloaded(1, site=2)], system={"RssSites": ["2"]}),
        scene("下载：没有设置订阅范围", [downloaded(1)], system={}),
        scene("下载：没有站点编号", [downloaded(1, site=None)]),
        scene("下载：标题里什么都没有", [downloaded(1, "Synthetic Show S01E01", None)]),
        scene("下载：占位符加制作组", [downloaded(1, f"{show}.简繁.1080p.WEB-DL.H.264-ADWeb", customization="简繁")]),
        scene("下载：只有占位符", [downloaded(1, f"{show}.简繁.1080p", customization="简繁", resource_team=None)]),
        scene("下载：蓝光重灌", [downloaded(1, f"{show}.1080p.UHD.BluRay.REMUX.HEVC-CHD")]),
        scene("下载：特效 HDR10", [downloaded(1, f"{show}.2160p.WEB-DL.HDR10.H.265-ADWeb")]),
        scene("下载：特效次序与标题相反", [downloaded(1, f"{show}.2160p.WEB-DL.DV.HDR.H.265-ADWeb")]),
        scene("下载：联合制作组", [downloaded(1, "[ANi&LoliHouse] Synthetic Show - 01 [1080p]", resource_team="ANi@LoliHouse")]),
        scene("下载：制作组有特殊字符", [downloaded(1, f"{show}.1080p.WEB-DL.H.264-A+B", resource_team="A+B")]),
        scene("下载：占位符不在标题里", [downloaded(1, f"{show}.1080p.WEB-DL.H.264-ADWeb", customization="内封")]),
        scene("添加后又下载", [subscribed(1, "只有质量"), downloaded(1)]),
    ]


CONFIGS: dict[str, Any] = {
    "没有配置": {},
    "全部写法": config(),
    "属性名大小写与空格": config(update_confs=" Category : 甲 # INCLUDE : a:b # SavePath:/x "),
    "多行与空行": config(update_confs="category:甲#quality:1\n\ncategory:乙#quality:2\n"),
    "后写的覆盖先写的": config(update_confs="category:甲#quality:1#quality:3\ncategory:甲#include:2"),
    "没有分类的行": config(update_confs="quality:1\ncategory:#quality:2\ncategory:甲#quality:3"),
    "不认识的属性": config(update_confs="category:甲#写错:1#没有冒号#quality:2"),
    "站点分几段写": config(update_confs="category:甲#sites:观众#sites:红叶PT"),
    "站点不存在": config(update_confs="category:甲#sites:停用站,没有的站"),
    "开关是文字": {"enabled": "1", "category": "", "clear": "false", "update_details": None, "update_confs": None},
    "清理两种记录": config(clear=True, clear_handle=True),
    "只清理历史": config(clear=True),
    "只清理已处理": config(clear_handle=True),
}

TEXTS = {
    "resolution": ["1080p", "1080P", "1080i", "x1080", "4K", "4k", "2160p", "x2160", "720p", "720i", "480p", "UHD 4K", "8K"],
    "quality": ["BluRay", "Blu-ray", "bluray", "Blu-Ray AVC", "BluRay 1080p VC-1", "UHD BluRay HEVC", "UHD BluRay", "UHD BluRay REMUX", "BluRay REMUX", "REMUX", "Remux", "UHD", "UltraHD",
                "WEB-DL", "WEBDL", "WEBRip", "WEB", "HDTV", "H.265", "x265", "HEVC", "H264", "AVC", "MiniBD", "DVDRip"],
    "effect": ["DV", ".DV.", "DOVI", "Dolby Vision", "Dolby.Vision", "HDR", ".HDR.", "HDR10", "HDR10+", "HDR DV", "SDR", ".SDR.", "Atmos", "Dolby Atmos", "Dolby.Atmos", "3D", "sDVs"],
}

HISTORIES: dict[str, Any] = {
    "没有历史": None,
    "空列表": [],
    "单独一条": {"time": "2026-01-01 00:00:00", "name": "甲", "type": "种子下载自定义配置", "content": "{\"quality\": \"WEB-?DL|WEB-?RIP\"}"},
    "按时间倒序": [
        {"time": "2026-01-01 00:00:00", "name": "甲", "type": "二级分类自定义配置 日番", "content": json.dumps({"include": "简繁", "effect": r"[\s.]+HDR[\s.]+|HDR10|HDR10\+"})},
        {"time": "2026-01-03 00:00:00", "name": "乙", "type": "种子下载自定义配置", "content": "{}"},
        {"time": "2026-01-02 00:00:00", "name": "丙", "type": "种子下载自定义配置", "content": ""},
        {"time": "2026-01-03 00:00:00", "name": "丁", "type": "种子下载自定义配置", "content": json.dumps({"sites": [1]})},
    ],
}


# ---------------------------------------------------------------------------
# 子进程：真实插件
# ---------------------------------------------------------------------------
def child_all(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    python_repo = payload["python_repo"]
    sys.path.insert(0, python_repo)
    import tests.conftest as conftest  # noqa: PLC0415  导入时建好一次性库
    from app.testing import bootstrap  # noqa: PLC0415
    from app.testing.network import block_real_network  # noqa: PLC0415

    fixture = conftest.configure_plugin_system_services
    wiring = getattr(fixture, "_get_wrapped_function", lambda: fixture.__wrapped__)()()
    next(wiring)
    bootstrap._expose_plugin_source(Path(os.environ["CONTRACT_PLUGIN_REPO"]) / "plugins.v3")  # noqa: SLF001
    from types import SimpleNamespace  # noqa: PLC0415

    import pytest  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    monkeypatch = pytest.MonkeyPatch()
    guard = block_real_network.__wrapped__(monkeypatch)
    next(guard)
    from app.db.session import SessionFactory  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.plugins import subscribegroup as module  # noqa: PLC0415
    from app.sdk.plugin import base as plugin_base  # noqa: PLC0415

    calls: list[Any] = []
    current: dict[str, Any] = {}

    class Chain:
        """媒体识别的替身。"""

        @staticmethod
        def recognize_media(mtype: Any, media_source: Any, media_id: Any) -> Any:
            calls.append([mtype.value, str(getattr(media_source, "value", media_source)), media_id])
            category = current["categories"].get(media_id)
            return None if category is None else SimpleNamespace(category=category)

    plugin_base.PluginChain = Chain  # type: ignore[assignment,misc]

    def rows(sql: str, **values: Any) -> list[Any]:
        with SessionFactory() as session:
            found = [dict(row) for row in session.execute(text(sql), values).mappings()] if sql.startswith("SELECT") else session.execute(text(sql), values) and []
            session.commit()
            return found

    def insert(table: str, record: dict[str, Any]) -> None:
        values = {key: json.dumps(value) if isinstance(value, (list, dict)) else value for key, value in record.items()}
        names = [f"CAST(:{key} AS json)" if isinstance(record[key], (list, dict)) else f":{key}" for key in record]
        rows(f"INSERT INTO {table} ({', '.join(record)}) VALUES ({', '.join(names)})", **values)  # noqa: S608  固定的表名

    for site in SITES:
        insert("site", site)

    def reset(settings: Any, data: dict[str, Any], subscribes: list[Any] = (), downloads: list[Any] = (), system: Any = None) -> Any:
        for table in ("plugindata", "plugininstance", "downloadhistory", "subscribe"):
            rows(f"DELETE FROM {table}")  # noqa: S608  固定的表名
        for record in subscribes:
            insert("subscribe", record)
        for record in downloads:
            insert("downloadhistory", record)
        calls.clear()
        plugin = module.SubscribeGroup()
        for key in ("RssSites", "DefaultTvSubscribeConfig", "DefaultMovieSubscribeConfig"):
            plugin.systemconfig.set(key, (system or {}).get(key))
        for key, value in data.items():
            plugin.save_data(key, value)
        if settings:
            plugin.update_config(copy.deepcopy(settings))
        plugin.init_plugin(plugin.get_config())
        return plugin

    def state(plugin: Any) -> dict[str, Any]:
        found = rows(f"SELECT id, {', '.join(FIELDS)} FROM subscribe ORDER BY id")  # noqa: S608
        history = copy.deepcopy(plugin.get_data("history") or [])
        for item in history:
            assert re.fullmatch(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d", item["time"]), item
            item["time"] = "TIME"
        return {"subscribes": found, "history": history, "history_handle": plugin.get_data("history_handle") or []}

    def replay(scenario: dict[str, Any]) -> dict[str, Any]:
        current["categories"] = scenario["categories"]
        plugin = reset(scenario["config"], scenario["data"], scenario["subscribes"], scenario["downloads"], scenario["system"])
        steps = []
        for step in scenario["steps"]:
            data = copy.deepcopy(step["data"])
            if step["event"] == "SubscribeAdded":
                sent = data
                plugin.subscribe_notice(SimpleNamespace(event_data=data))
            else:
                meta = MetaInfo(step["title"])
                known = {key: getattr(meta, key) for key in ("resource_pix", "resource_type", "resource_effect", "resource_team", "customization")}
                known = {key: value or None for key, value in {**known, **step["meta"]}.items()}
                torrent = {"site": step["site"], "title": step["title"], "description": None}
                sent = {**data, "context": {"meta_info": known, "torrent_info": torrent}}
                context = SimpleNamespace(meta_info=SimpleNamespace(**known), torrent_info=SimpleNamespace(**torrent))
                plugin.download_notice(SimpleNamespace(event_data={**data, "context": context}))
            steps.append({"event": step["event"], "data": sent, "recognized": list(calls), **state(plugin)})
            calls.clear()
        return {**scenario, "steps": steps}

    replayed = [replay(scenario) for scenario in scenarios()]

    parsed = []
    for name, settings in CONFIGS.items():
        plugin = reset(settings, {"history": [], "history_handle": ["电视剧:tmdb:1"]})
        kept = [key for key in ("history", "history_handle") if plugin.get_data(key) is not None]
        parsed.append({"name": name, "config": settings, "state": plugin.get_state(), "rules": plugin._subscribe_confs, "kept": kept,  # noqa: SLF001
                       "saved": plugin.get_config() or {}})
    plugin = reset({}, {})
    methods = {"resolution": "pix", "quality": "type", "effect": "effect"}
    texts = [{"field": field, "text": item, "result": getattr(plugin, f"_SubscribeGroup__parse_{methods[field]}")(item)} for field, items in TEXTS.items() for item in items]
    pages = []
    for name, history in HISTORIES.items():
        plugin = reset({}, {} if history is None else {"history": history})
        pages.append({"name": name, "history": history, "page": plugin.get_page()})
    form, model = plugin.get_form()
    attributes = {key: getattr(module.SubscribeGroup, key) for key in (
        "plugin_name", "plugin_desc", "plugin_icon", "plugin_version", "plugin_author", "author_url", "plugin_order", "auth_level")}
    next(guard, None)
    monkeypatch.undo()
    return {"scenarios": replayed, "config": {"attributes": attributes, "configs": parsed, "texts": texts, "pages": pages, "form": {"conf": form, "model": model}}}


CHILDREN = {"all": child_all}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--plugin-repo", help="thsrite/MoviePilot-Plugins 的检出目录")
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t100")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True), flush=True)
        atexit._run_exitfuncs()  # noqa: SLF001  删除一次性库与临时目录
        os._exit(0)  # 不等待 Python 端的后台线程
    if not args.output_dir or not args.pg_url or not args.plugin_repo:
        parser.error("需要 --plugin-repo、--output-dir 与 --pg-url")
    transfer = _load("export_transfer_api_contract")
    transfer.__file__, transfer.GENERATOR = os.path.abspath(__file__), GENERATOR  # 子进程运行本脚本
    plugin_repo = os.path.abspath(args.plugin_repo)
    env = {"MOVIEPILOT_TEST_PG_URL": args.pg_url, "MOVIEPILOT_TEST_PG_PREFIX": args.pg_prefix, "CONTRACT_PLUGIN_REPO": plugin_repo}
    data = transfer._run_child("all", python_repo, None, env)  # noqa: SLF001
    source = subprocess.run(["git", "-C", plugin_repo, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    plugin = {"repo": "thsrite/MoviePilot-Plugins", "sha": source, "path": "plugins.v3/subscribegroup", "version": data["config"]["attributes"]["plugin_version"]}
    count, steps = len(data["scenarios"]), sum(len(one["steps"]) for one in data["scenarios"])
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    for name, body in (("scenarios", {"sites": SITES, "groups": GROUPS, "scenarios": data["scenarios"]}), ("config", data["config"])):
        extra = {"plugin": plugin, **({"scenarios": count, "steps": steps} if name == "scenarios" else {})}
        document = {"meta": transfer._meta(python_repo, extra), **body}  # noqa: SLF001
        (output / f"{name}.json").write_text(json.dumps(document, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"{count} 个场景，{steps} 步")
    return 0


if __name__ == "__main__":
    sys.exit(main())
