"""``POST /mcp`` 的协议与工具调用，以及 ``/mcp/tools`` 的发现与调用。

目录按 Rust 的名单裁剪（见 ``names.py``）。业务接口、服务脚本、消息与资料服务换成记录请求的替身，按用例返回固定响应。确认令牌与本地资料引用是随机的，
结果里换成占位符；用例用 ``{token}``、``{token:-2}``、``{ref:1}`` 引用之前返回的值。
"""

import hashlib
import json
import re
from pathlib import Path
from typing import Any

from mcp_export import case, load, write_ordered

NEEDS_DATABASE = False
VERSION = "v3.4.5"
KE = "ke_" + "A" * 43
KE_B = "ke_" + "b" * 42 + "-"
ORIGIN = "https://knowledge.example.test"


# --- 主体 -------------------------------------------------------------------

ALL = {"discovery": True, "search": True, "subscribe": True, "manage": True}
USERS: dict[str, dict[str, Any]] = {
    "admin": {"id": 1, "name": "admin", "is_superuser": True, "permissions": {}, "is_active": True, "notification_identity": "a" * 32},
    "user": {"id": 2, "name": "用户", "is_superuser": False, "permissions": {"search": True, "subscribe": True, "features": {"subscribe.tv": False}}, "is_active": True, "notification_identity": "b" * 32},
    "full": {"id": 3, "name": "full", "is_superuser": False, "permissions": ALL, "is_active": True, "notification_identity": "c" * 32},
    "none": {"id": 4, "name": "none", "is_superuser": False, "permissions": None, "is_active": True, "notification_identity": "d" * 32},
}


def key(user: str, number: int, **extra: Any) -> dict[str, Any]:
    return {"user": user, "key_id": f"00000000-0000-4000-8000-{number:012d}", "read_only": False, "scopes": None, "operations": None, **extra}


PRINCIPALS: dict[str, Any] = {
    "integration": None,
    "admin_key": key("admin", 1),
    "admin_read_only": key("admin", 2, read_only=True),
    "admin_scoped": key("admin", 3, scopes=["search"]),
    "admin_operations": key("admin", 4, operations=["scheduler.*", "media.search"]),
    "user_key": key("user", 5),
    "user_read_only": key("user", 6, read_only=True),
    "user_scoped": key("full", 7, scopes=["manage"]),
    "user_operations": key("full", 8, operations=["download.*", "site.list", "subscription.add"]),
    "user_invalid_operations": key("full", 9, operations=["invalid.*"]),
    "none_key": key("none", 10),
}


# --- 用例 -------------------------------------------------------------------


def rpc(method: Any, params: Any = ..., request_id: Any = 1, **extra: Any) -> dict[str, Any]:
    body = {"jsonrpc": "2.0", "method": method, **({} if params is ... else {"params": params}), **({} if request_id is ... else {"id": request_id})}
    return {"body": body, **extra}


def call(name: Any, arguments: Any = ..., **extra: Any) -> dict[str, Any]:
    return rpc("tools/call", {"name": name, **({} if arguments is ... else {"arguments": arguments})}, **extra)


def tool(tier: str) -> str:
    return f"moviepilot_api_{tier}"


def api(tier: str, operation_id: Any, response: Any = None, **arguments: Any) -> dict[str, Any]:
    return call(tool(tier), {"operation_id": operation_id, **arguments}, **({"api": response} if response is not None else {}))


def reply(body: Any, status: int = 200, **headers: str) -> dict[str, Any]:
    return {"status": status, "headers": {name.replace("_", "-"): value for name, value in headers.items()}, "body": body if isinstance(body, str) else json.dumps(body, ensure_ascii=False)}


OK = reply({"success": True, "message": None, "data": {"id": 1}})
DETAIL = {"path_params": {"media_id": "27205"}, "query": {"media_source": "tmdb", "type_name": "电影"}}


