"""与传输无关的规则：权限矩阵、参数合同、分级与紧凑合同、确认令牌、脱敏、结果状态与截断。"""

import hashlib
import json
import random
from pathlib import Path
from typing import Any

from mcp_export import case, load, write_ordered

NEEDS_DATABASE = False
REFERENCE = "ke_" + "A" * 43
CONTRACTS = ("media.detail", "subscription.add", "download.add", "config.system.update", "scheduler.run")


def digest(value: Any) -> str:
    return hashlib.sha256(json.dumps(value, ensure_ascii=False).encode()).hexdigest()


# --- 权限 -------------------------------------------------------------------


def permission_sets() -> dict[str, Any]:
    categories = ("discovery", "search", "subscribe", "manage")
    features = ("search.resource", "subscribe.movie", "subscribe.tv", "manage.downloading", "manage.history", "manage.filemanager", "manage.site")
    sets: dict[str, Any] = {"null": None, "empty": {}, "all": dict.fromkeys(categories, True), "admin_flag": {"admin": True}, "truthy": dict.fromkeys(categories, 1), "features_only_false": {"search": True, "subscribe": True, "features": {"search": False, "subscribe.tv": "false"}}}
    for name in (*categories, *features):
        sets[name] = {name: True}
    for feature in features:
        category, _, _ = feature.partition(".")
        sets[f"{category} without {feature}"] = {category: True, "features": {feature: False}}
        sets[f"features {feature}"] = {"features": {feature: True}}
    return sets


def web(operations: list[str]) -> dict[str, Any]:
    from app.domain.authorization import authorize_web_operation  # noqa: PLC0415

    sets = permission_sets()
    rows = []
    targets = [(name, None) for name in (*operations, "unknown.operation", "")]
    targets += [(name, kind) for name in ("subscription.add", "subscription.update", "subscription.delete")
                for kind in ("电影", "电视剧", "movie", " TV ", "Movie", "", "合集", "tv")]
    for name, kind in targets:
        results = [authorize_web_operation(False, permissions, name, media_type=kind) for permissions in sets.values()]
        reasons = sorted({reason for allowed, reason in results if not allowed})
        assert authorize_web_operation(True, None, name, media_type=kind)[0]
        rows.append({"operation_id": name, "media_type": kind, "allowed": [key for key, result in zip(sets, results) if result[0]], "reasons": reasons})
    return {"permissions": sets, "rows": rows}


# --- 参数 -------------------------------------------------------------------


