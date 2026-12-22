#!/usr/bin/env python3
"""
从 Python 版导出接口文档与请求校验契约（工单 #96）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_api_docs_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/api_docs

输出：

- ``pages.json``：四个文档路由在开关打开、关闭、来回切换与特殊项目名下的状态码、响应头与正文。
- ``document.json``：开关打开时 ``/api/v1/openapi.json`` 的完整内容，保持 Python 输出的键顺序（Swagger UI 与 ReDoc 按它排列
  接口和字段）。内容与 ``contracts/openapi/openapi.json`` 去掉隐藏接口后相同，导出时核对。
- ``requests.json``：全部接口在没有凭据、凭据无效时的响应，以及按接口描述逐个字段构造的无效路径参数、查询参数与请求体所得的
  校验结果。端点函数换成替身，只运行 FastAPI 的依赖与校验；通过校验的样例只记名称。
- ``schema.json``：请求体模型 ``MediaInfo`` 与 ``TransferRegistrationAudit`` 的 pydantic 校验结构（同
  ``config_write/schema.json``，Rust 在运行时按它校验）。

应用由真实的 ``create_app()`` 与 ``init_routers()`` 创建，不运行生命周期，不需要数据库，不访问外网。
"""

from __future__ import annotations

import argparse
import hashlib
import importlib
import json
import re
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from urllib.parse import quote, urlencode

GENERATOR = "scripts/export_api_docs_contract.py"
ROOT = Path(__file__).resolve().parent.parent
DOC_PATHS = ("/api/v1/openapi.json", "/docs", "/docs/oauth2-redirect", "/redoc")
REACHED = 299
INVALID = {"authorization": "Bearer invalid", "x-api-key": "invalid", "cookie": "MoviePilot=invalid"}
# 不随请求变化、与实现无关的响应头
IGNORED_HEADERS = {"date", "server", "x-request-id", "x-correlation-id"}


def _reply(response: Any) -> dict[str, Any]:
    headers = {key: value for key, value in sorted(response.headers.items()) if key not in IGNORED_HEADERS}
    return {"status": response.status_code, "headers": headers, "body": response.text}


# ---------------------------------------------------------------------------
# 文档路由
# ---------------------------------------------------------------------------
def export_pages() -> list[dict[str, Any]]:
    """每个场景用一个新应用，按次序切换开关并请求。"""
    from app.factory import create_app  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    everything = [["GET", path] for path in DOC_PATHS]
    scenarios: list[dict[str, Any]] = [
        {"name": "默认关闭", "steps": [{"requests": everything}]},
        {"name": "打开", "steps": [{"enabled": True, "requests": everything}]},
        {"name": "切换后立即生效", "steps": [
            {"enabled": True, "requests": everything}, {"enabled": False, "requests": everything}, {"enabled": True, "requests": everything}]},
        {"name": "查询参数与凭据不影响结果", "steps": [
            {"enabled": True, "requests": [["GET", f"{path}?token=x&page=abc"] for path in DOC_PATHS]},
            {"enabled": False, "requests": [["GET", f"{path}?token=x&page=abc"] for path in DOC_PATHS]}]},
        {"name": "方法不符与结尾斜杠", "steps": [
            {"enabled": enabled, "requests": [[method, path] for path in DOC_PATHS for method in ("POST", "DELETE")]
             + [["GET", f"{path}/"] for path in DOC_PATHS]} for enabled in (False, True)]},
        {"name": "项目名", "title": "媒体库 2", "steps": [{"enabled": True, "requests": everything}]},
        # Python 不转义；Rust 版转义后输出，记录在此供对照。
        {"name": "项目名含标记", "title": "</title><script>alert(1)</script>&\"'", "steps": [{"enabled": True, "requests": everything}]},
    ]
    original = settings.PROJECT_NAME
    for scenario in scenarios:
        settings.PROJECT_NAME = scenario.setdefault("title", original)
        settings.API_DOCS_ENABLE = False
        client = TestClient(create_app(), follow_redirects=False)
        for step in scenario["steps"]:
            settings.API_DOCS_ENABLE = step.setdefault("enabled", False)
            replies = []
            for method, path in step.pop("requests"):
                reply = _reply(client.request(method, path))
                if path.startswith(DOC_PATHS[0]) and reply["status"] == 200:
                    # 应用没有挂载业务路由，正文只有外壳；完整内容在 document.json。
                    document = json.loads(reply.pop("body"))
                    reply["info"] = document["info"]
                    reply["openapi"] = document["openapi"]
                    del reply["headers"]["content-length"]
                replies.append({"method": method, "path": path, **reply})
            step["exchanges"] = replies
    settings.PROJECT_NAME = original
    settings.API_DOCS_ENABLE = False
    return scenarios


