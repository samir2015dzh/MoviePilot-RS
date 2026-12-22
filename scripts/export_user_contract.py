#!/usr/bin/env python3
"""
从 Python 版导出用户管理与渠道授权契约（工单 #86）：``/user`` 写接口、``/authorization`` 与渠道授权服务。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_user_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/user \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres

输出：

- ``schema.json``：5 个请求体模型的 pydantic 校验结构（同 ``config_write/schema.json``，Rust 在运行时按它校验），以及
  渠道操作与能力的对应清单。
- ``api.json``：在一次性库上依次执行的场景。每一步是一次接口请求（``TestClient`` 调用真实端点与真实 ``UserService``、
  ``ChannelAuthorizationService``）、一次授权服务调用或一条准备数据的 SQL，记录结果与变动后的数据表。

登录主体按请求头从库里读取真实账号，令牌校验不在本契约内。凭据与用户标识都是合成值；随机编号、关联码换成按出现
次序编号的占位符，密码哈希换成校验通过的原文标记。
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
GENERATOR = "scripts/export_user_contract.py"
NOW = 1772716029.0
SEED_HASH = "seed-hash"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    import importlib.util  # noqa: PLC0415

    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


message = _load("export_message_contract")
config_write, site, transfer = message.config_write, message.site, message.transfer


# ---------------------------------------------------------------------------
# 校验结构
# ---------------------------------------------------------------------------
def _open_json(node: Any) -> Any:
    """``JsonData`` 接受任何 JSON 值并原样保留，在结构里按 ``any`` 处理。"""
    if isinstance(node, dict):
        if node.get("type") == "definition-ref" and "JsonData" in node["schema_ref"]:
            return {"type": "any"}
        return {key: _open_json(value) if key not in {"cls", "function"} else value for key, value in node.items()}
    if isinstance(node, (list, tuple)):
        return type(node)(_open_json(item) for item in node)
    return node


def child_schema(payload: dict[str, Any]) -> dict[str, Any]:
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from pydantic import TypeAdapter  # noqa: PLC0415

    from app.domain import authorization as rules  # noqa: PLC0415
    from app.schemas import authorization, user  # noqa: PLC0415

    models = (user.UserCreate, user.UserUpdate, user.CurrentUserUpdate, authorization.ChannelMemberUpdate, authorization.ChannelMemberCreate)
    return {
        "requests": {model.__name__: config_write.convert(_open_json(TypeAdapter(model).core_schema)) for model in models},
        "channels": {kind: entry[0] for kind, entry in rules.LEGACY_CHANNELS.items()},
        "scopes": list(rules.AUTHORIZATION_SCOPES),
        "operation_scopes": dict(sorted(rules.CHANNEL_OPERATION_SCOPES.items())),
        "public_operations": sorted(rules.CHANNEL_PUBLIC_OPERATIONS),
    }


# ---------------------------------------------------------------------------
# 场景
# ---------------------------------------------------------------------------
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
GIF = "R0lGODlhAQABAIAAAP///wAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw=="
PASSWORD = "Passw0rd!"
ADMIN, MANAGER, USER, SPARE = 1, 2, 3, 4
UNSET = object()


def account(user_id: int, name: str, **extra: Any) -> dict[str, Any]:
    return {"id": user_id, "name": name, "account_type": "local", "email": None, "is_active": True, "is_superuser": False, "avatar": None,
            "is_otp": False, "permissions": {}, "settings": {}, **extra}


USERS = [
    account(ADMIN, "admin", is_superuser=True), account(MANAGER, "manager", permissions={"search": True, "subscribe": True, "manage": True}),
    account(USER, "user", email="user@example.com", permissions={"search": True}, settings={"telegram_userid": "300"}),
    account(SPARE, "spare", is_superuser=True, is_active=False),
]


def bot(ident: str, name: str, kind: str = "telegram", **extra: Any) -> dict[str, Any]:
    return {"id": ident, "name": name, "type": kind, "enabled": True, "config": {"TELEGRAM_TOKEN": "synthetic-token"}, "switchs": [], **extra}


CHANNELS = [bot("tg-a", "机器人A"), bot("tg-b", "机器人B"), bot("wx-a", "微信A", "wechat"), bot("claw-a", "爪", "wechatclawbot"),
            bot("tg-off", "停用", enabled=False), bot("slack-a", "其他", "slack")]


def http(user: int, method: str, path: str, body: Any = UNSET, **extra: Any) -> dict[str, Any]:
    return {"http": {"user": user, "method": method, "path": path, **({} if body is UNSET else {"body": body}), **extra}}


def upload(user: int, target: Any, content: str = PNG, **extra: Any) -> dict[str, Any]:
    return http(user, "POST", f"/user/avatar/{target}", file={"field": "file", "name": "头像.png", "type": "image/png", "content": content, **extra})


def call(op: str, *args: Any) -> dict[str, Any]:
    return {"call": {"op": op, "args": list(args)}}


def sql(text: str) -> dict[str, Any]:
    return {"sql": text}


def channels(value: Any) -> dict[str, Any]:
    return {"channels": value}


def later(seconds: float) -> dict[str, Any]:
    return {"advance": seconds}


TG, WX, CLAW = "Telegram", "微信", "微信ClawBot"
A42 = "{member:tg-a/42}"


def member(status: str = "approved", role: str = "member", scopes: Any = ("search", "subscribe", "download")) -> dict[str, Any]:
    return {"status": status, "role": role, "scopes": list(scopes)}


def owners(username: str, base: int) -> list[dict[str, Any]]:
    """归到 ``username`` 名下的一条订阅、一条订阅历史和一条下载历史。"""
    return [
        sql(f"INSERT INTO subscribe (id, name, type, media_source, media_id, season, username, identity_key, state) VALUES "
            f"({base}, '剧', '电视剧', 'themoviedb', '{base}', 1, {username}, 'key-{base}', 'R')"),
        sql(f"INSERT INTO subscribehistory (id, name, type, username) VALUES ({base}, '剧', '电视剧', {username})"),
        sql(f"INSERT INTO downloadhistory (id, path, type, title, username) VALUES ({base}, '/d/{base}', '电视剧', '剧', {username})"),
    ]


CHANNEL_NAME = "(SELECT u.name FROM channelauthorization m JOIN \"user\" u ON u.id = m.user_id WHERE m.notification_id = 'tg-a' AND m.sender_id = '42')"


def update_body(user_id: int, name: str, **extra: Any) -> dict[str, Any]:
    return {"id": user_id, "name": name, **extra}


def scenarios() -> list[dict[str, Any]]:  # noqa: PLR0915
    full = {"name": "full", "email": "a@b.c", "is_active": True, "is_superuser": True, "avatar": f"data:image/png;base64,{PNG}", "is_otp": False,
            "permissions": {"search": "yes", "features": {"x": 1}, "unknown": 1}, "settings": {"nickname": "昵称", "deep": [1.5, None, {"a": True}]},
            "password": PASSWORD, "id": 99, "account_type": "channel", "hashed_password": "x", "otp_secret": "x"}
    long_password = "a1" + "长" * 30
    create = [
        http(ADMIN, "POST", "/user/", {"name": "new"}), http(ADMIN, "POST", "/user/", full),
        http(ADMIN, "POST", "/user/", {"name": "new"}), http(ADMIN, "POST", "/user/", {"name": "weak", "password": "1"}),
        http(ADMIN, "POST", "/user/", {"name": "empty", "password": ""}), http(ADMIN, "POST", "/user/", {"name": "long", "password": long_password}),
        http(ADMIN, "POST", "/user/", {"name": "", "is_active": False}),
        http(ADMIN, "POST", "/user/", {"name": "nulls", "is_otp": True, "permissions": None, "settings": None}),
        http(ADMIN, "POST", "/user/", {}), http(ADMIN, "POST", "/user/", {"name": 1, "is_superuser": "maybe", "email": [], "settings": [], "password": 1}),
        http(ADMIN, "POST", "/user/", {"name": "x", "is_superuser": None, "permissions": {"search": "maybe", "features": {"a": "x"}}}),
        http(ADMIN, "POST", "/user/", {"name": "x", "permissions": [], "is_active": 2}),
        http(ADMIN, "POST", "/user/", []), http(ADMIN, "POST", "/user/"), http(ADMIN, "POST", "/user/", raw="{"),
        http(MANAGER, "POST", "/user/", {"name": "x"}), http(USER, "POST", "/user/", {}), http(ADMIN, "GET", "/user/"),
    ]
    update = [
        http(ADMIN, "PUT", "/user/", update_body(USER, "user", email="n@example.com", permissions={"manage": True}, settings={"wechat_userid": "w"},
                                                 avatar=f"data:image/gif;base64,{GIF}", is_superuser=False)),
        http(ADMIN, "PUT", "/user/", update_body(USER, "user")),
        http(ADMIN, "PUT", "/user/", update_body(USER, "user", password=PASSWORD)),
        http(ADMIN, "PUT", "/user/", update_body(USER, "user", password="")), http(ADMIN, "PUT", "/user/", update_body(USER, "user", password="abcdef")),
        http(ADMIN, "PUT", "/user/", update_body(USER, "user", password=long_password)),
        http(ADMIN, "PUT", "/user/", update_body(USER, "")), http(ADMIN, "PUT", "/user/", update_body(77, "")), http(ADMIN, "PUT", "/user/", update_body(77, "x")),
        http(ADMIN, "PUT", "/user/", update_body(USER, "manager")), http(ADMIN, "PUT", "/user/", update_body("3", "user", is_otp=True)),
        http(ADMIN, "PUT", "/user/", {"name": "user"}), http(ADMIN, "PUT", "/user/", {"id": "x", "name": None, "password": 1}),
        http(MANAGER, "PUT", "/user/", update_body(MANAGER, "manager", is_superuser=True)),
        http(USER, "PUT", "/user/", update_body(USER, "user", is_superuser=True)), http(USER, "PUT", "/user/", {"id": "x"}),
        http(ADMIN, "PUT", "/user/", update_body(ADMIN, "admin")), http(ADMIN, "PUT", "/user/", update_body(ADMIN, "admin", is_superuser=True, is_active=False)),
        http(ADMIN, "PUT", "/user/", update_body(ADMIN, "root", is_superuser=True)),
        http(ADMIN, "PUT", "/user/", update_body(SPARE, "spare", is_superuser=True)),
        http(ADMIN, "PUT", "/user/", update_body(SPARE, "spare", is_superuser=True, is_active=False)),
        http(ADMIN, "PUT", "/user/", update_body(MANAGER, "manager", is_superuser=True)),
        http(ADMIN, "PUT", "/user/", update_body(ADMIN, "root", is_superuser=False)),
    ]
    rename = [
        *owners("'user'", 1), http(USER, "POST", "/user/config/Dashboard", {"a": 1}),
        http(ADMIN, "PUT", "/user/", update_body(USER, "renamed", settings={"telegram_userid": "300"})),
        http(USER, "GET", "/user/config/Dashboard"), http(USER, "POST", "/user/config/Dashboard", {"a": 2}),
        http(ADMIN, "DELETE", "/user/name/user"), http(ADMIN, "DELETE", "/user/name/renamed"), http(ADMIN, "POST", "/user/", {"name": "renamed"}),
    ]
    delete = [
        http(MANAGER, "DELETE", "/user/id/3"), http(USER, "DELETE", "/user/name/user"), http(ADMIN, "DELETE", "/user/id/x"),
        http(ADMIN, "DELETE", "/user/id/77"), http(ADMIN, "DELETE", "/user/name/nobody"), http(ADMIN, "DELETE", "/user/id/1"),
        http(ADMIN, "DELETE", "/user/name/admin"), http(ADMIN, "DELETE", "/user/id/4"), http(ADMIN, "DELETE", "/user/id/3"),
        http(ADMIN, "DELETE", "/user/name/manager"), http(ADMIN, "DELETE", "/user/id/3"),
        http(ADMIN, "POST", "/user/", {"name": "second", "is_superuser": True}), http(ADMIN, "DELETE", "/user/id/1"),
    ]
    current = [
        http(USER, "PUT", "/user/current", {}), http(USER, "PUT", "/user/current", {"email": "me@example.com"}),
        http(USER, "PUT", "/user/current", {"settings": {"telegram_userid": "301", "x": [1, {"y": None}]}, "avatar": f"data:image/png;base64,{PNG}"}),
        http(USER, "PUT", "/user/current", {"password": PASSWORD}), http(USER, "PUT", "/user/current", {"password": ""}),
        http(USER, "PUT", "/user/current", {"password": None, "email": None}), http(USER, "PUT", "/user/current", {"password": "123456"}),
        http(USER, "PUT", "/user/current", {"password": long_password}), http(USER, "PUT", "/user/current", {"settings": None, "avatar": None}),
        http(USER, "PUT", "/user/current", {"avatar": ""}),
        http(USER, "PUT", "/user/current", {"is_superuser": True}),
        http(USER, "PUT", "/user/current", {"email": 1, "permissions": {"manage": True}, "name": "admin", "id": 1, "is_active": True}),
        http(USER, "PUT", "/user/current", []), http(USER, "PUT", "/user/current"), http(ADMIN, "PUT", "/user/current", {"email": "root@example.com"}),
    ]
    avatar = [
        upload(USER, USER), upload(USER, ADMIN), upload(MANAGER, USER), upload(ADMIN, USER, GIF), upload(ADMIN, 77), upload(USER, "x"),
        http(USER, "POST", "/user/avatar/3"), http(USER, "POST", "/user/avatar/x"), http(USER, "POST", "/user/avatar/1"),
        upload(USER, USER, field="other"), upload(USER, USER, name=None, type=None), http(USER, "GET", "/user/current"),
    ]
    values = [{"a": [1, 2.5]}, 0, 5, "text", "", None, True, False, [], [1], {}, {"b": None}]
    config = [step for value in values for step in (http(USER, "POST", "/user/config/Dashboard", value), http(USER, "GET", "/user/config/Dashboard"))]
    config += [
        http(USER, "POST", "/user/config/Dashboard"), http(USER, "POST", "/user/config/empty"), http(USER, "POST", "/user/config/bad", raw="{x"),
        http(USER, "POST", "/user/config/Downloaders", [{"name": "x"}]), http(USER, "POST", "/user/config/%E9%94%AE%20a", 1),
        http(MANAGER, "GET", "/user/config/Dashboard"), http(MANAGER, "POST", "/user/config/Dashboard", "mine"), http(USER, "GET", "/user/config/Downloaders"),
    ]
    review = [
        http(ADMIN, "GET", "/authorization/"), call("request", TG, "机器人A", "42", "小明"), call("request", TG, "机器人A", "42", "改名"),
        call("request", TG, "机器人B", "42", ""), call("request", WX, "微信A", "w1", "微"), call("request", CLAW, "爪", "c1", "爪友"),
        call("request", TG, "机器人A", "", "x"), call("request", TG, "停用", "1", "x"), call("request", TG, "微信A", "1", "x"), call("request", "Slack", "其他", "1", "x"),
        http(ADMIN, "GET", "/authorization/"), http(MANAGER, "GET", "/authorization/"), http(USER, "PUT", f"/authorization/{A42}", member()),
        http(ADMIN, "PUT", f"/authorization/{A42}", member()), http(ADMIN, "PUT", f"/authorization/{A42}", {"status": "approved", "role": "admin", "scopes": []}),
        http(ADMIN, "PUT", f"/authorization/{A42}", {"status": "rejected"}), http(ADMIN, "PUT", f"/authorization/{A42}", member("disabled", scopes=["schedule", "search", "search"])),
        call("request", TG, "机器人A", "42", "再申请"), http(ADMIN, "PUT", "/authorization/none", member()),
        http(ADMIN, "PUT", f"/authorization/{A42}", {"status": "pending"}), http(ADMIN, "PUT", f"/authorization/{A42}", {}),
        http(ADMIN, "PUT", f"/authorization/{A42}", {"status": 1, "role": "root", "scopes": ["search", "admin", 1]}),
        http(ADMIN, "PUT", f"/authorization/{A42}", {"status": "approved", "scopes": "search"}), http(ADMIN, "PUT", f"/authorization/{A42}", []),
        http(ADMIN, "PUT", "/authorization/{member:wx-a/w1}", member()), http(ADMIN, "PUT", "/authorization/{member:claw-a/c1}", member("rejected")),
        channels([bot("tg-a", "新名字"), bot("tg-b", "机器人B", enabled=False), bot("wx-a", "变类型")]),
        http(ADMIN, "GET", "/authorization/"), http(ADMIN, "PUT", f"/authorization/{A42}", member()), http(ADMIN, "PUT", "/authorization/{member:tg-b/42}", member()),
        http(ADMIN, "PUT", "/authorization/{member:wx-a/w1}", member("disabled")), http(ADMIN, "PUT", "/authorization/{member:claw-a/c1}", member()),
    ]
    direct = [
        http(ADMIN, "POST", "/authorization/", {"notification_id": "tg-a", "sender_id": " 42 ", "display_name": " 备注 ", **member(role="admin")}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "tg-a", "sender_id": "42", "display_name": "新备注", **member("disabled")}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "wx-a", "sender_id": "w1", "status": "approved"}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "tg-off", "sender_id": "1", "status": "approved"}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "slack-a", "sender_id": "1", "status": "approved"}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "none", "sender_id": "1", "status": "approved"}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "tg-a", "sender_id": "  ", "status": "approved"}),
        http(ADMIN, "POST", "/authorization/", {}), http(ADMIN, "POST", "/authorization/", {"notification_id": "", "sender_id": "", "status": "pending", "display_name": None}),
        http(ADMIN, "POST", "/authorization/", {"notification_id": "n" * 129, "sender_id": "s" * 257, "status": "approved", "display_name": "x" * 257}),
        http(MANAGER, "POST", "/authorization/", {"notification_id": "tg-a", "sender_id": "9", "status": "approved"}), http(ADMIN, "POST", "/authorization/"),
    ]
    effective = [
        call("principal", "none"), call("resolve", TG, "机器人A", "42"), call("request", TG, "机器人A", "42", "小明"), call("principal", A42),
        call("is_admin", TG, "机器人A", "42"), call("update", A42, member(), 1), call("principal", A42), call("principal", A42, "schedule"), call("principal", A42, "download"),
        call("resolve", TG, "机器人A", "42", "search"), call("resolve", TG, "机器人B", "42"), call("resolve", TG, "没有", "42"), call("is_admin", TG, "没有", "42"),
        *[call("authorize_operation", A42, op) for op in ("media.search", "search.torrents", "subscription.add", "download.add", "site.list", "subscription.delete")],
        call("update", A42, member(scopes=["search"]), 1), call("authorize_operation", A42, "subscription.add"), call("authorize_operation", A42, "media.detail"),
        call("update", A42, member(role="admin", scopes=[]), 1), call("principal", A42), call("is_admin", TG, "机器人A", "42"), call("is_admin", TG, "机器人B", "42"),
        call("authorize_operation", A42, "site.list"), call("principal", A42, "schedule"),
        call("update", A42, member("disabled", role="admin"), 1), call("principal", A42), call("is_admin", TG, "机器人A", "42"),
        call("update", A42, member("pending"), 1), call("update", A42, member(role="root"), 1), call("update", A42, member(scopes=["root"]), 1), call("update", "none", member(), 1),
        call("update", A42, member(), 1), call("delivery", A42), call("delivery", "none"), call("memory_owner", TG, "机器人A", "42"), call("memory_owner", TG, "停用", "42"),
        call("find", TG, "机器人A", "42"), call("find", TG, "机器人A", "43"),
        channels([bot("tg-a", "改名")]), call("principal", A42), call("delivery", A42), call("find", TG, "机器人A", "42"), call("memory_owner", TG, "改名", "42"),
        channels([bot("tg-a", "改名", enabled=False)]), call("principal", A42), call("delivery", A42),
        channels([bot("tg-a", "改名", "wechat")]), call("principal", A42), channels([]), call("principal", A42), channels(None), call("request", TG, "机器人A", "1", "x"),
        channels([bot("x", "重名", enabled=True), bot("y", "中间"), bot("z", "重名", "wechat")]), call("request", TG, "重名", "1", "x"), call("request", WX, "重名", "1", "x"),
        channels(CHANNELS), sql("UPDATE \"user\" SET is_active = FALSE WHERE account_type = 'channel'"), call("principal", A42),
        sql("UPDATE \"user\" SET is_active = TRUE, notification_identity = 'other-identity' WHERE account_type = 'channel' AND name = " + CHANNEL_NAME), call("principal", A42),
    ]
    bind = [
        call("request", TG, "机器人A", "42", "小明"), *owners(CHANNEL_NAME, 1), *owners("'user'", 2), call("create_binding", USER),
        call("bind", TG, "机器人A", "42", "小明", "wrong"), call("bind", TG, "机器人A", "42", "小明", "{code:1}"), call("bind", TG, "机器人A", "42", "小明", "{code:1}"),
        call("principal", A42), call("update", A42, member(scopes=["search", "subscribe", "download", "schedule"]), 1), call("principal", A42),
        call("principal", A42, "subscribe"), sql("UPDATE \"user\" SET permissions = '{\"search\": 1, \"subscribe\": true, \"manage\": true}' WHERE id = 3"), call("principal", A42),
        call("update", A42, member(role="admin"), 1), call("principal", A42), call("is_admin", TG, "机器人A", "42"),
        sql("UPDATE \"user\" SET is_superuser = TRUE WHERE id = 3"), call("is_admin", TG, "机器人A", "42"), call("principal", A42),
        http(ADMIN, "GET", "/authorization/"), call("create_binding", USER), call("bind", TG, "机器人A", "42", "小明", "{code:2}"),
        call("create_binding", MANAGER), call("bind", TG, "机器人A", "42", "小明", "{code:3}"), call("bind", TG, "机器人B", "7", "新人", "{code:3}"),
        call("principal", "{member:tg-b/7}"), http(ADMIN, "DELETE", "/user/id/3"), call("principal", A42), http(ADMIN, "GET", "/authorization/"),
        call("create_binding", MANAGER), call("bind", TG, "机器人A", "42", "小明", "{code:4}"),
    ]
    codes = [
        call("create_binding", 77), call("create_binding", SPARE), call("create_binding", USER), call("create_binding", USER), call("create_binding", MANAGER),
        call("bind", TG, "机器人A", "1", "x", "{code:1}"), later(298), call("bind", TG, "停用", "1", "x", "{code:2}"), later(1), call("bind", TG, "机器人A", "1", "x", "{code:2}"),
        call("bind", TG, "机器人A", "1", "x", "{code:3}"), http(USER, "POST", "/authorization/binding"), call("bind", WX, "微信A", "w", "x", "{code:4}"),
        call("create_binding", USER), sql("UPDATE \"user\" SET notification_identity = 'replaced' WHERE id = 3"), call("bind", TG, "机器人B", "2", "x", "{code:5}"),
        call("create_binding", USER), sql("UPDATE \"user\" SET is_active = FALSE WHERE id = 3"), call("bind", TG, "机器人B", "3", "x", "{code:6}"),
        call("create_binding", MANAGER), sql("UPDATE \"user\" SET notification_identity = 'gone' WHERE name = (SELECT u.name FROM channelauthorization m "
                                             "JOIN \"user\" u ON u.id = m.user_id WHERE m.notification_id = 'tg-b' AND m.sender_id = '3')"),
        call("bind", TG, "机器人B", "3", "x", "{code:7}"),
        call("request", TG, "机器人B", "4", "x"), sql("UPDATE channelauthorization SET linked_user_id = 1 WHERE sender_id = '4'"), call("bind", TG, "机器人B", "4", "x", "{code:7}"),
    ]
    conflict = [
        call("request", TG, "机器人A", "42", "小明"), *owners(CHANNEL_NAME, 1), call("create_binding", USER),
        call("bind", TG, "机器人A", "42", "小明", "{code:1}"), call("request", TG, "机器人B", "5", "乙"),
        *[{"sql": step["sql"].replace("'tg-a'", "'tg-b'").replace("'42'", "'5'").replace("'themoviedb', '2'", "'themoviedb', '1'")} for step in owners(CHANNEL_NAME, 2)],
        call("create_binding", USER), call("bind", TG, "机器人B", "5", "乙", "{code:2}"),
        sql("DELETE FROM subscribe WHERE id = 1"), call("bind", TG, "机器人B", "5", "乙", "{code:2}"),
    ]
    internal = [
        call("request", TG, "机器人A", "42", "小明"), http(ADMIN, "GET", "/user/"),
        http(ADMIN, "PUT", "/user/", {"id": "{user:tg-a/42}", "name": "stolen", "is_superuser": True, "password": PASSWORD}),
        http(ADMIN, "DELETE", "/user/id/{user:tg-a/42}"), upload(ADMIN, "{user:tg-a/42}"),
    ]
    named = {"create": create, "update": update, "rename_and_delete": rename, "delete": delete, "current": current, "avatar": avatar, "config": config, "review": review,
             "direct": direct, "effective": effective, "bind": bind, "codes": codes, "conflict": conflict, "internal_account": internal}
    return [{"name": name, "users": USERS, "channels": CHANNELS, "steps": steps} for name, steps in named.items()]


# ---------------------------------------------------------------------------
# 执行
# ---------------------------------------------------------------------------
TABLES = {
    "users": 'SELECT id, name, account_type, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings, notification_identity '
             'FROM "user" ORDER BY id',
    "userconfig": "SELECT username, key, value::text AS value FROM userconfig ORDER BY username, key",
    "members": "SELECT id, notification_id, channel, sender_id, display_name, status, role, scopes, user_id, user_identity, linked_user_id, created_at, updated_at, origin, "
               "reviewed_by FROM channelauthorization ORDER BY created_at, sender_id",
    "bindings": "SELECT user_id, user_identity, expires_at, length(id) AS digest FROM channelbinding ORDER BY user_id",
    "subscribes": "SELECT id, username, identity_key FROM subscribe ORDER BY id",
    "histories": "SELECT 'subscribe' AS kind, id, username FROM subscribehistory UNION ALL SELECT 'download', id, username FROM downloadhistory ORDER BY kind, id",
}
HEX = re.compile(r"[0-9a-f]{32}(?![0-9a-f])")


def child_api(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import asyncio  # noqa: PLC0415
    import secrets as real_secrets  # noqa: PLC0415
    from dataclasses import is_dataclass  # noqa: PLC0415
    from functools import partial  # noqa: PLC0415
    from types import MappingProxyType, SimpleNamespace  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.endpoints import authorization as authorization_endpoint  # noqa: PLC0415
    from app.api.endpoints import user as user_endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.security import authorization as authorization_module  # noqa: PLC0415
    from app.application.security.token import verify_password  # noqa: PLC0415
    from app.application.security.user import UserService  # noqa: PLC0415
    from app.application.security.userconfig import get_configured_user_configuration  # noqa: PLC0415
    from app.chain.message import MessageChain  # noqa: PLC0415
    from app.db.adapters.authorization import authorization_scope  # noqa: PLC0415
    from app.db.adapters.transaction import TransactionalWriteRunner  # noqa: PLC0415
    from app.db.adapters.user import SqlAlchemyUserRepository  # noqa: PLC0415
    from app.db.oper import authorization as authorization_oper  # noqa: PLC0415
    from app.db.oper.userconfig import UserConfigOper  # noqa: PLC0415
    from app.db.session import SessionFactory, async_session_scope  # noqa: PLC0415
    from app.db.uow import SqlAlchemyAsyncUnitOfWork, configure_transaction_runners  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.startup.composition import configuration as composition  # noqa: PLC0415

    runner = TransactionalWriteRunner(sync_session=SessionFactory, async_session=async_session_scope)
    configure_transaction_runners(sync=runner.sync, async_=runner.async_)

    class Executor:
        async def run(self, func: Any, *args: Any) -> Any:
            return await asyncio.to_thread(func, *args)

    composed = asyncio.run(composition.compose_configuration(executor=Executor(), settings=settings))
    composition.publish_configuration(composed, settings)
    message._configure_services(composed.system_config.get)  # noqa: SLF001
    service = authorization_module.ChannelAuthorizationService(partial(authorization_scope, SessionFactory))
    authorization_module.configure_channel_authorization(service)
    clock = {"now": NOW}
    codes: list[str] = []

    def token_urlsafe(_size: int) -> str:
        codes.append(real_secrets.token_urlsafe(_size))
        return codes[-1]

    fake_time = SimpleNamespace(time=lambda: clock["now"])
    authorization_module.time = authorization_oper.time = fake_time  # type: ignore[attr-defined, assignment]
    authorization_module.secrets = SimpleNamespace(token_urlsafe=token_urlsafe)  # type: ignore[attr-defined, assignment]
    sent: list[dict[str, Any]] = []
    fields = ("channel", "source", "userid", "title", "text", "save_history", "private_delivery")
    MessageChain.__init__ = lambda _self: None  # type: ignore[method-assign, assignment]
    MessageChain.post_message = lambda _self, item: sent.append(  # type: ignore[method-assign, assignment]
        {name: item.model_dump(mode="json")[name] for name in fields})

    async def user_service():  # type: ignore[no-untyped-def]  # noqa: ANN202
        async with async_session_scope() as db:
            yield UserService(repository=SqlAlchemyUserRepository(db), unit_of_work=SqlAlchemyAsyncUnitOfWork(db), configuration=get_configured_user_configuration())

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        with SessionFactory() as db:
            return SqlAlchemyUserRepository(db).get_by_id(int(request.headers["x-contract-user"]))

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(user_endpoint.router, prefix="/api/v1/user")
    app.include_router(authorization_endpoint.router, prefix="/api/v1/authorization")
    app.dependency_overrides.update({
        auth_deps.get_current_user: principal, auth_deps.get_current_user_async: principal, auth_deps.get_user_service: user_service})
    client = TestClient(app, raise_server_exceptions=False)

    def rows(statement: str) -> list[dict[str, Any]]:
        with SessionFactory() as db:
            return [dict(row._mapping) for row in db.execute(text(statement))]  # noqa: SLF001

    def execute(statement: str) -> None:
        with SessionFactory() as db:
            db.connection().exec_driver_sql(statement.replace("%", "%%"))
            db.commit()

    def resolve(value: Any) -> Any:
        """替换参数里的 ``{member:实例/发送者}``、``{user:实例/发送者}`` 与 ``{code:序号}``。"""
        if isinstance(value, dict):
            return {key: resolve(item) for key, item in value.items()}
        if isinstance(value, list):
            return [resolve(item) for item in value]
        if not isinstance(value, str):
            return value
        found = re.search(r"\{(member|user|code):([^}/]+)(?:/([^}]+))?\}", value)
        if not found:
            return value
        kind, first, second = found.groups()
        if kind == "code":
            return codes[int(first) - 1]
        row = rows(f"SELECT id, user_id FROM channelauthorization WHERE notification_id = '{first}' AND sender_id = '{second}'")[0]  # noqa: S608
        replaced = row["id"] if kind == "member" else row["user_id"]
        return replaced if found.group(0) == value else value.replace(found.group(0), str(replaced))

    known_hashes: dict[str, str] = {}

    def snapshot(password: Any) -> dict[str, Any]:
        state = {name: rows(statement) for name, statement in TABLES.items()}
        for user in state["users"]:
            hashed = user.pop("hashed_password")
            if hashed and hashed not in known_hashes:
                known_hashes[hashed] = "seed" if hashed == SEED_HASH else password if verify_password(password, hashed) else "?"
            user["password"] = known_hashes[hashed] if hashed else hashed
        for item in state["userconfig"]:
            item["value"] = "<NULL>" if item["value"] is None else json.loads(item["value"])
        return state

    def plain(value: Any) -> Any:
        if is_dataclass(value) and not isinstance(value, type):
            shallow = {name: getattr(value, name) for name in value.__dataclass_fields__}
            return plain({k: v for k, v in shallow.items() if k not in {"hashed_password", "otp_secret"}})
        if isinstance(value, (dict, MappingProxyType)):
            return {k: plain(v) for k, v in value.items()}
        if isinstance(value, (list, tuple)):
            return [plain(v) for v in value]
        return value

    def invoke(op: str, args: list[Any]) -> Any:
        try:
            if op == "update":
                given = args[1]
                value = service.update(args[0], status=given["status"], role=given["role"], scopes=tuple(given["scopes"]), reviewer_id=args[2])
            elif op in {"principal", "resolve"}:
                size = {"principal": 1, "resolve": 3}[op]
                value = getattr(service, op)(*args[:size], capability=args[size] if len(args) > size else None)
            else:
                value = getattr(service, op)(*args)
        except (PermissionError, ValueError) as error:
            if op == "create_binding":  # 没有交给调用方的码不编号
                codes.pop()
            return {"error": type(error).__name__, "message": str(error)}
        return {"value": plain(value)}

    def request(step: dict[str, Any]) -> dict[str, Any]:
        step = resolve(step)
        kwargs: dict[str, Any] = {"headers": {"x-contract-user": str(step["user"])}}
        if "raw" in step or "body" in step:
            kwargs["content"] = (step["raw"] if "raw" in step else json.dumps(step["body"], ensure_ascii=False)).encode()
            kwargs["headers"]["content-type"] = "application/json"
        if "file" in step:
            given = step["file"]
            kwargs["files"] = {given["field"]: (given["name"], base64.b64decode(given["content"]), given["type"])}  # name 为空时是文本字段
        response = client.request(step["method"], "/api/v1" + step["path"], **kwargs)
        return {"status": response.status_code, "json": response.json()}

    out = []
    for scenario in json.loads(json.dumps(scenarios(), sort_keys=True)):  # 与写出的键序一致
        execute('TRUNCATE "user", userconfig, systemconfig, channelauthorization, channelbinding, subscribe, subscribehistory, downloadhistory RESTART IDENTITY CASCADE')
        with SessionFactory() as db:
            for user in scenario["users"]:
                db.execute(text('INSERT INTO "user" (id, name, account_type, email, hashed_password, is_active, is_superuser, avatar, is_otp, permissions, settings, '
                                "notification_identity) OVERRIDING SYSTEM VALUE VALUES (:id, :name, :account_type, :email, :hash, :is_active, :is_superuser, :avatar, :is_otp, "
                                "CAST(:permissions AS json), CAST(:settings AS json), :identity)"),
                           {**user, "hash": SEED_HASH, "permissions": json.dumps(user["permissions"]), "settings": json.dumps(user["settings"]), "identity": f"identity-{user['id']}"})
            db.execute(text("SELECT setval(pg_get_serial_sequence('\"user\"', 'id'), 10)"))
            db.execute(text("INSERT INTO systemconfig (key, value) VALUES ('Notifications', CAST(:v AS json))"), {"v": json.dumps(scenario["channels"], ensure_ascii=False)})
            db.commit()
        composed.system_config.load_snapshot()
        UserConfigOper().load_snapshot()
        clock["now"] = NOW
        codes.clear()
        previous: dict[str, Any] = {}
        steps = []
        for step in [{"seed": True}, *scenario["steps"]]:
            result: Any = None
            sent.clear()
            clock["now"] += 1
            password = None
            if "http" in step:
                body = step["http"].get("body")
                password = body.get("password") if isinstance(body, dict) else None
                result = request(step["http"])
            elif "call" in step:
                result = invoke(step["call"]["op"], resolve(step["call"]["args"]))
            elif "sql" in step:
                execute(step["sql"])
            elif "advance" in step:
                clock["now"] += step["advance"]
            elif "channels" in step:
                with SessionFactory() as db:
                    db.execute(text("UPDATE systemconfig SET value = CAST(:v AS json) WHERE key = 'Notifications'"), {"v": json.dumps(step["channels"], ensure_ascii=False)})
                    db.commit()
                composed.system_config.load_snapshot()
            state = snapshot(password)
            steps.append({**step, **({"result": result} if result is not None else {}), **({"sent": list(sent)} if sent else {}),
                          "changes": {name: value for name, value in state.items() if previous.get(name) != value}})
            previous = state
        text_form = json.dumps(steps, ensure_ascii=False)
        for index, code in enumerate(codes, 1):
            text_form = text_form.replace(code, f"<code-{index}>")
        names: dict[str, str] = {}
        text_form = HEX.sub(lambda found: names.setdefault(found.group(0), f"<id-{len(names) + 1}>"), text_form)
        out.append({"name": scenario["name"], "users": scenario["users"], "channels": scenario["channels"], "steps": json.loads(text_form)})
    return {"now": NOW, "scenarios": out}


CHILDREN = {"schema": child_schema, "api": child_api}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t86")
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

    schema = transfer._run_child("schema", python_repo)  # noqa: SLF001
    transfer._write(output / "schema.json", {"meta": meta({"requests": len(schema["requests"])}), **schema})  # noqa: SLF001
    api = site._with_database(args.pg_url, args.pg_prefix, lambda url, extra: transfer._run_child(  # noqa: SLF001
        "api", python_repo, {"db_url": url}, extra))
    steps = [step for scenario in api["scenarios"] for step in scenario["steps"]]
    counts = {"scenarios": len(api["scenarios"]), "requests": sum("http" in step for step in steps), "calls": sum("call" in step for step in steps)}
    transfer._write(output / "api.json", {"meta": meta({  # noqa: SLF001
        **counts, "normalization": {"id": "随机编号换成 <id-N>，按场景内首次出现编号", "code": "关联码换成 <code-N>", "password": "哈希换成校验通过的原文，预置账号为 seed"}}),
        **api})
    print(f"{counts}，已输出到 {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