def argument_cases() -> list[dict[str, Any]]:
    def op(name: Any, **extra: Any) -> dict[str, Any]:
        return {"operation_id": name, **extra}

    detail = {"media_source": "tmdb", "type_name": "电影"}
    cases = [
        {}, op(None), op(1), op("missing.operation"), op("plugin.install", path_params={"plugin_id": "x"}), op("MEDIA.DETAIL"),
        op("media.detail"), op("media.detail", path_params={"media_id": "27205"}, query=detail), op("media.detail", path_params={"media_id": 27205}, query=detail),
        op("media.detail", path_params={"media_id": ""}, query=detail), op("media.detail", path_params=None, query=detail), op("media.detail", path_params=[], query=detail),
        op("media.detail", path_params="x"), op("media.detail", path_params={"media_id": "1", "extra": 1}, query=detail), op("media.detail", media_id="1", query=detail),
        op("media.detail", media_id="1", type_name="电影", zeta=1, alpha=2), op("media.detail", **{"https://example.test/?token=secret": 1}),
        op("media.detail", **{f"field_{index}": index for index in range(12)}), op("media.detail", path_params={"media_id": "1"}, query={**detail, "type_name": "动漫"}),
        op("media.detail", path_params={"media_id": "1"}, body=detail), op("media.detail", path_params={"media_id": "1"}, body=json.dumps(detail)),
        op("media.detail", path_params={"media_id": "1"}, query={"media_source": "douban", "type_name": "电影"}, body={"media_source": "tmdb"}),
        op("media.detail", path_params={"media_id": "1"}, query="x", body=detail), op("media.detail", path_params={"media_id": "1"}, query=None, body=detail),
        op("media.detail", path_params={"media_id": "1"}, query=detail, body=[1]), op("media.detail", path_params={"media_id": "1"}, query=detail, body="text"),
        op("media.detail", path_params={"media_id": "1"}, query=detail, body="null"), op("media.detail", path_params={"media_id": "1"}, query=detail, body={}),
        op("subscription.execution.list"), op("subscription.execution.list", query={"limit": 10}), op("subscription.execution.list", query={"limit": "10"}),
        op("subscription.execution.list", query={"limit": True}), op("subscription.execution.list", query={"limit": 1.0}), op("subscription.execution.list", query={"limit": 1.5}),
        op("subscription.execution.list", query={"limit": "x"}), op("subscription.execution.list", query={"limit": None}), op("subscription.execution.list", query={"limit": ""}),
        op("subscription.execution.list", limit=10), op("subscription.execution.list", path_params={}), op("subscription.execution.list", path_params={"a": 1}),
        op("subscription.add", body={"name": "测试", "type": "电影"}), op("subscription.add", body={"name": "测试", "type": "电影", "year": 2026, "season": "1", "best_version": True}),
        op("subscription.add", body=json.dumps({"name": "测试", "type": "电影"}, ensure_ascii=False)), op("subscription.add", body={}), op("subscription.add"), op("subscription.add", body=None),
        op("subscription.add", body=[]), op("subscription.add", body={"name": 1}), op("subscription.add", body={"unknown_field": 1}), op("subscription.add", body={"name": "x", "a b": 1, "c": 2}),
        op("scheduler.run"), op("scheduler.run", path_params={"job_id": "x"}), op("scheduler.run", query={"jobid": "subscribe_search"}), op("scheduler.run", query={"jobid": 1}),
        op("config.system.get"), op("config.system.get", query={"show_secrets": "true"}), op("config.system.get", query={"show_secrets": 2}), op("config.system.get", query={"show_secrets": "yes"}),
        op("config.system.update", body={"settings": {}}), op("config.system.update", body={"values": {"A": 1}}), op("config.system.update", body="{\"a\":"),
        op("search.torrents", query={"keyword": "x", "sites": "1,2"}), op("search.torrents", query={"keyword": "x", "sites": [1, "2"]}),
        op("search.torrents", query={"keyword": "x", "sites": ["a"]}), op("download.add", body={"torrent_in": {}, "media_in": None}),
    ]
    return cases


def generated_cases(schema: dict[str, Any]) -> list[dict[str, Any]]:
    """按每个操作的合同生成合法与带偏差的参数，固定随机种子。"""
    source = random.Random(95)  # noqa: S311
    definitions = schema["$defs"]

    def value(node: dict[str, Any], depth: int = 0) -> Any:
        if source.random() < 0.05:
            return source.choice([None, True, 0, 1, 2.0, 2.5, "", " ", "1", "true", "x", [], [1], {}, {"a": 1}, "1.0", "1e3", "电影"])
        while "$ref" in node:
            node = {**definitions[node["$ref"].removeprefix("#/$defs/")], **{key: item for key, item in node.items() if key != "$ref"}}
        if "const" in node:
            return node["const"]
        if node.get("enum"):
            return source.choice(node["enum"])
        options = node.get("oneOf") or node.get("anyOf")
        if options:
            return value(source.choice(options), depth + 1)
        kind = node.get("type")
        if kind == "object":
            out = {}
            required = node.get("required") or []
            for name, child in (node.get("properties") or {}).items():
                if name in required and source.random() < 0.97 or source.random() < (0.35 if depth < 3 else 0.05):
                    out[name] = value(child, depth + 1)
            if source.random() < 0.04:
                out[source.choice(["extra", "额外", "a-b"])] = 1
            return out
        if kind == "array":
            return [value(node.get("items") or {}, depth + 1) for _ in range(source.randrange(3))] if depth < 6 else []
        return {"string": lambda: source.choice(["文本", "abc", "12", ""]), "integer": lambda: source.choice([0, 1, 7, "3", 200]),
                "number": lambda: source.choice([0, 1.5, "2.5", 3]), "boolean": lambda: source.choice([True, False, "true", 0]),
                "null": lambda: None}.get(kind, lambda: source.choice([1, "x", None]))()

    cases = []
    for branch in schema["oneOf"]:
        for _ in range(6):
            arguments = {}
            for name, node in branch["properties"].items():
                if name == "operation_id":
                    arguments[name] = node["const"]
                elif name in branch.get("required", []) or source.random() < 0.8:
                    arguments[name] = value(node)
            if isinstance(arguments.get("body"), (dict, list)) and source.random() < 0.15:
                arguments["body"] = json.dumps(arguments["body"], ensure_ascii=False)
            cases.append(arguments)
    return cases