def export_document(snapshot: Any, application: Any) -> dict[str, Any]:
    """完整文档；与已提交的快照核对内容。"""
    from app.runtime.config import settings  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    settings.API_DOCS_ENABLE = True
    text = TestClient(application).get(DOC_PATHS[0]).text
    settings.API_DOCS_ENABLE = False
    document = json.loads(text)
    if json.dumps(document, ensure_ascii=False, separators=(",", ":")) != text:
        raise RuntimeError("文档的 JSON 格式与预期不同")
    recorded = json.loads((ROOT / "contracts/openapi/openapi.json").read_text(encoding="utf-8"))
    recorded.pop(snapshot.EXPORT_METADATA_KEY)
    for path, operations in list(recorded["paths"].items()):
        for method in [name for name, operation in operations.items() if operation.get(snapshot.HIDDEN_OPERATION_KEY)]:
            del operations[method]
        if not operations:
            del recorded["paths"][path]
    if recorded != document:
        raise RuntimeError("文档与 contracts/openapi/openapi.json 不符，先更新快照")
    return document


# ---------------------------------------------------------------------------
# 请求校验
# ---------------------------------------------------------------------------
class Probes:
    """按接口描述构造一个有效样例，再逐处改坏。"""

    def __init__(self, document: dict[str, Any]) -> None:
        self.schemas = document["components"]["schemas"]

    def resolve(self, schema: dict[str, Any]) -> dict[str, Any]:
        while "$ref" in schema:
            # JSON-RPC 请求体的定义写在自己的 ``$defs`` 里，端点自行解析，不经 FastAPI 校验。
            schema = self.schemas.get(schema["$ref"].rsplit("/", 1)[1], {})
        if len(schema.get("allOf") or []) == 1:
            return self.resolve(schema["allOf"][0])
        return schema

    def branches(self, schema: dict[str, Any]) -> list[dict[str, Any]]:
        schema = self.resolve(schema)
        options = schema.get("anyOf") or schema.get("oneOf")
        if not options:
            return [schema]
        found = [branch for option in options for branch in self.branches(option)]
        return [branch for branch in found if branch.get("type") != "null"] or found

    def sample(self, schema: dict[str, Any], depth: int = 0) -> Any:
        schema = self.branches(schema)[0]
        if "const" in schema:
            return schema["const"]
        if schema.get("enum"):
            return schema["enum"][0]
        kind = schema.get("type")
        if kind == "string":
            if schema.get("format") == "date-time":
                return "2026-01-01T00:00:00Z"
            if schema.get("examples"):
                return schema["examples"][0]
            return "x" * max(1, schema.get("minLength", 1))
        if kind in ("integer", "number"):
            return max(1, schema.get("minimum", 1))
        if kind == "boolean":
            return False
        if kind == "array":
            return [self.sample(schema["items"], depth + 1)] if schema.get("minItems") else []
        if kind == "object" and depth < 6:
            return {name: self.sample(schema["properties"][name], depth + 1) for name in schema.get("required") or []}
        return {}

    def broken(self, schema: dict[str, Any], depth: int = 0) -> list[tuple[str, Any]]:
        """违反约束的取值；没有约束的字段返回空。"""
        branches = self.branches(schema)
        if any(not branch.get("type") and "enum" not in branch and "const" not in branch for branch in branches):
            return []
        kinds = {branch.get("type", "enum") for branch in branches}
        cases: list[tuple[str, Any]] = []
        if len(branches) > 1:
            if not kinds & {"object"}:
                cases.append(("类型", {"__bad__": 1}))
            return cases
        branch = branches[0]
        kind = branch.get("type")
        if "enum" in branch or "const" in branch:
            return [("取值", "__bad__")]
        if kind == "string":
            cases.append(("类型", 1))
            if 0 < branch.get("maxLength", 0) <= 4096:
                cases.append(("过长", "x" * (branch["maxLength"] + 1)))
            if branch.get("minLength"):
                cases.append(("过短", ""))
            if branch.get("pattern"):
                cases.append(("格式", "\u0001"))
            if branch.get("format") == "date-time":
                cases.append(("时间", "yesterday"))
        elif kind in ("integer", "number"):
            cases.append(("类型", "abc"))
            for key, delta in (("minimum", -1), ("maximum", 1), ("exclusiveMinimum", 0), ("exclusiveMaximum", 0)):
                if key in branch:
                    cases.append((f"越界 {key}", branch[key] + delta))
        elif kind == "boolean":
            cases.append(("类型", "maybe"))
        elif kind == "array":
            cases.append(("类型", "x"))
            if branch.get("minItems"):
                cases.append(("为空", []))
            if 0 < branch.get("maxItems", 0) <= 1000:
                cases.append(("过多", [self.sample(branch["items"])] * (branch["maxItems"] + 1)))
            if depth < 3:
                cases += [(f"成员 {name}", [value]) for name, value in self.broken(branch["items"], depth + 1)]
        elif kind == "object":
            cases.append(("类型", "x"))
            valid = self.sample(branch)
            properties = branch.get("properties") or {}
            if branch.get("required"):
                cases.append(("缺少必填", {}))
            if branch.get("additionalProperties") is False:
                cases.append(("多余字段", {**valid, "__extra__": 1}))
            if depth < 3:
                for name, item in properties.items():
                    cases += [(f"{name} {label}", {**valid, name: value}) for label, value in self.broken(item, depth + 1)]
                extra = branch.get("additionalProperties")
                if isinstance(extra, dict) and not properties:
                    cases += [(f"成员 {label}", {"key": value}) for label, value in self.broken(extra, depth + 1)]
        return cases

    @staticmethod
    def text(value: Any) -> str:
        return "true" if value is True else "false" if value is False else str(value)

    def requests(self, path: str, operation: dict[str, Any]) -> list[dict[str, Any]]:
        """一个接口的全部无效请求；每次只改坏一处。"""
        parameters = [item for item in operation.get("parameters") or [] if item["in"] in ("path", "query")]
        valid = {item["name"]: self.sample(item["schema"]) for item in parameters if item.get("required")}
        body = (operation.get("requestBody") or {}).get("content") or {}
        media, content = next(iter(body.items()), (None, {}))

        def build(name: str, values: dict[str, Any], **extra: Any) -> dict[str, Any]:
            target = path
            query: list[tuple[str, str]] = []
            for item in parameters:
                if item["name"] not in values:
                    continue
                value = values[item["name"]]
                if item["in"] == "path":
                    for form in (f"{{{item['name']}}}", f"{{{item['name']}:path}}"):
                        target = target.replace(form, quote(self.text(value), safe=""))
                else:
                    query += [(item["name"], self.text(entry)) for entry in (value if isinstance(value, list) else [value])]
            return {"name": name, "path": target + (f"?{urlencode(query)}" if query else ""), **extra}

        good = {"json": self.sample(content.get("schema") or {})} if media == "application/json" else {}
        cases: list[dict[str, Any]] = []
        for item in parameters:
            place = "路径" if item["in"] == "path" else "查询"
            if item.get("required") and item["in"] == "query":
                cases.append(build(f"{place} {item['name']} 缺少", {key: value for key, value in valid.items() if key != item["name"]}, **good))
            for label, value in self.broken(item["schema"]):
                # 文本没有类型错误；列表参数只改坏成员。路径段不能为空。
                if value == "" and item["in"] == "path" or value == 1 and "integer" not in json.dumps(item["schema"]):
                    continue
                if isinstance(value, dict) or value == []:
                    continue
                cases.append(build(f"{place} {item['name']} {label}", {**valid, item["name"]: value}, **good))
        if media == "application/json":
            cases.append(build("请求体 缺少", valid))
            cases.append(build("请求体 null", valid, json=None))
            schema = content["schema"]
            for label, value in self.broken(schema):
                cases.append(build(f"请求体 {label}", valid, json=value))
        elif media:
            cases.append(build("请求体 缺少", valid, content_type=media))
        return cases


