"""从 Rust 源码读取去掉与隐藏的操作名单，并在 Python 侧裁掉同样的操作，使两边对着同一份目录比较。"""

import re
from pathlib import Path
from typing import Any

CATALOG = Path(__file__).resolve().parents[2] / "crates/mp-mcp/src/catalog.rs"


def excluded() -> set[str]:
    source = CATALOG.read_text(encoding="utf-8")
    names: set[str] = set()
    for constant in ("REMOVED", "HIDDEN_UNTIL_PLUGINS"):
        block = re.search(rf"pub const {constant}: \[&str; \d+\] = \[(.*?)\];", source, re.DOTALL)
        assert block, constant
        names.update(re.findall(r'"([\w.]+)"', block.group(1)))
    return names


def _references(node: Any, found: set[str]) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "$ref" and isinstance(value, str):
                found.add(value.removeprefix("#/$defs/"))
            else:
                _references(value, found)
    elif isinstance(node, list):
        for value in node:
            _references(value, found)


def prune() -> list[str]:
    """裁剪目录与输入合同；返回保留的操作标识。"""
    from app.agent.policy import api as policy  # noqa: PLC0415
    from app.agent.tools.impl import api  # noqa: PLC0415

    names = excluded()
    assert names <= set(policy.API_OPERATION_BY_ID)
    for name in names:
        del policy.API_OPERATION_BY_ID[name]
        del policy.API_OPERATION_ROUTES[name]
    schema = api._load_api_mcp_input_schema()  # noqa: SLF001
    schema["oneOf"] = [branch for branch in schema["oneOf"] if branch["properties"]["operation_id"]["const"] not in names]
    used: set[str] = set()
    pending: set[str] = set()
    _references(schema["oneOf"], pending)
    while pending:
        name = pending.pop()
        if name not in used:
            used.add(name)
            _references(schema["$defs"][name], pending)
    schema["$defs"] = {name: value for name, value in schema["$defs"].items() if name in used}
    description = "危险网关的说明不再提插件"
    field = api.MoviePilotApiDangerousTool.model_fields["description"]
    assert "、安装或替换插件等" in field.default, description
    field.default = field.default.replace("、安装或替换插件等", "等")
    api.MoviePilotApiDangerousTool.model_rebuild(force=True)
    return list(policy.API_OPERATION_BY_ID)