def arguments(operations: list[str]) -> dict[str, Any]:
    from app.agent.api.arguments import api_input_contract, canonical_api_arguments  # noqa: PLC0415
    from app.agent.tools.impl.api import _load_api_mcp_input_schema  # noqa: PLC0415

    schema = _load_api_mcp_input_schema()

    def run(value: dict[str, Any]) -> dict[str, Any]:
        try:
            return {"result": canonical_api_arguments(value, schema)}
        except (TypeError, ValueError) as error:
            return {"error": str(error)}

    contracts = {name: api_input_contract(name, schema) for name in (*operations, "missing.operation")}
    return {"cases": [{"arguments": value, **run(value)} for value in argument_cases()],
            "generated": [{"arguments": value, **run(value)} for value in generated_cases(schema)],
            "contract_sha256": {name: digest(value) for name, value in contracts.items()},
            "contracts": {name: contracts[name] for name in (*CONTRACTS, "missing.operation")}}


# --- 合同 -------------------------------------------------------------------


def schemas() -> dict[str, Any]:
    from app.agent.policy.api import ApiTier  # noqa: PLC0415
    from app.agent.tools.impl.api import _tier_mcp_input_schema  # noqa: PLC0415
    from app.agent.tools.projection import project_tool_schema  # noqa: PLC0415

    tiers = {}
    for tier in ApiTier:
        schema = _tier_mcp_input_schema(tier)
        tiers[tier.value] = {"operations": schema["properties"]["operation_id"]["enum"], "sha256": digest(schema), "compact": project_tool_schema(schema)[0]}
    padding = "x" * 5000
    custom = [
        {"type": "object", "description": "短"}, {"description": padding, "oneOf": [1], "properties": {"oneOf": {"type": "string"}, "a": {"$ref": "#/$defs/A"}}},
        {"$defs": {"A": {"type": "string"}}, "title": padding, "properties": {"a": {"$ref": "#/$defs/A", "description": "说明"}, "b": {"$ref": "#/properties/a"},
                                                                            "c": {"items": {"anyOf": [{}], "description": "见 anyOf"}}, "d": {"$ref": "#/properties/c/items/anyOf/0"},
                                                                            "e": {"$ref": "#/%24defs/A"}, "f": {"$ref": "other.json"}, "g": {"$dynamicRef": "#/definitions/x"}}},
        {"title": padding, "type": ["object", "null"], "additionalProperties": {"allOf": [], "description": "保留"}, "prefixItems": [{"oneOf": []}, 1], "items": True,
         "patternProperties": {"^anyOf$": {"anyOf": [], "type": "integer"}}, "default": {"oneOf": 1}, "examples": [{"anyOf": 1}], "description": "oneOf 说明"},
    ]
    return {"tiers": tiers, "projection": [{"schema": schema, "result": project_tool_schema(schema)[0]} for schema in custom]}


# --- 确认令牌 ---------------------------------------------------------------


