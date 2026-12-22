"""创建个人密钥与调用工具请求体的 pydantic 校验结构（同 ``config_write/schema.json``，Rust 在运行时按它校验）。"""

from typing import Any

from mcp_export import load

NEEDS_DATABASE = False


def _convert(node: Any, config_write: Any) -> dict[str, Any]:
    """在共用的转换之外保留列表的 ``max_length``，并登记本模型的字段校验函数。"""
    config_write.HOOKS.update({"_normalize_name": "mcp_key_name", "_normalize_scopes": "mcp_key_scopes"})
    shared = config_write.convert

    def convert(node: dict[str, Any], defs: dict[str, Any] | None = None) -> dict[str, Any]:
        # `JsonData` 递归引用自己，等于不限制内容。
        if "JsonData" in node.get("schema_ref", ""):
            return {"t": "any"}
        out = shared(node, defs)
        return {**out, "max_length": node["max_length"]} if node["type"] == "list" and "max_length" in node else out

    config_write.convert = convert
    try:
        return convert(node)
    finally:
        config_write.convert = shared


def export(payload: dict[str, Any]) -> dict[str, Any]:
    user = load("export_user_contract")
    user.transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from pydantic import TypeAdapter  # noqa: PLC0415

    from app.schemas.mcp import ToolCallRequest  # noqa: PLC0415
    from app.schemas.mcpkey import McpApiKeyCreateRequest  # noqa: PLC0415

    models = (McpApiKeyCreateRequest, ToolCallRequest)
    return {"requests": {model.__name__: _convert(TypeAdapter(model).core_schema, user.config_write) for model in models}}


def summary(document: dict[str, Any]) -> dict[str, Any]:
    return {"requests": len(document["requests"])}