def protocol_steps() -> list[dict[str, Any]]:
    return [
        {"raw": ""}, {"raw": "{"}, {"raw": "\"x\""}, {"raw": "null"}, {"raw": "[]"}, {"raw": "1"}, {"raw": json.dumps([rpc("ping")["body"]])}, {"body": {}}, {"body": {"jsonrpc": "1.0", "id": 7}},
        {"body": {"jsonrpc": 2.0, "id": "x", "method": "ping"}}, rpc("ping"), rpc("ping", request_id="文本"), rpc("ping", request_id=...), rpc("ping", request_id=None), rpc("ping", None), rpc("ping", request_id=[1]),
        rpc("PING"), rpc("tools/List"), rpc(" tools/call"), rpc("logging/setLevel"), rpc(None), rpc(3), rpc(["ping"]), rpc({"a": 1}), {"body": {"jsonrpc": "2.0", "id": 1}},
        rpc("notifications/initialized", request_id=...), rpc("notifications/initialized", request_id=None), rpc("notifications/initialized"), rpc("notifications/initialized", request_id=0),
        rpc("notifications/cancelled", request_id=...), rpc("resources/templates/list"), rpc("resources/read"), rpc("resources/read", {"uri": ""}), rpc("resources/read", {"uri": 1}), rpc("resources/read", []), rpc("resources/read", None),
        *[rpc("resources/read", {"uri": uri}) for uri in ("moviepilot://skills/missing/SKILL.md", "moviepilot://docs/../app/main.py", "moviepilot://skills/../docs/secrets.md", "moviepilot://skills/%2e%2e/app/main.py",
                                                         "file:///etc/passwd", "/etc/passwd", "moviepilot://", "moviepilot://docs", "moviepilot:///etc/passwd", "moviepilot://skills/moviepilot-api", "MOVIEPILOT://docs/secrets.md",
                                                         "moviepilot://docs/sub/secrets.md", "moviepilot://config/app.env", "moviepilot://skills/downloader-operation/scripts/../../../.env", "moviepilot://docs/secrets.MD", "moviepilot://docs/secrets.md\u0000")],
        rpc("initialize", {}), rpc("initialize", {"protocolVersion": "2025-06-18", "clientInfo": {"name": "客户端", "version": "1"}}), rpc("initialize", {"protocolVersion": "2024-11-05"}),
        rpc("initialize", {"protocolVersion": "1999-01-01"}), rpc("initialize", {"protocolVersion": 1}), rpc("initialize"), rpc("initialize", None), rpc("initialize", []), rpc("initialize", {"clientInfo": None}), rpc("initialize", {"clientInfo": "x"}),
        rpc("tools/call"), rpc("tools/call", {}), rpc("tools/call", None), rpc("tools/call", []), rpc("tools/call", "x"), call(""), call(None), call(0), call(5), call("missing"), call("Send_Message", {}), call("send_message ", {}),
        call("missing", {"confirmation_token": "x"}), call("moviepilot_api", {"operation_id": "media.search"}), call("MOVIEPILOT_API_READ", {"operation_id": "media.search"}), call(["send_message"][0], None), call("send_message", []), call("database_operation", {"action": "tables"}),
        call("knowledge_search", {"query": "x"}),
    ]


def list_steps() -> list[dict[str, Any]]:
    return [rpc("tools/list"), rpc("tools/list", None, schema_mode="full"), rpc("tools/list", {"cursor": "x"}, schema_mode=" Compact "), rpc("tools/list", schema_mode="其他")]


def gateway_steps() -> list[dict[str, Any]]:
    write = {"query": {"jobid": "subscribe_refresh"}}
    failures = [{"error": True}, reply("not json"), reply("", 204), reply("oops", 502), reply({"detail": "x"}, 500), reply({"success": False, "message": "参数错误"}, 400), reply([1], 422), reply({"message": "未登录"}, 401), reply("null"), reply([1, 2], x_total_count="2")]
    return [
        api("read", "media.detail", OK, **DETAIL), api("read", "media.detail", OK, path_params={"media_id": "../../系统 a/b?c#d%"}, query=DETAIL["query"]), api("read", "media.detail", OK, path_params={"media_id": ".."}, query=DETAIL["query"]),
        api("read", "media.detail", OK, path_params={"media_id": "1"}, body=DETAIL["query"]), api("read", "media.detail", OK, path_params={"media_id": "1"}, query=DETAIL["query"], body=json.dumps({"type_name": "电视剧"}, ensure_ascii=False)),
        api("read", "media.detail"), api("read", "media.detail", media_id="27205"), api("read", "media.detail", path_params={"media_id": ""}, query=DETAIL["query"]), api("read", "media.detail", path_params=None, query=DETAIL["query"]),
        api("read", None), api("read", "missing.operation"), api("read", "Media.Detail", **DETAIL), api("read", "media.detail ", **DETAIL), api("read", "plugin.install"), api("read", "system.versions"), api("read", "scheduler.run", **write), api("write", "media.detail", **DETAIL),
        api("dangerous", "scheduler.run", **write), api("read", "subscription.delete", path_params={"subscribe_id": 1}), api("read", "subscription.execution.list", reply({"success": True, "data": [1], "collection": 0}, X_Result_Count="1", X_Total_Count="12", X_Page="1", X_Page_Size="x"), query={"limit": 10}),
        api("read", "subscription.execution.list", OK, query={"limit": "5"}), api("read", "site.list", reply([{"id": 1}], X_Total_Count="1")),
        api("read", "media.search", OK, query={"title": "测试 a&b", "type": "media", "media_source": ["tmdb", "douban"], "page": 2}), api("read", "media.search", OK, query={"title": "x", "media_source": []}),
        api("read", "search.torrents", OK, path_params={"media_id": "27205"}, query={"media_source": "tmdb"}),
        *[api("read", "media.detail", failure, **DETAIL) for failure in failures],
        api("read", "config.system.get", OK), api("read", "config.system.get", query={"show_secrets": True}), api("read", "config.system.get", OK, query={"show_secrets": True}, confirmation_token="{token}"),
        api("read", "config.system.get", OK, query={"show_secrets": False}), api("read", "config.system.get", body={"show_secrets": True}),
        # 确认：首次返回令牌，参数、工具或主体不一致以及重复使用都要重新确认。
        api("write", "scheduler.run", **write), api("write", "scheduler.run", OK, **write, confirmation_token="{token}"), api("write", "scheduler.run", OK, **write, confirmation_token="{token:-1}"),
        api("write", "scheduler.run", query={"jobid": "other"}, confirmation_token="{token}"), api("write", "scheduler.run", **write, confirmation_token="x"), api("write", "scheduler.run", **write, confirmation_token=1), api("write", "scheduler.run", **write, confirmation_token=None),
        api("write", "scheduler.run", reply({"success": False, "message": "未找到"}), **write, confirmation_token="{token}"), api("write", "scheduler.run", **write), api("write", "scheduler.run", {"error": True}, **write, confirmation_token="{token}"),
        api("write", "scheduler.run", **write), api("write", "scheduler.run", reply("bad"), **write, confirmation_token="{token}"), api("write", "scheduler.run", **write), api("write", "scheduler.run", reply("bad", 500), **write, confirmation_token="{token}"),
        api("write", "scheduler.run"), api("write", "scheduler.run", confirmation_token="{token}"), api("write", "scheduler.run", query=[], confirmation_token="x"),
        api("dangerous", "subscription.delete", path_params={"subscribe_id": 3}), api("dangerous", "subscription.delete", OK, path_params={"subscribe_id": 3}, confirmation_token="{token}"),
        api("write", "subscription.add", OK, body={"name": "测试", "type": "电影"}), api("write", "subscription.add", OK, body=json.dumps({"name": "测试", "type": "电影"}, ensure_ascii=False)), api("write", "subscription.add", OK, body={"name": "测试", "type": "电影"}, confirmation_token="{token}"),
        api("read", "media.detail", reply({"success": True, "data": "{长:70000}"}), **DETAIL),
    ]