def export_requests(snapshot: Any, application: Any, document: dict[str, Any]) -> dict[str, Any]:
    """逐个接口回放：没有凭据、凭据无效、无效参数。"""
    routing = importlib.import_module("fastapi.routing")
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from app.application.configuration import RuntimeConfiguration, configure_runtime_configuration  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415
    from app.startup.composition.configuration import build_api_runtime_config  # noqa: PLC0415
    from starlette.responses import Response  # noqa: PLC0415

    # CookieCloud 的开关检查读运行时配置快照；其余配置端口这里用不到。
    unused: Any = None
    configure_runtime_configuration(RuntimeConfiguration(api=lambda: build_api_runtime_config(settings), scheduler=unused, chain=unused))

    async def reached(**_: Any) -> Any:
        return Response(status_code=REACHED)

    routing.run_endpoint_function = reached
    guards: set[Any] = set()
    others: set[Any] = set()
    routes = snapshot.iter_api_routes(application)
    for route in routes:
        pending = [route.dependant]
        while pending:
            for dependant in pending.pop().dependencies:
                pending.append(dependant)
                call = dependant.call
                if getattr(call, "__module__", "").startswith("app."):
                    access = snapshot._GUARD_NAME_RE.match(call.__name__) or call.__module__.endswith("security.access")  # noqa: SLF001
                    (guards if access else others).add(call)
    generators = [route.path for route in routes if routing._is_async_gen_callable(route.dependant.call) or routing._is_gen_callable(route.dependant.call)]  # noqa: SLF001
    if generators:
        raise RuntimeError(f"端点是生成器，替身不起作用：{generators}")
    client = TestClient(application, raise_server_exceptions=False, follow_redirects=False)
    probes = Probes(document)
    operations = [
        (method.upper(), path, operation)
        for path, methods in document["paths"].items() for method, operation in methods.items()
    ]
    application.dependency_overrides = {call: lambda: None for call in others}
    entries: dict[str, dict[str, Any]] = {}

    def record(response: Any) -> dict[str, Any] | None:
        if response.status_code == REACHED:
            return None
        body = response.json()
        if response.status_code == 500:
            # 只有插件静态文件的权限检查依赖插件运行时，由插件工单补上。
            if "/plugin/file/" not in str(response.request.url):
                raise RuntimeError(f"未预期的 500：{response.request.url}")
            return {"status": 500, "unavailable": "插件运行时没有装配"}
        if response.status_code == 422 and list(body) == ["success", "message", "data"] and body["message"] == "请求参数不正确":
            return {"status": 422, "issues": [[item["location"], item["message"], item["error_type"]] for item in body["data"]]}
        reply = {"status": response.status_code, "body": body}
        if "www-authenticate" in response.headers:
            reply["www_authenticate"] = response.headers["www-authenticate"]
        return reply

    for method, path, _ in operations:
        sample = re.sub(r"\{[^}]*\}", "1", path)
        entries[f"{method} {path}"] = {
            "anonymous": record(client.request(method, sample)),
            "invalid": record(client.request(method, f"{sample}?token=invalid&apikey=invalid", headers=INVALID)),
        }
    application.dependency_overrides |= {call: lambda: SimpleNamespace(id=1, name="admin", is_superuser=True) for call in guards}
    accepted: dict[str, list[str]] = {}
    total = 0
    for method, path, operation in operations:
        kept = []
        for case in probes.requests(path, operation):
            kwargs: dict[str, Any] = {}
            if "json" in case:
                kwargs = {"content": json.dumps(case["json"], ensure_ascii=False).encode(), "headers": {"content-type": "application/json"}}
            elif "content_type" in case:
                kwargs = {"headers": {"content-type": case["content_type"]}}
            reply = record(client.request(method, case["path"], **kwargs))
            if reply is None:
                accepted.setdefault(f"{method} {path}", []).append(case["name"])
            else:
                kept.append({**case, **reply})
        entries[f"{method} {path}"]["cases"] = kept
        total += len(kept)
    return {"entries": entries, "accepted": accepted, "total": total}


