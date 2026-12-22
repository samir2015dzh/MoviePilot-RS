"""操作目录与工具目录：编译进 Rust 程序的数据（``catalog.json``、``api_schema.json``）。

``api_schema.json`` 的 ``schema`` 原样取自 Python 仓由业务 OpenAPI 生成的 ``api_mcp_schema.json``；其余取自策略登记表、工具类与服务动作合同。
Rust 按 ``crates/mp-mcp/src/catalog.rs`` 的名单去掉或隐藏操作，名单本身由测试核对。
"""

import json
from pathlib import Path
from typing import Any

from mcp_export import load, write_ordered

NEEDS_DATABASE = False
SERVICES = {"downloader_operation": "skills/downloader-operation/scripts/mp-downloader.py",
            "mediaserver_operation": "skills/mediaserver-operation/scripts/mp-mediaserver.py",
            "database_operation": "skills/database-operation/scripts/mp-db.py"}


def export(payload: dict[str, Any]) -> dict[str, Any]:
    load("export_user_contract").transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from app.agent.policy.api import API_OPERATION_ROUTES, API_OPERATION_SPECS, api_operation_tier  # noqa: PLC0415
    from app.agent.tools.impl import api, knowledge, send_message, service  # noqa: PLC0415
    from app.agent.tools.manager import MoviePilotToolsManager  # noqa: PLC0415

    root = Path(payload["python_repo"])
    operations = []
    for spec in API_OPERATION_SPECS:
        route = API_OPERATION_ROUTES[spec.operation_id]
        operations.append({"operation_id": spec.operation_id, "method": route.method, "path": route.path, "tier": api_operation_tier(spec).value,
                           "effect": spec.effect.value, "recovery": spec.recovery.value, "confirmation": spec.confirmation.value,
                           "required_role": spec.required_role.value, "result_sensitivity": spec.result_sensitivity.value,
                           "identity_scope": spec.identity_scope.value})

    def definition(tool_class: Any) -> dict[str, Any]:
        fields = tool_class.model_fields
        entry = {"name": fields["name"].default, "description": fields["description"].default,
                 "require_admin": bool(fields["require_admin"].default) if "require_admin" in fields else False}
        # 三个网关按级别从 api_schema.json 裁剪，不重复导出。
        if not issubclass(tool_class, api.MoviePilotApiTool):
            tool = tool_class(session_id="contract", user_id="contract")
            build = getattr(tool, "get_mcp_input_schema", None)
            entry["input_schema"] = build() if callable(build) else MoviePilotToolsManager._convert_to_json_schema(tool.args_schema)  # noqa: SLF001
        return entry

    tools = [definition(cls) for cls in (api.MoviePilotApiReadTool, api.MoviePilotApiWriteTool, api.MoviePilotApiDangerousTool, send_message.SendMessageTool,
                                         service.DownloaderOperationTool, service.MediaServerOperationTool, service.DatabaseOperationTool,
                                         knowledge.KnowledgeSearchTool, knowledge.KnowledgeReadTool)]
    actions = {name: [spec.to_dict(action) for action, spec in service._load_action_contracts(str(root / script)).items()]  # noqa: SLF001
               for name, script in SERVICES.items()}
    schema = json.loads((root / "app/agent/policy/resources/api_mcp_schema.json").read_text(encoding="utf-8"))
    return {"operations": operations, "tools": tools, "actions": actions, "api_schema": schema}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    write_ordered(folder / "api_schema.json", {"meta": meta, "schema": document.pop("api_schema")})
    write_ordered(folder / "catalog.json", {"meta": meta, **document})
    return True


def summary(document: dict[str, Any]) -> dict[str, Any]:
    return {"operations": len(document["operations"]), "tools": len(document["tools"]),
            "actions": sum(len(actions) for actions in document["actions"].values())}