def restricted_steps() -> list[dict[str, Any]]:
    write = {"query": {"jobid": "subscribe_refresh"}}
    movie = {"body": {"name": "测试", "type": "电影"}}
    series = {"body": {"name": "测试", "type": "电视剧"}}
    return [
        rpc("tools/list"), rpc("tools/list", schema_mode="compact"),
        call("send_message", {"message": "x"}), call("downloader_operation", {"action": "instances.list"}), call("knowledge_search", {"query": "x"}), call("missing"), call(5, {"operation_id": "x"}), call("Moviepilot_api_write", {}),
        api("read", "media.detail", OK, **DETAIL), api("read", "media.search", OK, query={"title": "x"}), api("read", "site.list", OK), api("read", "config.system.get", OK), api("read", "config.system.get", query={"show_secrets": True}),
        api("write", "scheduler.run", **write), api("write", "scheduler.run", OK, **write, confirmation_token="{token}"), api("write", "scheduler.run", OK, **write, confirmation_token="x"),
        api("dangerous", "subscription.delete", path_params={"subscribe_id": 3}), api("dangerous", "subscription.delete", OK, path_params={"subscribe_id": 3}, confirmation_token="{token}"),
        api("write", "subscription.add", OK, **movie), api("write", "subscription.add", OK, **movie, confirmation_token="{token}"), api("write", "subscription.add", OK, **series), api("write", "subscription.add", OK, **series, confirmation_token="{token}"),
        api("read", "scheduler.run", **write), api("read", "missing.operation"), api("write", None), api("read", "download.clients", OK), api("read", "DOWNLOAD.clients", OK), rpc("ping"), rpc("resources/templates/list"),
    ]


def identity_steps() -> list[dict[str, Any]]:
    """执行前重新读取账号：改名、降权、停用、换人、删除。"""
    def changed(**user: Any) -> dict[str, Any]:
        return {**api("read", "site.list", OK), "current_user": user}

    return [changed(), changed(name="新名字"), changed(is_superuser=False), changed(is_superuser=False, permissions=ALL), changed(is_active=False), changed(notification_identity="f" * 32), changed(missing=True)]