def confirmation() -> dict[str, Any]:
    from app.agent.policy import confirmation as module  # noqa: PLC0415

    secret = bytes(range(32))
    now = 1772716029.75
    rows = []
    for index, (principal, tool, values) in enumerate([
        ("admin_integration", "moviepilot_api_write", {"operation_id": "scheduler.run", "query": {"jobid": "x"}}), ("user_key:1", "send_message", {}),
        ("user_key:1", "工具", {"乙": 1, "甲": [1.0, None, True, {"b": 2, "a": "\u2028\n\"é"}], "e": 1e30, "f": -0.0}),
    ]):
        nonce = f"nonce_-{index}"
        module.secrets.token_urlsafe = lambda _size, nonce=nonce: nonce
        gate = module.ConfirmationGate(secret=secret, clock=lambda: now)
        challenge = gate.issue(principal=principal, tool_name=tool, arguments=values, reason="")
        rows.append({"principal": principal, "tool": tool, "arguments": values, "nonce": nonce, "token": challenge.token})
    return {"secret": secret.hex(), "now": now, "tokens": rows}


# --- 脱敏 -------------------------------------------------------------------

SECRET = "contract-secret-9527"  # noqa: S105


def sanitizer_values() -> list[Any]:
    nested: Any = "底"
    for _ in range(12):
        nested = {"层": nested}
    listed: Any = ["底"]
    for _ in range(12):
        listed = [listed]
    keys = ("password", "Password", "apiKey", "API_KEY", "x-api-key", "userToken", "TOKEN_COUNT", "tokenCount", "max_tokens", "secretary", "oauth", "OAuth2", "auth", "user_auth",
            "authentication", "credentials", "dbCredentials", "passkey", "sitePassKey", "cookie", "Cookies", "set-cookie", "privateKey", "private key", "pwd", "PWDHash", "ai_agent_knowledge",
            "transfer_webhook_url", "cookiecloud_key", "encrypt_key", "WECHAT_ENCRYPT_KEY", "GITHUB_TOKEN", "TelegramBotToken", "token", " token ", "authorization", "author", "keyword",
            "key", "SecretAccessKey", "access.token", "refresh-token", "screenshot_base64", "密码", "HTTPServerToken", "passwd2", "k" * 300, "")
    values: list[Any] = [{key: SECRET} for key in keys] + [{key: {"inner": SECRET, "n": [1]}} for key in ("oauth", "credentials", "settings", "user_auth", "token")]
    values += [
        nested, listed, list(range(105)), {f"k{index}": index for index in range(105)}, [[index] * 12 for index in range(99)], None, True, 1, 1.5, "", [], {},
        {"name": "API_TOKEN", "value": SECRET}, {"key": "GITHUB_TOKEN", "current_value": SECRET, "default": "", "label": "x"}, {"setting_key": "password", "value_preview": {"a": SECRET}, "other": SECRET},
        {"name": "普通", "value": SECRET}, {"field_name": "tokenCount", "value": 3}, {"config_key": 1, "value": SECRET}, {"name": "token", "Value": SECRET, "new_value": None},
        {"password": None, "token": "", "secret": 0, "cookie": False, "passkey": []}, {"type": "image", "data": "aGVsbG8=", "mime_type": "image/png"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "low"}}, {"type": "input_image", "file_id": "f-1", "width": 1, "height": "2"},
        {"type": "text", "data": "x"}, {"mime_type": "image/jpeg", "base64": "x" * 20}, {"media_type": "IMAGE/PNG", "source": {"data": "x"}, "extra": 1},
        ["密钥 token=" + SECRET, {"note": f"password: {SECRET}"}], {"text": json.dumps({"password": SECRET, "name": "x"})}, {"***": 1, "a": "***"},
    ]
    return values


