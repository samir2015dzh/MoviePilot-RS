#!/usr/bin/env python3
"""
从 Python 版导出消息通知契约（工单 #87）：模板渲染、发送时段、按开关路由、渠道筛选、网页实时消息与 6 个接口。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_message_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/message \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``units.json``：真实的 ``MessageTemplateHelper``、``MessageQueueManager``、``NotificationMixin``、三个渠道模块与
  ``MessageHelper``。渠道客户端是记录器，不连接任何消息平台。
- ``api.json``：用 ``TestClient`` 调用真实端点，背后是真实的消息仓储、系统配置与 ``ClawBot`` 登录缓存。

凭据与用户标识都是合成值。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
GENERATOR = "scripts/export_message_contract.py"
FIXED_NOW = "2026-03-05T21:07:09+08:00"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    import importlib.util  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


config_write = _load("export_config_write_contract")
site, transfer = config_write.site, config_write.transfer
naming = _load("export_naming_contract")

# ---------------------------------------------------------------------------
# 模板渲染
# ---------------------------------------------------------------------------
MOVIE, TV, EPISODES = naming.MOVIE_1900, naming.TV_BB, naming.EPISODES_BB_S2
MOVIE_META, TV_META = "The.Legend.of.1900.1998.1080p.BluRay.x264-CHD.mkv", "Breaking.Bad.S02E03.720p.WEB-DL.DDP5.1.H.264-NTb.mkv"
TORRENT = {
    "site": 1, "site_name": "示例站", "title": "Breaking Bad S02 1080p", "description": "<b>中字</b> 第二季 <> <br/>a < b", "size": 1536000000.0,
    "pubdate": "2026-03-01 08:00:00", "seeders": 12, "labels": ["官方", "中字"], "hit_and_run": True, "downloadvolumefactor": 0.0,
    "uploadvolumefactor": 1.0, "freedate": "2026-03-07 21:07:09", "page_url": "https://site.example/1", "enclosure": "https://site.example/dl?passkey=k",
}
TRANSFER = {"success": True, "transfer_type": "link", "file_count": 3, "total_size": 5368709120, "message": None, "need_notify": True,
            "file_list_new": ["/library/a.mkv"], "fail_list": []}
FULL = {"meta": TV_META, "media": TV, "torrent": TORRENT, "transfer": TRANSFER, "episodes": EPISODES}


def ctx(template: Any, message: dict[str, Any] | None = None, **context: Any) -> dict[str, Any]:
    return {"templates": {"downloadAdded": template} if isinstance(template, str) else template,
            "message": {"ctype": "downloadAdded", **(message or {})}, "context": context}


def field(text: str, **context: Any) -> dict[str, Any]:
    """只有正文的模板；正文按 Python 字面量写入，内容原样交给 Jinja。"""
    return ctx(repr({"title": "标题", "text": text}), **context)


def render_cases(defaults: dict[str, str]) -> list[dict[str, Any]]:
    extra = {"season_episode": "S02 E03", "username": "alice", "download_episodes": "E03"}
    cases = []
    for ctype in defaults:
        for name, context in {
            "tv": {**FULL, "extra": extra}, "movie": {"meta": MOVIE_META, "media": MOVIE, "torrent": TORRENT, "transfer": {**TRANSFER, "message": "部分失败"}},
            "media_only": {"media": MOVIE}, "empty": {}, "no_title": {"extra": {"username": "bob"}},
        }.items():
            cases.append({"name": f"default_{ctype}_{name}", "templates": defaults, "message": {"ctype": ctype, "mtype": "资源下载"}, "context": context})
    cases += [{"name": name, **case} for name, case in {
        "title_kept": ctx("{'title': 'x'}", {"title": "已有标题"}, media=MOVIE),
        "text_kept": ctx("{'title': 'x'}", {"text": "已有正文"}),
        "poster_kept": ctx("{'title': 'x'}", {"poster": "https://img.example/p.jpg"}, media=MOVIE),
        "no_ctype": ctx("{'title': 'x'}", {"ctype": None}, media=MOVIE),
        "no_template": ctx({"subscribeAdded": "{'title': 'x'}"}, media=MOVIE),
        "blank_template": ctx(" {} "), "blank_template_spaced": ctx("{ }"), "empty_template": ctx(""),
        "templates_not_dict": {**ctx("{'title': 'x'}"), "templates": ["x"]},
        "template_not_literal": ctx("{{ title }}", media=MOVIE), "template_list": ctx("['a']"), "template_json": ctx('{"title": "t", "text": "a\\nb"}'),
        "template_call": ctx("{'title': open('/etc/passwd')}"),
        "image_link": ctx("{'title': '{{ title }}', 'image': '{{ backdrop }}', 'link': 'https://e.example/{{ tmdbid }}'}", media=MOVIE),
        "undefined": field("[{{ nope }}][{{ nope or '无' }}]"), "undefined_attr": field("{{ nope.attr }}"), "syntax_error": field("{% if %}"),
        "conditions": field("{% if type == \"电影\" %}电影{% elif type == '电视剧' %}剧{% else %}其他{% endif %}", **FULL),
        "loops": field("{% for e in __episodes_info__ %}{{ loop.index }}.{{ e.name }};{% endfor %}", **FULL),
        "raw_objects": field("{{ __meta__.season_episode }}|{{ __meta__.name }}|{{ __mediainfo__.title_year }}|{{ __torrentinfo__.site_name }}|"
                             "{{ __transferinfo__.file_count }}", **FULL),
        "torrent": field("{{ torrent_title }}|{{ size }}|{{ pubdate }}|{{ seeders }}|{{ volume_factor }}|{{ hit_and_run }}|{{ labels }}|"
                         "{{ description }}|{{ site_name }}", torrent=TORRENT),
        "torrent_plain": field("{{ size }}|{{ hit_and_run }}|{{ labels }}|{{ description }}|{{ freedate }}", torrent={"title": "t"}),
        "torrent_text_size": field("{{ size }}", torrent={"title": "t", "size": "1.5 GB"}),
        "transfer": field("{{ transfer_type }}|{{ file_count }}|{{ total_size }}|{{ err_msg }}", transfer=TRANSFER),
        "extra_overrides": field("{{ title }}|{{ current_time }}", media=MOVIE, extra={"title": "覆盖", "current_time": "固定"}),
        "time_and_host": field("{{ current_time }}|{{ instance_name }}"),
        "filters": field("{{ title|upper }}|{{ title|length }}|{{ vote_average|round|int }}|{{ actors|truncate(12) }}|{{ '%02d'|format(3) }}", media=MOVIE),
        "escapes": ctx("{'title': 'a\\\\nb', 'text': 'line1\\nline2\\t{{ title }}'}", media=MOVIE),
        "quotes": field("他说\"{{ title }}\" '好'", media={**MOVIE, "title": "引\"号'\\n反斜杠\\"}),
    }.items()]
    return cases


# ---------------------------------------------------------------------------
# 发送时段
# ---------------------------------------------------------------------------
def span(start: Any, end: Any) -> dict[str, Any]:
    return {"start": start, "end": end}


SCHEDULES: list[Any] = [
    None, [], {}, "", [{}], [None], span("08:00", "23:00"), [span("08:00", "23:00")], [span("08:00:30", "23:00:59")], [span("22:30", "07:15")],
    [span("00:00", "00:00")], [span("12:00", "12:00")], [span("09:00", "10:00"), span("20:00", "21:00")], [span("09:00", "")], [{"start": "09:00"}],
    [span("9", "10:00")], [span("a:b", "10:00")], [span("a:b", "10:00"), span("20:00", "21:00")], [span(" 9 : 5 ", "+10:0_5")], [span("24:00", "25:00")],
    [span("-1:00", "02:00")], [span(900, "10:00")], [span("09:00:00:00", "10:00:x")]]
MINUTES = [0, 1, 7 * 60 + 14, 7 * 60 + 15, 7 * 60 + 16, 8 * 60 - 1, 8 * 60, 9 * 60, 9 * 60 + 5, 10 * 60, 10 * 60 + 1, 10 * 60 + 5, 12 * 60, 12 * 60 + 1,
           20 * 60, 21 * 60, 21 * 60 + 1, 22 * 60 + 29, 22 * 60 + 30, 23 * 60, 23 * 60 + 1, 23 * 60 + 59]

# ---------------------------------------------------------------------------
# 路由
# ---------------------------------------------------------------------------
USERS = {
    "admin": {"telegram_userid": "9001"}, "alice": {"telegram_userid": "1001", "wechat_userid": ""}, "bob": {}, "carol": {"wechat_userid": "  "},
    "erin": {"wechat_userid": 77}, "dave": {"other": 0, "wechat_userid": None}}
ACTIONS = ["admin", "user", "all", "admin,user", "user,admin", "user,all", "admin,all", "all,user", "", " user , admin ", "admin,admin", "nope", "nope,user",
           "user,nope", ",", "User"]
ROUTE_MESSAGES: list[dict[str, Any]] = [
    {"mtype": "资源下载", "title": "t"}, *({"mtype": "资源下载", "title": "t", "username": name} for name in ("alice", "bob", "carol", "dave", "admin", "ghost", "erin", "")),
    {"mtype": "资源下载", "title": "t", "userid": "55"}, {"mtype": "资源下载", "title": "t", "userid": " System ", "username": "alice"},
    {"mtype": "资源下载", "title": "t", "userid": 0}, {"title": "t", "username": "alice"}, {"title": "t", "userid": 55, "targets": {"telegram_userid": "1"}}]
SWITCH_CONFIGS: list[Any] = [
    None, [], [{"type": "资源下载", "action": None}], [{"type": "资源下载"}], [{"type": "整理入库", "action": "all"}],
    ["x", {"type": "资源下载", "action": "user"}], [{"type": 1, "action": "all"}, {"type": "资源下载", "action": "all"}],
    [{"type": "资源下载", "action": "all"}, {"type": "资源下载", "action": "user"}], [{"type": "站点", "action": "all"}, {"type": "其它", "action": "all,user"}]]

# ---------------------------------------------------------------------------
# 渠道筛选与目标
# ---------------------------------------------------------------------------
CHANNELS = {"telegram": ("Telegram", "telegram_userid", "TELEGRAM_CHAT_ID"), "wechat": ("微信", "wechat_userid", "WECHAT_BOT_CHAT_ID"),
            "wechatclawbot": ("微信ClawBot", "wechatclawbot_userid", "WECHATCLAWBOT_DEFAULT_TARGET")}


def channel_cases() -> list[dict[str, Any]]:
    cases = []
    for kind, (channel, target, default) in CHANNELS.items():
        base = {"mtype": "资源下载", "title": "t", "text": "x"}
        on, off = {"switchs": ["资源下载"]}, {"switchs": ["站点"]}
        with_default = {**on, "config": {default: "d-1"}}
        entries = {
            "admin_default": (with_default, {**base, "scope": "admin"}), "admin_none": (on, {**base, "scope": "admin"}),
            "admin_blank_default": ({**on, "config": {default: "  "}}, {**base, "scope": "admin"}),
            "admin_bound": (on, {**base, "scope": "admin", "targets": {target: "u-1"}}),
            "admin_bound_other": (on, {**base, "scope": "admin", "targets": {"other_userid": "u-1"}}),
            "user_bound": (on, {**base, "scope": "user", "targets": {target: " u-1 "}}),
            "user_number": (on, {**base, "scope": "user", "targets": {target: 42}}),
            "user_unbound": (with_default, {**base, "scope": "user", "targets": {}}),
            "user_other_channel": (with_default, {**base, "scope": "user", "targets": {"other_userid": "u-1"}}),
            "user_blank": (with_default, {**base, "scope": "user", "targets": {target: " "}}),
            "all": (on, {**base, "scope": "all"}), "all_default": (with_default, {**base, "scope": "all"}),
            "switch_off": (off, {**base, "scope": "all"}), "switch_off_userid": (off, {**base, "userid": "u-9"}),
            "switch_off_bound": (off, {**base, "scope": "user", "targets": {target: "u-1"}}),
            "userid": (on, {**base, "userid": "u-9"}), "userid_number": (on, {**base, "userid": 9}),
            "userid_same_channel": (on, {**base, "userid": "u-9", "channel": channel}),
            "userid_other_channel": (on, {**base, "userid": "u-9", "channel": "Web"}),
            "source_match": (on, {**base, "scope": "all", "source": "实例"}), "source_other": (on, {**base, "scope": "all", "source": "别的"}),
            "untyped_scoped": (with_default, {"title": "t", "scope": "admin"}), "untyped_none": (with_default, {"title": "t"}),
            "untyped_targets": (on, {"title": "t", "targets": {target: "u-1"}}),
            "typed_targets_only": (on, {**base, "targets": {target: "u-1"}}),
            "typed_targets_other": (on, {**base, "targets": {"other_userid": "u-1"}}),
            "typed_plain": (on, base),
            "image": (on, {**base, "scope": "all", "image": "https://img.example/a.jpg", "link": "https://e.example/"}),
            "file": (on, {**base, "scope": "all", "file_path": "/data/a.txt", "file_name": "a.txt"}),
            "image_and_file": (on, {**base, "scope": "all", "image": "https://img.example/a.jpg", "file_path": "/data/a.txt", "link": "https://e.example/"}),
            "native_image": (on, {**base, "scope": "all", "image": "https://img.example/a.jpg", "native_image": True}),
        }
        cases += [{"name": f"{kind}_{name}", "type": kind, "conf": conf, "message": message} for name, (conf, message) in entries.items()]
        if kind == "wechat":
            cases.append({"name": "wechat_bot_default", "type": kind, "conf": {**on, "config": {default: "d-1", "WECHAT_MODE": "bot"}},
                          "message": {**base, "scope": "admin"}})
    return cases


# ---------------------------------------------------------------------------
# Telegram 正文：通知里会出现的写法，转换两次（客户端先转换标题，再连同正文转换）
# ---------------------------------------------------------------------------
MARKDOWN = [
    "站点 site.example.invalid RSS (1.5) - a", "**站点 a\\.b \\(1\\) \\- c\\_d\\_e \\[组\\]**\n正文 a.b-c!\n第二行：[x] 1+1=2", "a\\.b", "a\\*\\*b", "\\\\ 反斜杠 \\ 单",
    "[查看详情](https://e.example/#/a_b?x=1&y=(2))", "正文\n\n[查看详情](https://e.example/a.b)", "Foo_Bar_S01 | {} > # + =", "**a", "a **b.c** d", "**",
    "**S01 E01**：x\n\n空行", "https://e.example/a_b", "🎬 a", "** a **", "大小：1.5G，促销：免费", "Show.Name.2024.S01E02.1080p.WEB-DL.H.264-组"]


# ---------------------------------------------------------------------------
# 网页实时消息
# ---------------------------------------------------------------------------
def put(message: Any, seconds: int = 0, **options: Any) -> dict[str, Any]:
    return {"message": message, "advance": seconds, "options": options}


SYSTEM_CASES: dict[str, list[dict[str, Any]]] = {
    "roles": [put("a"), put("a", role="system"), put("a", role="other"), put("b", title="插件"), put("c", role="system", title="系统", level="error"),
              put("d", role="system", title="", level="warning", mtype="站点"), put("中文 \"引号\"\n换行", role="system", level="success")],
    "dedupe": [put("a", role="system"), put("a", role="system"), put("a", role="system", title="t"), put("a", role="system", note={"k": 1}),
               put("a", role="system", note={"k": 1}), put("a", role="system", level="error"), put("a", 30, role="system"), put("a", 31, role="system"),
               put("a", 61, role="system")],
    "payload": [put({"k": [1, None, "值"]}, role="system"), put(5, role="system"), put(None, role="system"), put("n", role="system", note=[1, {"a": "b"}]),
                put("n", role="system", note=[])],
    "overflow": [put(f"m{n}", role="system") for n in range(105)],
}


# ---------------------------------------------------------------------------
# 单元契约
# ---------------------------------------------------------------------------
def _default_templates(python_repo: str) -> dict[str, str]:
    """迁移脚本写入的默认模板。"""
    import ast  # noqa: PLC0415

    source = (Path(python_repo) / "database" / "versions" / "4dadad1d161a_3_0_0.py").read_text(encoding="utf-8")
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Dict) and node.keys and isinstance(node.keys[0], ast.Constant) and node.keys[0].value == "organizeSuccess":
            return ast.literal_eval(node)
    raise SystemExit("没有找到默认通知模板")


def _dump(message: Any) -> dict[str, Any]:
    return {**message.model_dump(mode="json"), "scope": message.notification_route_scope}


def _configure_services(read: Any) -> None:
    """按启动组合根的方式登记服务配置读取器。"""
    from app.application.service import configure_service_directory  # noqa: PLC0415
    from app.runtime.extensions.service import ServiceConfigHelper, configure_service_config_reader  # noqa: PLC0415

    configure_service_config_reader(read)
    configure_service_directory(configs=ServiceConfigHelper.get_configs, modules=lambda _type: [])


def child_units(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import datetime as dt  # noqa: PLC0415
    import socket  # noqa: PLC0415
    import time as real_time  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415
    from unittest.mock import Mock  # noqa: PLC0415

    from app.application.messaging import message as message_module  # noqa: PLC0415
    from app.application import notification as notification_module  # noqa: PLC0415
    from app.chain import _messaging as chain_module  # noqa: PLC0415
    from app.domain import context as context_module  # noqa: PLC0415
    from app.domain.context import MediaInfo, TorrentInfo  # noqa: PLC0415
    from app.domain.metainfo import MetaInfo  # noqa: PLC0415
    from app.modules.telegram.module import TelegramModule  # noqa: PLC0415
    from app.modules.wechat import WechatModule  # noqa: PLC0415
    from app.modules.wechatclawbot import WechatClawBotModule  # noqa: PLC0415
    from app.schemas.message import Message  # noqa: PLC0415
    from app.schemas.system import NotificationConf  # noqa: PLC0415
    from app.schemas.tmdb import TmdbEpisode  # noqa: PLC0415
    from app.schemas.transfer import TransferInfo  # noqa: PLC0415
    from app.schemas.types import MessageType, NotificationChannel, SystemConfigKey  # noqa: PLC0415

    fixed = dt.datetime.fromisoformat(FIXED_NOW)

    class FixedDatetime(dt.datetime):
        @classmethod
        def now(cls, tz: Any = None) -> Any:
            return fixed.astimezone(tz) if tz else fixed.replace(tzinfo=None)

    context_module.time_tools.datetime = SimpleNamespace(**{**vars(dt), "datetime": FixedDatetime})  # type: ignore[assignment]
    for module in (chain_module, message_module, context_module):
        for name, value in list(vars(module).items()):
            if value is dt.datetime:
                setattr(module, name, FixedDatetime)
    socket.gethostname = lambda: naming.HOSTNAME  # type: ignore[assignment]

    config: dict[Any, Any] = {}
    fake_config = SimpleNamespace(get=lambda key: config.get(getattr(key, "value", key)))
    message_module.get_configured_system_config = lambda: fake_config  # type: ignore[assignment]
    _configure_services(fake_config.get)

    # 模板
    renders = []
    for case in render_cases(_default_templates(payload["python_repo"])):
        config[SystemConfigKey.NotificationTemplates.value] = case["templates"]
        given = case["context"]
        kwargs: dict[str, Any] = {}
        snapshot: dict[str, Any] = {"extra": given.get("extra", {})}
        if "meta" in given:
            kwargs["meta"] = MetaInfo(given["meta"])
            snapshot["meta"] = json.loads(json.dumps(kwargs["meta"].to_dict(), default=str))
        if "media" in given:
            media = MediaInfo()
            media.from_dict(dict(given["media"]))
            kwargs["mediainfo"] = media
            snapshot["media"] = json.loads(json.dumps(media.to_dict(), default=str))
        if "torrent" in given:
            kwargs["torrentinfo"] = TorrentInfo(**given["torrent"])
            snapshot["torrent"] = json.loads(json.dumps(kwargs["torrentinfo"].to_dict(), default=str))
        if "transfer" in given:
            kwargs["transferinfo"] = TransferInfo(**given["transfer"])
            snapshot["transfer"] = kwargs["transferinfo"].model_dump(mode="json")
        extra = dict(given.get("extra", {}))
        if "episodes" in given:
            extra["episodes_info"] = [TmdbEpisode(**item) for item in given["episodes"]]
            snapshot["episodes"] = [item.model_dump(mode="json") for item in extra["episodes_info"]]
        result = chain_module._render_notification_message(  # noqa: SLF001
            message=Message(**case["message"]), meta=kwargs.get("meta"), mediainfo=kwargs.get("mediainfo"),
            torrentinfo=kwargs.get("torrentinfo"), transferinfo=kwargs.get("transferinfo"), kwargs=extra)
        renders.append({"name": case["name"], "templates": case["templates"], "message": case["message"], "context": snapshot,
                        "result": _dump(result)})

    # 发送时段
    manager = message_module.MessageQueueManager.__new__(message_module.MessageQueueManager)
    schedules = []
    for value in SCHEDULES:
        manager.schedule_periods = manager._parse_schedule(value)  # noqa: SLF001
        midnight = fixed.replace(tzinfo=None, hour=0, minute=0, second=0)
        schedules.append({"config": value, "allowed": [
            m for m in MINUTES if manager._is_in_scheduled_time(midnight + dt.timedelta(minutes=m, seconds=59))]})  # noqa: SLF001

    # 路由
    class Chain(chain_module.MessageProcessingMixin, chain_module.NotificationMixin):
        def __init__(self) -> None:
            self.lookups: list[str] = []
            self.user_repository = SimpleNamespace(get_notification_settings=self._settings)
            self.runtime_config = SimpleNamespace(superuser="admin")
            self.messageoper = SimpleNamespace(add=Mock(), exists_by_source=lambda _source: False)
            self.eventmanager = SimpleNamespace(send_event=Mock())
            self.messagequeue = SimpleNamespace(send_message=Mock())

        def _settings(self, username: str) -> Any:
            self.lookups.append(username)
            return USERS.get(username)

    def route(message: dict[str, Any]) -> dict[str, Any]:
        chain = Chain()
        chain.post_message(Message(**message))
        calls = chain.messagequeue.send_message.call_args_list
        events = [call.kwargs["data"] for call in chain.eventmanager.send_event.call_args_list]
        dumped = [call.kwargs["message"].model_dump(mode="json") for call in calls]
        assert [json.loads(json.dumps({k: getattr(v, "value", v) for k, v in e.items() if k != "type"})) for e in events] == [
            {k: v for k, v in item.items() if k != "save_history"} for item in dumped]
        return {"lookups": chain.lookups, "deliveries": [
            {"message": _dump(call.kwargs["message"]), "immediately": bool(call.kwargs["immediately"])} for call in calls]}

    routes = []
    for action in ACTIONS:
        switches = [{"type": "资源下载", "action": action}]
        config[SystemConfigKey.NotificationSwitchs.value] = switches
        routes += [{"switches": switches, "message": message, **route(message)} for message in ROUTE_MESSAGES]
    switch_cases = []
    for value in SWITCH_CONFIGS:
        config[SystemConfigKey.NotificationSwitchs.value] = value
        switch_cases.append({"config": value, "actions": {m.value: notification_module.get_notification_switch(m) for m in MessageType},
                             "public_types": list(notification_module.get_user_notification_types())})

    # 渠道
    modules = {"telegram": TelegramModule, "wechat": WechatModule, "wechatclawbot": WechatClawBotModule}
    channels = []
    for case in channel_cases():
        module = modules[case["type"]]()
        conf = NotificationConf(id="c-1", name="实例", type=case["type"], enabled=True, **case["conf"])
        client = Mock()
        for method in ("send_msg", "send_file", "send_image", "send_voice"):
            getattr(client, method).return_value = {"success": True} if case["type"] == "telegram" else True
        module._channel = NotificationChannel(CHANNELS[case["type"]][0])  # noqa: SLF001
        module._configs = {conf.name: conf}  # noqa: SLF001
        module.get_configs = lambda conf=conf: {conf.name: conf}
        module.get_instance = lambda _name=None, client=client: client
        given = dict(case["message"])
        scope = given.pop("scope", None)
        message = Message(**given)
        message.set_notification_route_scope(scope)
        accepted = module.check_message(message, conf.name)
        module.post_message(message)
        calls = []
        for name, args, kwargs in client.method_calls:
            assert not args, (name, args)
            calls.append({"method": name, **{k: kwargs.get(k) or None for k in ("userid", "title", "text", "image", "link", "file_path", "file_name")}})
        channels.append({**case, "accepted": bool(accepted), "calls": calls})

    from telegramify_markdown import standardize  # noqa: PLC0415
    markdown = [{"text": text, "result": standardize(text)} for text in MARKDOWN]

    # 实时消息
    systems = []
    clock = SimpleNamespace(now=fixed.timestamp())
    message_module.time = SimpleNamespace(  # type: ignore[attr-defined]
        strftime=real_time.strftime, localtime=lambda value=None: real_time.localtime(clock.now if value is None else value), time=lambda: clock.now)

    class Recent:
        """固定时钟下的 TTL 缓存：60 秒，最多 500 条（``TTLCache`` 的语义）。"""

        def __init__(self) -> None:
            self.items: dict[str, float] = {}

        def get(self, key: str) -> Any:
            return True if key in self.items and clock.now - self.items[key] < 60 else None  # noqa: PLR2004

        def set(self, key: str, _value: Any) -> None:
            self.items[key] = clock.now

        def close(self) -> None:
            self.items.clear()

    for name, items in SYSTEM_CASES.items():
        clock.now = fixed.timestamp()
        helper = message_module.MessageHelper.__new__(message_module.MessageHelper)
        helper.__init__()
        helper.drain()
        helper._recent_notification_keys = Recent()  # noqa: SLF001
        for item in items:
            clock.now += item["advance"]
            options = dict(item["options"])
            if "mtype" in options:
                options["mtype"] = MessageType(options["mtype"])
            helper.put(item["message"], **options)
        systems.append({"name": name, "puts": items, "drained": helper.drain()})
    return {"now": FIXED_NOW, "hostname": naming.HOSTNAME, "users": USERS, "renders": renders, "schedule_minutes": MINUTES, "schedules": schedules,
            "routes": routes, "switches": switch_cases, "channels": channels, "markdown": markdown, "systems": systems}


# ---------------------------------------------------------------------------
# 接口
# ---------------------------------------------------------------------------
ADMIN, USER = config_write.ADMIN, config_write.USER


def req(method: str, path: str, body: Any = ..., user: str = ADMIN, **extra: Any) -> dict[str, Any]:
    return config_write.req(method, path, body, user, **extra)


def conf(name: Any = "电报", kind: str = "telegram", **extra: Any) -> dict[str, Any]:
    return {"id": f"id-{name}", "name": name, "type": kind, "enabled": False, "config": {}, "switchs": ["资源下载"], **extra}


def row(title: str, reg_time: str, **extra: Any) -> dict[str, Any]:
    return {"channel": "", "source": None, "mtype": "资源下载", "title": title, "text": None, "image": None, "poster": None, "link": None, "userid": None,
            "reg_time": reg_time, "action": 1, "note": {}, **extra}


ROWS = [
    row("公开", "2026-03-05 10:00:00"), row("公开图", "2026-03-05 11:00:00", image="https://img.example/1.jpg", poster="https://img.example/p.jpg"),
    row("站点", "2026-03-05 12:00:00", mtype="站点"), row("本人私有", "2026-03-05 13:00:00", mtype="站点", userid="3", username=None),
    row("管理员私有", "2026-03-05 14:00:00", mtype="站点", userid="1"), row("收到", "2026-03-05 15:00:00", mtype="", userid="3", action=0, text="你好"),
    row("他人收到", "2026-03-05 15:00:00", mtype="", userid="2", action=0), row("同秒", "2026-03-05 15:00:00", note={"a": [1]}, link="https://e.example/"),
    row("备注为空", "2026-03-05 16:00:00", note=None)]
SWITCHES = [{"type": "资源下载", "action": "all"}, {"type": "站点", "action": "admin"}, {"type": "整理入库", "action": "all,user"}]
SEED = {"messages": ROWS, "config": {"NotificationSwitchs": SWITCHES}}
READS = ["/message/history", "/message/web", "/message/notification"]
# 2026-03-05 11:30:00+08:00
WATERMARK = 1772681400
STATE = {"bot_token": "token-old", "account_id": "a"}


def manage(target: Any, action: Any, params: Any = ..., **extra: Any) -> dict[str, Any]:
    body = {"target": target, "action": action, **({} if params is ... else {"params": params})}
    return req("POST", "/notification/manage", body, **extra)


def save(*items: Any, **extra: Any) -> dict[str, Any]:
    return req("POST", "/notification/config", list(items), **extra)


def api_scenarios() -> list[dict[str, Any]]:
    def watermark(name: str, value: Any) -> dict[str, Any]:
        return {"name": f"清理水位：{name}", "messages": ROWS, "config": {"NotificationSwitchs": SWITCHES, "NotificationClearBefore": value},
                "requests": [req("GET", "/message/notification"), req("GET", "/message/notification", user=USER)]}

    return [
        {"name": "历史：全部与可见范围", **SEED, "requests": [req("GET", path, user=user) for path in READS for user in (ADMIN, USER)]},
        {"name": "历史：没有开关配置", "messages": ROWS, "requests": [req("GET", path, user=USER) for path in READS]},
        {"name": "历史：分页", **SEED, "requests": [
            *(req("GET", path, query=query) for path in READS for query in ("count=2", "page=2&count=2", "page=9", "page=1", "count=-1", "page=0", "count=x")),
            req("GET", READS[0], query="page=&count="), req("GET", READS[0], query="page=3&count=4", user=USER)]},
        watermark("分类", {"all": 0, "system": WATERMARK, "media": 0}), watermark("媒体", {"media": WATERMARK * 1000}),
        watermark("毫秒", {"all": WATERMARK * 1000, "system": None, "media": ""}), watermark("旧单值", WATERMARK), watermark("文本", str(WATERMARK)),
        watermark("无效", {"all": "x", "system": -5, "media": [1]}), watermark("空值", None),
        {"name": "清理通知", **SEED, "requests": [
            req("DELETE", "/message/notification", user=USER), req("DELETE", "/message/notification", query="scope=media"),
            req("DELETE", "/message/notification", query="scope=system"), req("DELETE", "/message/notification"),
            req("DELETE", "/message/notification", query="scope=other"), req("GET", "/message/notification"), req("GET", "/message/history", query="count=1")]},
        {"name": "清理通知：旧单值", "config": {"NotificationClearBefore": WATERMARK}, "requests": [
            req("DELETE", "/message/notification", query="scope=media")]},
        {"name": "渠道配置：保存", "config": {"Notifications": [conf()]}, "requests": [
            save(conf(), user=USER), save(conf(" 新名 ", id=" id-1 ", extra=1), conf("企微", "wechat", switchs=[])), save(), save(conf("a"), conf("A", id="x")),
            save(conf("a", id="x"), conf("b", id="x ")), save(conf("a", id=" ")), save(conf(" ")), save(conf(None)), save({"name": "默认"}),
            save({"name": "空值", "id": "e", "type": None, "config": None, "switchs": None, "enabled": None}),
            save(conf("电报", config={"TELEGRAM_CHAT_ID": "1", "TELEGRAM_USERS": "2", "TELEGRAM_ADMINS": "3", "K": 1})),
            save(conf("企微", "wechat", config={"WECHAT_ADMINS": "3", "WECHAT_CORPID": "c"})),
            save(conf("Straße"), conf("STRASSE", id="s2"))]},
        {"name": "渠道配置：已保存的旧配置", "config": {"Notifications": ["x", {"name": "旧", "type": "telegram"}, {"name": "旧"}]}, "requests": [
            save(conf("新"))]},
        {"name": "渠道配置：旧配置没有编号", "config": {"Notifications": [{"name": "旧", "type": "telegram"}, "x"]}, "requests": [
            save(conf("新")), save(conf("新"))]},
        {"name": "渠道配置：已保存的配置损坏", "config": {"Notifications": [{"name": ""}]}, "requests": [save(conf("新"))]},
        {"name": "渠道配置：请求体", "requests": [
            save({"name": 1}), save({"config": "x"}), save("x"), save({"enabled": "maybe"}), save({"enabled": "yes", "name": "n", "id": "i"}),
            req("POST", "/notification/config", {}), req("POST", "/notification/config"), req("POST", "/notification/config", raw="[")]},
        {"name": "渠道配置：登录缓存随改名与删除同步", "config": {"Notifications": [
            conf("旧名", "wechatclawbot", id="bot-1"), conf("删除", "wechatclawbot", id="bot-2"), conf("保留", "wechatclawbot", id="bot-3")]},
         "states": {"旧名": STATE, "bot-2": STATE, "删除": STATE, "bot-3": STATE, "保留": STATE}, "requests": [
            save(conf("新名", "wechatclawbot", id="bot-1"), conf("保留", "wechatclawbot", id="bot-3"))]},
        {"name": "渠道管理", "states": {"源": STATE, "已有": {**STATE, "account_id": "b"}}, "requests": [
            manage("WechatClawBot", "status", user=USER), manage("Telegram", "status", {}), manage("WechatClawBot", "nope", {}),
            manage("微信ClawBot", "nope"), manage("WechatClawBot", "status", {}), manage("WechatClawBot", "test_connection"),
            manage("WechatClawBot", "migrate_cache", {}), manage("WechatClawBot", "migrate_cache", {"old_name": "源", "new_name": "已有"}),
            manage("WechatClawBot", "migrate_cache", {"old_name": "源", "new_name": "源"}),
            manage("WechatClawBot", "migrate_cache", {"old_name": "没有", "new_name": "目标"}),
            manage("WechatClawBot", "migrate_cache", {"old_name": "源", "new_name": "目标"}),
            manage("WechatClawBot", "migrate_cache", {"old_name": "源", "new_name": "已有", "overwrite": True, "cleanup_old": 1}),
            manage("WechatClawBot", "reconcile_config", {"previous": [conf("已有", "wechatclawbot", id="z")], "current": []})]},
        {"name": "渠道管理：请求体", "requests": [
            req("POST", "/notification/manage", {}), manage(1, None), manage("a", "b", []), manage("a", "b", None), req("POST", "/notification/manage", []),
            req("POST", "/notification/manage"), manage("WechatClawBot", "status", {"action": "x"}), manage("WechatClawBot", "status", {"channel": "x"})]},
    ]


UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: PLR0915
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import asyncio  # noqa: PLC0415
    import datetime as dt  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.web.security.access import verify_token  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies.message import get_message_query_service  # noqa: PLC0415
    from app.api.endpoints import message as message_endpoint  # noqa: PLC0415
    from app.api.endpoints import notification as notification_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.messaging.message import MessageQueryService  # noqa: PLC0415
    from app.db.adapters.transaction import TransactionalWriteRunner  # noqa: PLC0415
    from app.db.oper.message import MessageOper  # noqa: PLC0415
    from app.db.session import SessionFactory, async_session_scope  # noqa: PLC0415
    from app.db.uow import configure_transaction_runners  # noqa: PLC0415
    from app.modules.wechatclawbot import WechatClawBotModule  # noqa: PLC0415
    from app.modules.wechatclawbot.wechatclawbot import WechatClawBot  # noqa: PLC0415
    from app.runtime.cache import FileCache  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.token import TokenPayload  # noqa: PLC0415
    from app.startup.composition import configuration as composition  # noqa: PLC0415

    runner = TransactionalWriteRunner(sync_session=SessionFactory, async_session=async_session_scope)
    configure_transaction_runners(sync=runner.sync, async_=runner.async_)

    class Executor:
        async def run(self, func: Any, *args: Any) -> Any:
            return await asyncio.to_thread(func, *args)

    composed = asyncio.run(composition.compose_configuration(executor=Executor(), settings=settings))
    composition.publish_configuration(composed, settings)
    _configure_services(composed.system_config.get)
    from app.startup.composition import system as system_composition  # noqa: PLC0415
    events: list[dict[str, Any]] = []

    async def record(etype: Any, data: Any, **_: Any) -> None:
        events.append(json.loads(json.dumps({"event": etype.name, "key": sorted(data.key), "value": data.value, "change_type": data.change_type})))

    system_composition.eventmanager.async_send_event_strict = record  # type: ignore[method-assign]
    fixed = dt.datetime.fromisoformat(FIXED_NOW)
    import time as real_time  # noqa: PLC0415
    message_endpoint.time = SimpleNamespace(  # type: ignore[attr-defined]
        time=fixed.timestamp, localtime=real_time.localtime, strftime=real_time.strftime)

    module = WechatClawBotModule()
    module.get_configs = dict  # type: ignore[method-assign]
    module.get_config = lambda _name=None: None  # type: ignore[method-assign]
    module.get_instance = lambda _name=None: None  # type: ignore[method-assign]

    from app.chain.notification import NotificationChain  # noqa: PLC0415

    class Chain(NotificationChain):
        """渠道模块只装载 ``ClawBot``：另外两个渠道没有管理动作。"""

        def __init__(self) -> None:
            pass

        def run_module(self, method: str, *args: Any, **kwargs: Any) -> Any:
            return getattr(module, method)(*args, **kwargs)

    notification_endpoint.NotificationChain = Chain  # type: ignore[attr-defined]

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        return SimpleNamespace(is_active=True, **config_write.PRINCIPALS[request.headers["x-contract-user"]])

    def token(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        user = config_write.PRINCIPALS[request.headers["x-contract-user"]]
        return TokenPayload(sub=user["id"], username=user["name"], super_user=user["is_superuser"])

    principal.__annotations__ = token.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(message_endpoint.router, prefix="/api/v1/message")
    app.include_router(notification_endpoint.router, prefix="/api/v1/notification")
    app.dependency_overrides.update({
        auth_deps.get_current_user: principal, auth_deps.get_current_user_async: principal, verify_token: token,
        get_message_query_service: lambda: MessageQueryService(MessageOper())})
    client = TestClient(app, raise_server_exceptions=False)

    cache = FileCache()
    names = {n for s in api_scenarios() for n in s.get("states", {})} | {"bot-1", "目标", "z"}
    keys = {WechatClawBot._build_cache_key(n): n for n in names}  # noqa: SLF001

    def states() -> dict[str, Any]:
        found = {name: cache.get(key) for key, name in keys.items()}
        return {name: json.loads(content) for name, content in sorted(found.items()) if content}

    scenarios = []
    for scenario in api_scenarios():
        config = scenario.get("config", {})
        with SessionFactory() as db:
            db.execute(text("TRUNCATE systemconfig, message RESTART IDENTITY"))
            for key, value in config.items():
                db.execute(text("INSERT INTO systemconfig (key, value) VALUES (:k, CAST(:v AS json))"), {"k": key, "v": json.dumps(value, ensure_ascii=False)})
            for item in scenario.get("messages", []):
                values = {**{k: item[k] for k in row("", "")}, "note": json.dumps(item["note"]) if item["note"] is not None else None}
                db.execute(text("INSERT INTO message (channel, source, mtype, title, text, image, poster, link, userid, reg_time, action, note) VALUES "
                                "(:channel, :source, :mtype, :title, :text, :image, :poster, :link, :userid, :reg_time, :action, CAST(:note AS json))"), values)
            db.commit()
        composed.system_config.load_snapshot()
        for key in keys:
            cache.delete(key)
        for name, value in scenario.get("states", {}).items():
            cache.set(WechatClawBot._build_cache_key(name), json.dumps(value).encode())  # noqa: SLF001
        exchanges = []
        for request in scenario["requests"]:
            request = json.loads(json.dumps(request, ensure_ascii=False, sort_keys=True))  # noqa: PLW2901
            kwargs: dict[str, Any] = {"headers": {"x-contract-user": request["user"]}}
            if "raw" in request or "body" in request:
                kwargs["content"] = (request["raw"] if "raw" in request else json.dumps(request["body"], ensure_ascii=False)).encode()
                kwargs["headers"]["content-type"] = "application/json"
            events.clear()
            url = "/api/v1" + request["path"] + ("?" + request["query"] if "query" in request else "")
            response = client.request(request["method"], url, **kwargs)
            with SessionFactory() as db:
                stored = {k: json.loads(v) if v is not None else None for k, v in db.execute(text("SELECT key, value::text FROM systemconfig ORDER BY key"))}
            exchanges.append({"request": request, "status": response.status_code, "json": config_write._clean_all(response.json()),  # noqa: SLF001
                              "events": list(events), "config": stored, "states": states()})
        scenarios.append({"name": scenario["name"], "config": config, "messages": scenario.get("messages", []), "states": scenario.get("states", {}),
                          "exchanges": exchanges})
    scenarios = json.loads(UUID.sub("<uuid>", json.dumps(scenarios, ensure_ascii=False)))
    return {"now": FIXED_NOW, "state_files": {name: key for key, name in keys.items()}, "scenarios": scenarios}


CHILDREN = {"units": child_units, "api": child_api}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t87")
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

    def meta(extra: dict[str, Any]) -> dict[str, Any]:
        return transfer._meta(python_repo, {"generator": GENERATOR, **extra})  # noqa: SLF001

    units = transfer._run_child("units", python_repo)  # noqa: SLF001
    counts = {name: len(units[name]) for name in ("renders", "schedules", "routes", "switches", "channels", "markdown", "systems")}
    transfer._write(output / "units.json", {"meta": meta(counts), **units})  # noqa: SLF001
    api = site._with_database(args.pg_url, args.pg_prefix, lambda url, extra: transfer._run_child(  # noqa: SLF001
        "api", python_repo, {"db_url": url}, extra))
    exchanges = sum(len(s["exchanges"]) for s in api["scenarios"])
    transfer._write(output / "api.json", {"meta": meta({  # noqa: SLF001
        "scenarios": len(api["scenarios"]), "exchanges": exchanges,
        "normalization": {"error": "pydantic 错误文本去掉 input_value、input_type 与文档链接", "uuid": "随机生成的渠道编号换成 <uuid>"}}), **api})
    print(f"单元 {counts}，接口 {exchanges} 个请求，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