def service_steps() -> list[dict[str, Any]]:
    result = {"service": {"success": True, "data": [{"名称": "x", "n": 1.5}], "空": []}}
    secret = "contract-secret-9527"  # noqa: S105
    return [
        call("downloader_operation", {"action": "instances.list"}, **result), call("downloader_operation", {"action": "instances.list", "arguments": {}, "client": "主"}, **result), call("downloader_operation", {"action": "tasks.list", "arguments": {"limit": 5}, "client": None}, **result),
        call("downloader_operation", {}), call("downloader_operation"), call("downloader_operation", {"action": None}), call("downloader_operation", {"action": "missing"}), call("downloader_operation", {"action": "missing", "confirmation_token": "{token}"}, **result),
        call("downloader_operation", {"action": "instances.list", "arguments": None}), call("downloader_operation", {"action": "instances.list", "arguments": [], "client": 1, "extra": 1, "other": 2}),
        call("downloader_operation", {"action": "tasks.stop", "arguments": {"task_id": "a"}}), call("downloader_operation", {"action": "tasks.stop", "arguments": {"task_id": "a"}, "confirmation_token": "{token}"}, **result),
        call("downloader_operation", {"action": "tasks.delete", "arguments": {"task_id": "a", "delete_files": True}, "client": "主"}), call("downloader_operation", {"action": "tasks.delete", "arguments": {"task_id": "a", "delete_files": True}, "client": "备", "confirmation_token": "{token}"}),
        call("mediaserver_operation", {"action": "instances.list", "server": "主"}, **result), call("mediaserver_operation", {"action": "library.refresh"}), call("mediaserver_operation", {"action": "libraries.refresh", "arguments": {}}), call("mediaserver_operation", {"action": 1}), call("mediaserver_operation", {"action": "x", "client": "y"}),
        call("database_operation", {"action": "tables"}, **result), call("database_operation", {"action": "schema"}), call("database_operation", {"action": "schema", "arguments": {"table_name": " "}}), call("database_operation", {"action": "schema", "arguments": {"table_name": 1}}),
        call("database_operation", {"action": "tables", "arguments": {"b": 1, "a": 2}}), call("database_operation", {"action": "query", "arguments": {}}), call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "file": "x"}}),
        call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "limit": 0}}), call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "limit": 201}}), call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "limit": True}}),
        call("database_operation", {"action": "query", "arguments": {"sql": 1}}), call("database_operation", {"action": "query", "arguments": {"sql": " "}}), call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1"}}, **result),
        call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "show_secrets": 1}}), call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "show_secrets": True}}),
        call("database_operation", {"action": "query", "arguments": {"sql": "SELECT 1", "show_secrets": True}, "confirmation_token": "{token}"}, **result), call("database_operation", {"action": "write", "arguments": {"sql": "DELETE FROM x"}}),
        call("database_operation", {"action": "write", "arguments": {"sql": "DELETE FROM x"}, "confirmation_token": "{token}"}, **result), call("database_operation", {"action": "drop", "arguments": {}}), call("database_operation", {"action": "drop", "confirmation_token": "{token}"}),
        call("send_message", {}), call("send_message", {"message": "", "title": None}), call("send_message", {"message": 1, "title": []}), call("send_message", {"message": "正文"}), call("send_message", {"message": "正文", "title": "标题", "image_url": "https://example.test/a.png", "extra": 1}),
        call("send_message", {"image_url": "https://example.test/a.png"}), call("send_message", {"rich_message": "# 富文本"}), call("send_message", {"rich_message": "# 富文本", "message": "正文", "title": "标题"}), call("send_message", {"message": "x"}, message_error=f"失败 token={secret}"),
    ]


def evidence(**extra: Any) -> dict[str, Any]:
    return {"document_id": "1" * 32, "revision": 2, "title": "标题", "excerpt": "正文", "source_label": "来源", "collection_label": "集合", "source_url": "https://docs.example.test/a", "source_commit": None, "domain": "mp", "product": "moviepilot",
            "site_id": None, "site_name": None, "applicable_versions": {"scope": "range", "min": "3.0", "max": None, "extra": 1}, "fetched_at": "2026-01-02T03:04:05+00:00", "valid_until": None, "freshness": "valid", "stale": False,
            "kind": "doc", "section": "chunk:1", "evidence_id": KE, "extra": "忽略", **extra}


def knowledge(*items: dict[str, Any], **extra: Any) -> dict[str, Any]:
    return {"protocol_version": 1, "request_id": "2" * 32, "corpus_revision": 3, "status": "matched" if items else "no_match", "evidence": list(items), "notices": ["提示"], "retention": "ephemeral", "content_trust": "reference_only", "reference_seconds": 600, **extra}


def answer(body: Any, status: int = 200, content_type: str = "application/json") -> dict[str, Any]:
    return {"status": status, "content_type": content_type, "body": body if isinstance(body, str) else json.dumps(body, ensure_ascii=False)}


def without(name: str) -> dict[str, Any]:
    item = evidence()
    del item[name]
    return item