def sanitizer_texts() -> list[str]:
    source = random.Random(9527)  # noqa: S311
    texts = [
        f"Bearer {SECRET}", f"bearer  {SECRET},next", "Basic dXNlcjpwYXNz", "basic dXNlcg==", "Basic dXNlcjpwYXNz=", "Basic abcde", f"Authorization: {SECRET} tail\nnext", f"x-api-key={SECRET}",
        f"Cookie: a={SECRET}; b=2\r\nHost: x", f"https://user:{SECRET}@example.test/path?x=1", f"postgresql://u:{SECRET}@h/db,https://a@b", "https://example.test/@me", f"http:\\/\\/user:{SECRET}@host",
        f"?token={SECRET}&page=2", f"passkey={SECRET}&uid=1", f"{{\"password\": \"{SECRET}\", \"a\": 1}}", f"{{'api_key': '{SECRET}'}}", f"{{\\\"token\\\":\\\"{SECRET}\\\"}}", f"token = {{\"a\": \"{SECRET}\"}}, b=1",
        f"password: {SECRET} 其余", f"密码: {SECRET}", f"token:[1,2,{SECRET}] x", f"tokenCount=3, token={SECRET}", f"sk-{'a' * 20}", "sk-short", "xsk-aaaaaaaaaaaa", "data:image/png;base64,AAAA 后", "DATA:image/svg+xml,<svg>",
        f"-----BEGIN RSA PRIVATE KEY-----\n{SECRET}\n-----END RSA PRIVATE KEY----- 后", f"-----BEGIN PRIVATE KEY-----\n{SECRET}", "长" * 20000, "{\"name\": \"token\", \"value\": \"" + "v" * 17000 + "\"}",
        "https://user:pw" + "x" * 16400 + "@host", "a" * 16380 + " Basic dXNlcg==zzzz", f"api key: {SECRET}", f"--password {SECRET}", f"--token={SECRET} --x", f"export API_TOKEN='{SECRET}'; echo", "token", "token=", "token==x",
        f"token\u3000=\u3000{SECRET}", f"token\x1f=\x1f{SECRET}", f"\"token\":{SECRET}}}", f"[token={SECRET}]", f"(password={SECRET}) ok", f"a.token={SECRET}", f"user_token : \"a\\\"{SECRET}\" x",
    ]
    pieces = ["token", "password", "apiKey", "name", "value", "cookie", "Authorization", "Bearer ", "Basic ", "dXNlcjpwYXNz", "=", ":", " ", ", ", ";", "&", "?", "\"", "'", "\\\"", "\\", "{", "}", "[", "]", "(", ")",
              "\n", "\r\n", "https://", "user:pw@", "host/", "abc", "123", "中文", "@", "/", "|", "-", "_", ".", "sk-abcdefgh", "\t", "null", "true", "\u3000", "=>", "#", "%22", "credentials", "x-api-key"]
    for _ in range(1500):
        texts.append("".join(source.choice(pieces) for _ in range(source.randrange(2, 16))))
    for _ in range(700):
        key = source.choice(["token", "password", "apiKey", "tokenCount", "x_secret", "名称", "key", "auth"])
        quote = source.choice(["\"", "'", "\\\"", "\\\\\\\"", "", "`"])
        gap = source.choice(["", " ", "  ", "\n", "\t"])
        body = source.choice([SECRET, f"a {SECRET}", f"[1,\"{SECRET}\"]", f"{{\"a\":{{\"b\":\"{SECRET}\"}}}}", f"a\\{quote}b", "", "a,b;c", f"({SECRET}", "null"])
        tail = source.choice(["", ",next=1", " next", "}", "]", "&b=2", "; c: 3", "\nline"])
        texts.append(f"{source.choice(['', 'x ', '{', '?', 'a-', '.'])}{quote}{key}{quote}{gap}{source.choice([':', '=', '=>', ' '])}{gap}{quote}{body}{quote}{tail}")
    return texts


def sanitizer() -> dict[str, Any]:
    from app.agent.policy.sanitizer import (  # noqa: PLC0415
        contains_redacted_placeholder,
        sanitize_for_host,
        summarize_error,
        summarize_input,
    )

    placeholders = ["***", " *** ", "x***", "a***b", {"a": "***"}, {"***": "x"}, ["x", ["***"]], "https://***@host", "Bearer ***", {"token": "***x"}, {"token": "abc***"}, {"token": "****"}, {"x": "<truncated>"},
                    "x<truncated>", {"password": "<redacted>"}, "token=***", None, 1, {"token": None}, {"note": "评分 ***"}, {"credentials": {"a": "***"}}]
    long = [{"a": "字" * 600}, "字" * 600, {"token": SECRET, "b": "x" * 495}, {"a": "\n\t\"引号"}, ["x"] * 150]
    return {"values": [{"value": value, "result": sanitize_for_host(value)} for value in sanitizer_values()],
            "texts": [{"text": text, "result": sanitize_for_host(text)} for text in sanitizer_texts()],
            "placeholders": [{"value": value, "result": contains_redacted_placeholder(value)} for value in placeholders],
            "summaries": [{"value": value, "max_chars": size, "result": summarize_input(value, max_chars=size)} for value in long for size in (500, 96, 5, 1)],
            "errors": [{"message": text, "result": summarize_error(ValueError(text))} for text in ("普通错误", f"token={SECRET}", f"https://u:{SECRET}@h", "长" * 600, "", "引'号\"\n")]}