def export_schema() -> dict[str, Any]:
    """字段多、层次深的请求体模型的校验结构。"""
    from app.schemas import context, history  # noqa: PLC0415
    from pydantic import TypeAdapter  # noqa: PLC0415

    sys.path.insert(0, str(ROOT / "scripts"))
    user = importlib.import_module("export_user_contract")
    models = (context.MediaInfo, history.TransferRegistrationAudit)
    return {model.__name__: user.config_write.convert(user._open_json(TypeAdapter(model).core_schema)) for model in models}  # noqa: SLF001


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python-repo", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    sys.path.insert(0, str(args.python_repo.resolve()))
    environment = importlib.import_module("scripts.rewrite.environment")
    snapshot = importlib.import_module("scripts.rewrite.openapi_snapshot")
    environment.prepare_isolated_runtime()
    git = environment.git_revision()
    meta = {
        "generator": GENERATOR,
        "git": git,
        "packages": {name: version for name, version in environment.package_versions().items() if name in ("fastapi", "pydantic", "starlette")},
    }
    with environment.offline_guard() as attempts:
        pages = export_pages()
        application = snapshot.build_application()
        document = export_document(snapshot, application)
        requests = export_requests(snapshot, application, document)
        schema = export_schema()
    if attempts:
        raise RuntimeError(f"导出时出现外网访问：{attempts}")
    digest = hashlib.sha256(json.dumps(document, ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
    operations = sum(len(item) for item in document["paths"].values())
    args.output_dir.mkdir(parents=True, exist_ok=True)

    def write(name: str, payload: dict[str, Any], indent: int | None = 1) -> None:
        separators = (",", ": ") if indent else (",", ":")
        text = json.dumps(payload, ensure_ascii=False, indent=indent, separators=separators) + "\n"
        (args.output_dir / f"{name}.json").write_text(text, encoding="utf-8")
        print(f"{name}.json: {len(text.encode())} 字节")

    write("pages", {"meta": {**meta, "scenarios": len(pages)}, "scenarios": pages})
    write("document", {"meta": {**meta, "operations": operations, "sha256": digest}, "document": document})
    write("requests", {"meta": {**meta, "operations": operations, "cases": requests["total"]},
                       "accepted": requests["accepted"], "operations": requests["entries"]})
    write("schema", {"meta": {**meta, "requests": len(schema)}, "requests": schema}, indent=None)
    print(f"接口 {operations} 个，无效请求 {requests['total']} 条")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