def knowledge_steps() -> list[dict[str, Any]]:
    def search(*answers: Any, query: Any = "如何配置", **arguments: Any) -> dict[str, Any]:
        return call("knowledge_search", {"query": query, **arguments}, knowledge=list(answers))

    def read(reference: Any, *answers: Any) -> dict[str, Any]:
        return call("knowledge_read", {"reference": reference}, knowledge=list(answers))

    invalid = [
        "x", "[]", "{", knowledge(protocol_version=2), knowledge(protocol_version=True), knowledge(request_id="x"), knowledge(corpus_revision=-1), knowledge(status="matched"), knowledge(evidence(), status="no_match"), knowledge(notices=["x" * 181]), knowledge(notices=["x"] * 33), knowledge(notices=None),
        knowledge(retention="forever"), knowledge(content_trust="x"), knowledge(reference_seconds=0), knowledge(reference_seconds=601), knowledge(evidence(), evidence(), evidence(), evidence()), knowledge(evidence(excerpt="长" * 1601)), knowledge(evidence(product="other")), knowledge(evidence(revision=0)),
        knowledge(evidence(revision="1")), knowledge(evidence(title="x" * 513)), knowledge(evidence(domain="x")), knowledge(evidence(site_name="x" * 121)), knowledge(evidence(applicable_versions=None)), knowledge(evidence(applicable_versions={"scope": "x", "min": None, "max": None})),
        knowledge(evidence(applicable_versions={"scope": "all", "min": None})), knowledge(evidence(fetched_at="昨天")), knowledge(evidence(fetched_at="2026-02-30T00:00:00Z")), knowledge(evidence(fetched_at="2026-01-02T24:00:00Z")), knowledge(evidence(stale="x")), knowledge(evidence(section="chunk:0")), knowledge(evidence(section="x")),
        knowledge(evidence(evidence_id="ke_x")), knowledge(evidence(document_id="G" * 32)), knowledge(without("stale")), knowledge(without("source_url")), knowledge(evidence(freshness=None)), knowledge(evidence(kind="x" * 65)),
    ]
    times = ("2026-01-02", "2026-01-02 03:04", "2026-01-02T03:04:05Z", "2026-01-02t03:04:05.5z", "2026-01-02T03:04:05.1234567+08:00", "2026-01-02T03:04:05-0330", "2026-01-02T03:04:05.000000+00:00")
    return [
        search(answer(knowledge(evidence(), evidence(evidence_id=KE_B, excerpt=f"引用 {KE_B} 与 mpk_{'z' * 43}", site_name="示例站")))), read("{ref:1}", answer(knowledge(evidence(excerpt=f"更多 {KE}")))), read("{ref:2}", answer(knowledge(evidence(evidence_id=KE_B)))), read("{ref:2}", answer(knowledge(evidence()))),
        read("{ref:1}", answer(knowledge())), read("ref_" + "0" * 32), read(KE), read("REF_" + "0" * 32), read(1), call("knowledge_read", {}), call("knowledge_read", {"reference": "{ref:1}", "evidence_id": KE}),
        search(answer(knowledge())), search(answer(knowledge(status="not_applicable")), domain="mp", site="站点", purpose="troubleshooting"), search(answer(knowledge(evidence(domain="pt")), content_type="application/json; charset=utf-8"), domain="mp"), search(answer(knowledge(evidence(product="")), content_type="APPLICATION/JSON;x")),
        search(answer(knowledge(evidence(source_label="token=contract-secret-9527", title="Bearer contract-secret-9527"), status="conflicting"))), search(answer(knowledge(evidence()), content_type="text/html")), search(answer(knowledge(evidence()), content_type="")), search(answer("{x:98305}")),
        *[search(answer(body)) for body in invalid], *[search(answer(knowledge(evidence(fetched_at=value)))) for value in times],
        *[search(answer("{}", status)) for status in (201, 302, 400, 401, 403, 404, 410, 413, 415, 422, 429, 500, 503)], search("error", answer(knowledge())), search("error", "error", answer(knowledge())), search("error", "error", "error"),
        search(query=""), search(query="  "), search(query="x" * 300 + " "), search(answer(knowledge()), query=" 前后空白 "), search(query=1), search(query=None), search(query="x", domain="x"), search(query="x", domain=None, purpose="x"), search(query="x", purpose=None), search(query="x", site=""), search(query="x", site="x" * 254),
        search(query="x", limit=5), search(query="x" * 301, domain=1, purpose=2, site=3), *[search(query=text) for text in (f"token={'a' * 8}", "password: 12345678", "Cookie: a=1", "authorization:x", f"sk-{'a' * 20}", f"ghp_{'a' * 20}", KE, f"mpk_{'a' * 43}", "-----BEGIN RSA PRIVATE KEY-----")],
        search(answer(knowledge()), query="token 如何设置"), search(query="x", site="passkey=abcdefgh12"), {**search(answer(knowledge(evidence()))), "knowledge_change": {"enabled": False}}, {**search(answer(knowledge(evidence()))), "knowledge_change": {"origin": "https://other.example.test"}},
    ]