# --- 结果 -------------------------------------------------------------------


def results() -> dict[str, Any]:
    from app.agent.tools.base import format_tool_result_for_agent  # noqa: PLC0415
    from app.agent.tools.result import inspect_tool_result  # noqa: PLC0415

    states = ("pending", "queued", "running", "accepted", "in_progress", "starting", "failed", "error", "cancelled", "canceled", "killed", "unknown", "interrupted", "completed", "", None, 1)
    values: list[Any] = [
        {}, [], "x", 1, None, {"success": True}, {"success": False}, {"state": False}, {"isError": True}, {"error": "x"}, {"error": ""}, {"error": "x", "data": 1}, {"error": "x", "success": True},
        {"error": "x", "message": "y", "code": 1}, {"execution_outcome": "pending"}, {"execution_outcome": "not_executed"}, {"moviepilot_execution_outcome": "replayed", "execution_outcome": "failed"},
        {"moviepilot_execution_outcome": 1, "execution_outcome": "failed"}, {"task_id": 1, "exit_code": 1}, {"task_id": 1, "exit_code": 0}, {"task_id": 1, "exit_code": 1.0}, {"task_id": 1, "exit_code": True},
        {"task_id": 0, "status": "failed"}, {"session_id": "s", "command": "x", "exit_code": 2}, {"session_id": "s", "exit_code": 2}, {"operation_id": "x", "state": "running"},
        {"operation_id": "x", "status": "completed", "state": "failed"}, [{"type": "text", "text": "{\"success\": false}"}], [{"type": "text", "text": "x"}], [{"type": "text"}, 1], [{"type": "text", "text": 1}],
        *[{"task_id": 1, "status": state} for state in states],
        *[{"action": action, "tasks": tasks} for action in ("run", "status", "list", None) for tasks in ([], [1], [{"task_id": 1, "status": "failed"}, {"task_id": 2, "status": "unknown"}], [{"status": "failed"}],
                                                                                                         [{"task_id": 1, "status": "running"}, {"task_id": 2}])],
    ]
    texts = [json.dumps(value, ensure_ascii=False) for value in values] + ["{", "普通文本", "NaN", ""]
    limits = []
    for text, size in (("短", 400), ("x" * 1000, 400), ("\n\"\\" * 400, 420), (json.dumps({"success": False, "data": "字" * 900}, ensure_ascii=False), 500), ("x" * 1000, 50), ("x" * 1000, 1000), ("🙂" * 500, 450)):
        limits.append({"text": text, "max_chars": size, "result": format_tool_result_for_agent(text, tool_name="工具", max_chars=size)})
    return {"outcomes": [{"text": text, "outcome": inspect_tool_result(text).value} for text in texts], "limits": limits}


def export(payload: dict[str, Any]) -> dict[str, Any]:
    load("export_user_contract").transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    operations = case("names").prune()
    return {"web": web(operations), "arguments": arguments(operations), "schemas": schemas(), "confirmation": confirmation(), "sanitizer": sanitizer(), "results": results()}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    write_ordered(folder / "core.json", {"meta": meta, **document})
    return True


def summary(document: dict[str, Any]) -> dict[str, Any]:
    return {"web": len(document["web"]["rows"]), "arguments": len(document["arguments"]["cases"]) + len(document["arguments"]["generated"]),
            "sanitizer": sum(len(rows) for rows in document["sanitizer"].values()), "results": sum(len(rows) for rows in document["results"].values())}