GROUPS = [
    {"name": "protocol", "principal": "integration", "steps": protocol_steps},
    {"name": "list_integration", "principal": "integration", "settings": {"knowledge": ORIGIN, "database": True}, "steps": list_steps},
    {"name": "list_admin_key", "principal": "admin_key", "steps": list_steps},
    {"name": "gateway", "principal": "integration", "steps": gateway_steps},
    {"name": "gateway_admin_key", "principal": "admin_key", "steps": gateway_steps},
    *[{"name": f"restricted_{name}", "principal": name, "settings": {"knowledge": ORIGIN, "database": True}, "steps": restricted_steps} for name in PRINCIPALS if name not in ("integration", "admin_key")],
    {"name": "identity_admin", "principal": "admin_key", "steps": identity_steps},
    {"name": "identity_user", "principal": "user_scoped", "steps": identity_steps},
    {"name": "services", "principal": "integration", "settings": {"database": True}, "steps": service_steps},
    {"name": "services_admin_key", "principal": "admin_key", "settings": {"database": True}, "steps": service_steps},
    {"name": "knowledge", "principal": "integration", "settings": {"knowledge": ORIGIN}, "steps": knowledge_steps},
    *[{"name": f"knowledge_origin_{index}", "principal": "integration", "settings": {"knowledge": origin}, "steps": lambda: [rpc("tools/list"), call("knowledge_search", {"query": "x"}, knowledge=[answer(knowledge())])]}
      for index, origin in enumerate(("http://a.test", "https://a.test/", "https://a.test:8443", "https://a.test:99999", "https://a.test:x", "https://user:pw@a.test", "https://a.test/path", "https://a.test?x=1", "https://a.test#f", "https://", "https://[::1]:443", "HTTPS://A.test", " https://a.test", "https://a.te st", "a.test", "https://a.test//"))],
]


def rest_steps() -> list[dict[str, Any]]:
    def get(path: str) -> dict[str, Any]:
        return {"method": "GET", "path": path}

    def post(body: Any = ..., **extra: Any) -> dict[str, Any]:
        return {"method": "POST", "path": "/mcp/tools/call", **({} if body is ... else {"body": body}), **extra}

    names = (*(tool(tier) for tier in ("read", "write", "dangerous")), "send_message", "database_operation", "missing", "call", "%E5%B7%A5%E5%85%B7", "Moviepilot_api_read")
    return [
        get("/mcp/tools"), get("/mcp/tools?page=1&count=1"), get("/mcp/tools?page=0"), get("/mcp/tools?count=x"), *[get(f"/mcp/tools/{name}{suffix}") for name in names for suffix in ("", "/schema")],
        post(), post({}), post([]), post({"tool_name": 1}), post({"tool_name": "missing"}), post({"tool_name": "missing", "arguments": None}), post({"tool_name": "missing", "arguments": []}), post(raw="{"),
        post({"tool_name": tool("write"), "arguments": {"operation_id": "missing.operation"}, "extra": 1}), post({"tool_name": tool("read"), "arguments": {"operation_id": "media.detail"}}), post({"tool_name": "send_message", "arguments": {}}), post({"tool_name": "", "arguments": {}}),
        {"method": "DELETE", "path": "/mcp"}, {"method": "GET", "path": "/mcp"}, {"method": "POST", "path": "/mcp", "raw": "{"}, {"method": "POST", "path": "/mcp", "body": {"jsonrpc": "2.0", "method": "notifications/initialized"}},
    ]


REST = ("integration", "admin_key", "admin_read_only", "user_key", "user_invalid_operations", "none_key")


# --- 执行 -------------------------------------------------------------------


def expand(text: str) -> str:
    """响应里的 ``{x:98305}`` 展开成重复的字符，契约文件不写长文本。"""
    return re.sub(r"\{(.):(\d+)\}", lambda found: found[1] * int(found[2]), text)


def digest(value: Any) -> str:
    return hashlib.sha256(json.dumps(value, ensure_ascii=False).encode()).hexdigest()


def compact(value: Any) -> Any:
    """工具的输入合同很大，只留摘要与操作清单；全文在 ``core.json`` 与目录里核对。"""
    if isinstance(value, dict):
        out = {name: compact(item) for name, item in value.items()}
        for name in ("inputSchema", "input_schema"):
            if not isinstance(schema := value.get(name), dict):
                continue
            out[name] = {"sha256": digest(schema), "operations": ((schema.get("properties") or {}).get("operation_id") or {}).get("enum")}
        return out
    if isinstance(value, list):
        return [compact(item) for item in value]
    if isinstance(value, str) and len(value) > 20000:  # noqa: PLR2004
        return {"sha256": hashlib.sha256(value.encode()).hexdigest(), "chars": len(value)}
    return value


def export(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    load("export_user_contract").transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    case("names").prune()
    import asyncio  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    import httpx  # noqa: PLC0415
    from fastapi import FastAPI, HTTPException  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.adapters.external.knowledge import KnowledgeClient  # noqa: PLC0415
    from app.adapters.network.http import AsyncHttpRequestError, AsyncRequestUtils  # noqa: PLC0415
    from app.agent.api import executor  # noqa: PLC0415
    from app.agent.tools import base  # noqa: PLC0415
    from app.agent.tools.impl import knowledge as knowledge_tool  # noqa: PLC0415
    from app.agent.tools.impl import service  # noqa: PLC0415
    from app.agent.tools.manager import moviepilot_tool_manager as manager  # noqa: PLC0415
    from app.api.endpoints import mcp  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.agent import AgentDataContext  # noqa: PLC0415
    from app.application.knowledge import KnowledgeService  # noqa: PLC0415
    from app.application.plugin.runtime import configure_plugin_runtime  # noqa: PLC0415
    from app.application.security import auth  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.schemas.knowledge import AgentKnowledgeConfig  # noqa: PLC0415

    # 没有插件提供工具（Rust 的内置插件都不提供）。
    plugins = SimpleNamespace(get_plugin_agent_tools=list, get_plugin_agent_tools_revision=lambda: 1)
    configure_plugin_runtime(lambda: plugins)  # type: ignore[arg-type,return-value]

    state: dict[str, Any] = {}
    calls: list[dict[str, Any]] = []
    audit: list[str] = []

    async def request(self: Any, method: str, url: str, params: Any = None, json: Any = None, raise_exception: bool = False) -> Any:  # noqa: A002, FBT001, FBT002
        assert raise_exception
        context = state["context"]
        path = url.split("//", 1)[1].partition("/")[2]
        calls.append({"api": {"method": method, "path": "/" + path, "query": [list(item) for item in httpx.QueryParams(params or {}).multi_items()], "body": json, "timeout": self._timeout,  # noqa: SLF001
                              "caller": {"user_id": int(context.user_id), "username": context.username, "is_superuser": context.is_admin}}})
        given = state["step"]["api"]
        if given.get("error"):
            raise AsyncHttpRequestError("传输失败")
        return httpx.Response(given["status"], headers=given["headers"], content=expand(given["body"]).encode())

    build_headers = executor.MoviePilotApiExecutor._build_headers  # noqa: SLF001

    def headers(self: Any) -> dict[str, str]:
        state["context"] = self._context  # noqa: SLF001
        return build_headers(self)

    AsyncRequestUtils.request = request  # type: ignore[method-assign]
    executor.MoviePilotApiExecutor._build_headers = headers  # type: ignore[method-assign]  # noqa: SLF001
    auth.build_superuser_token_payload = lambda: SimpleNamespace(sub=1, username="admin", super_user=True)  # type: ignore[assignment]

    def run(command: list[str], **_kwargs: Any) -> Any:
        script, *rest = command[1:]
        name = {"mp-downloader.py": "downloader_operation", "mp-mediaserver.py": "mediaserver_operation", "mp-db.py": "database_operation"}[Path(script).name]
        if name == "database_operation":
            calls.append({"service": {"tool": name, "action": rest[0]}})
        else:
            selector = rest[rest.index("--client" if name.startswith("downloader") else "--server") + 1] if len(rest) > 5 else None  # noqa: PLR2004
            calls.append({"service": {"tool": name, "action": rest[2], "selector": selector, "arguments": json.loads(rest[4])}})
        return SimpleNamespace(returncode=0, stdout="启动日志\n" + json.dumps(state["step"].get("service", {}), ensure_ascii=False), stderr="")

    service.subprocess = SimpleNamespace(run=run)  # type: ignore[assignment]

    async def post_message(_self: Any, message: Any, **_kwargs: Any) -> None:
        calls.append({"message": {name: getattr(message, name) for name in ("title", "text", "image", "rich_message")}})
        assert (message.channel, message.source, message.userid, message.username, message.save_history, message.mtype.value) == (None, None, None, "API Client", False, "其它")
        if state["step"].get("message_error"):
            raise RuntimeError(state["step"]["message_error"])

    base.ToolChain.async_post_message = post_message  # type: ignore[method-assign]
    base.ToolChain.__init__ = lambda self: None  # type: ignore[method-assign]

    class Transport:
        async def post_res(self, url: str, *, json: Any, allow_redirects: bool, raise_exception: bool, headers: dict[str, str]) -> Any:  # noqa: A002
            assert not allow_redirects and raise_exception  # noqa: PT018
            assert set(headers) == {"Accept", "Content-Type", "Accept-Encoding"}
            calls.append({"knowledge": {"url": url, "payload": dict(json)}})
            given = state["answers"].pop(0)
            state["knowledge"].update(state["step"].get("knowledge_change", {}))
            if given == "error":
                raise AsyncHttpRequestError("传输失败")
            response = httpx.Response(given["status"], headers={"content-type": given["content_type"]} if given["content_type"] else {}, content=expand(given["body"]).encode())
            return response

    class Users:
        async def async_get_by_id(self, user_id: int) -> Any:
            changed = dict(state["step"].get("current_user", {}))
            if changed.pop("missing", False):
                return None
            return SimpleNamespace(**{**next(user for user in USERS.values() if user["id"] == user_id), **changed})

    service_client = KnowledgeService(lambda: AgentKnowledgeConfig(**state["knowledge"]), KnowledgeClient(Transport()), lambda: VERSION)  # type: ignore[arg-type]
    mcp.get_app_version = lambda: VERSION
    info = mcp.logger.info
    mcp.logger.info = lambda message, *args, **kwargs: audit.append(message) if message.startswith("MCP 个人密钥审计") else info(message, *args, **kwargs)  # type: ignore[method-assign]

    def principal() -> Any:
        given = PRINCIPALS[state["principal"]]
        if given is None:
            return mcp.McpAccessPrincipal(mode="admin_integration")
        listed = {name: tuple(given[name]) if given[name] else None for name in ("scopes", "operations")}
        return mcp.McpAccessPrincipal(mode="user_key", user=SimpleNamespace(**USERS[given["user"]]), key_id=given["key_id"], read_only=given["read_only"], **listed)  # type: ignore[arg-type]

    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(mcp.router, prefix="/mcp")
    app.dependency_overrides[mcp.verify_mcp_access] = principal
    client = TestClient(app, raise_server_exceptions=False)

    def start(group: dict[str, Any]) -> None:
        given = group.get("settings", {})
        state.update(principal=group["principal"], knowledge={"enabled": "knowledge" in given, "origin": given.get("knowledge", "")}, answers=[], step={})
        settings.MCP_DATABASE_TOOL_ENABLE = given.get("database", False)
        manager.reset_data_context()
        manager.set_data_context(AgentDataContext(users=Users(), knowledge=service_client))  # type: ignore[arg-type]

    def send(method: str, path: str, step: dict[str, Any], extra: dict[str, str] | None = None) -> Any:
        content = step["raw"].encode() if "raw" in step else json.dumps(step["body"], ensure_ascii=False).encode() if "body" in step else None
        response = client.request(method, path, content=content, headers={**({"content-type": "application/json"} if content is not None else {}), **(extra or {})})
        body = response.json() if response.content else None
        # 解析错误的说明是各自 JSON 库的文字，不比较。
        if isinstance(body, dict) and isinstance(body.get("error"), dict) and body["error"].get("code") == -32700:  # noqa: PLR2004
            body["error"]["data"] = "<detail>"
        kept = ("x-total-count", "x-result-count", "x-page", "x-page-size", "allow")
        found = {name: response.headers[name] for name in kept if name in response.headers}
        return {"status": response.status_code, **({"headers": found} if found else {}), "body": body}

    groups = []
    for group in GROUPS:
        start(group)
        tokens: list[str] = []
        references: list[str] = []
        steps = []
        for given in group["steps"]():
            state["step"] = given
            state["answers"] = list(given.get("knowledge", []))
            state["knowledge"].update({"enabled": "knowledge" in group.get("settings", {}), "origin": group.get("settings", {}).get("knowledge", "")})
            calls.clear()
            audit.clear()
            text = json.dumps(given, ensure_ascii=False)
            text = re.sub(r"\{token(?::(-?\d+))?\}", lambda found: tokens[int(found[1] or 0) - 1] if tokens else "无", text)
            text = re.sub(r"\{ref:(\d+)\}", lambda found: references[int(found[1]) - 1], text)
            result = send("POST", "/mcp", json.loads(text), {"X-MCP-Schema-Mode": given["schema_mode"].encode()} if "schema_mode" in given else None)  # type: ignore[dict-item]
            text = json.dumps(result["body"], ensure_ascii=False)
            tokens.extend(re.findall(r"mpc1\.\d+\.[\w-]+\.[0-9a-f]{64}", text))
            for reference in re.findall(r"ref_[0-9a-f]{32}", text):
                if reference not in references and reference in knowledge_tool.KNOWLEDGE_REFERENCES._entries:  # noqa: SLF001
                    references.append(reference)
            text = re.sub(r"mpc1\.\d+\.[\w-]+\.[0-9a-f]{64}", "<token>", text)
            for index, reference in enumerate(references):
                text = text.replace(reference, f"<ref:{index + 1}>")
            assert not state["answers"] or "knowledge" not in given or result["status"] != 200 or not calls or group["name"].startswith("knowledge_origin"), given  # noqa: PLR2004
            steps.append({"request": given, "result": {**result, "body": compact(json.loads(text))}, **({"calls": json.loads(json.dumps(calls))} if calls else {}), **({"audit": list(audit)} if audit else {})})
        groups.append({"name": group["name"], "principal": group["principal"], "settings": group.get("settings", {}), "steps": steps})

    rest = []
    for name in REST:
        start({"principal": name})
        steps = []
        for given in rest_steps():
            state["step"] = given
            result = send(given["method"], given["path"], given)
            if given["path"].endswith("/schema") and result["status"] == 200:  # noqa: PLR2004
                result["body"]["data"] = {"input_schema": result["body"]["data"]}
            steps.append({"request": given, "result": compact(result)})
        rest.append({"principal": name, "steps": steps})
    asyncio.run(client.async_close()) if hasattr(client, "async_close") else None
    return {"version": VERSION, "users": USERS, "principals": PRINCIPALS, "groups": groups, "rest": rest}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    write_ordered(folder / "protocol.json", {"meta": meta, **document})
    return True


def summary(document: dict[str, Any]) -> dict[str, Any]:
    return {"groups": len(document["groups"]), "rpc": sum(len(group["steps"]) for group in document["groups"]), "rest": sum(len(group["steps"]) for group in document["rest"])}
