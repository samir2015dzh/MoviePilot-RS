"""只读资源：用 Python 的列出与读取规则对着随程序提供的 Skill 与文档（``crates/mp-mcp/resources``）运行。

资源内容由 ``scripts/export_mcp_resources.py`` 生成；这里只比较条目、顺序、说明、类型、大小、内容摘要，以及哪些 URI 被拒绝。
"""

import hashlib
from pathlib import Path
from typing import Any

from mcp_export import load

NEEDS_DATABASE = False
ROOT = Path(__file__).resolve().parents[2] / "crates/mp-mcp/resources"
SKILL = "skills/moviepilot-api/SKILL.md"
URIS = [
    f"moviepilot://{SKILL}", "moviepilot://skills/moviepilot-api/api/media.md", "moviepilot://docs/mcp-api.md",
    "moviepilot://skills//moviepilot-api/SKILL.md", "moviepilot://skills/./moviepilot-api/./SKILL.md", f"moviepilot://{SKILL}/", "moviepilot://docs//mcp-api.md",
    f"moviepilot:///{SKILL}", f"moviepilot:////{SKILL}", f"MOVIEPILOT://{SKILL}", f"MoviePilot://{SKILL}", f"file://{SKILL}", SKILL, "", "moviepilot://", "moviepilot:",
    "moviepilot://skills", "moviepilot://skills/", "moviepilot://docs", "moviepilot://docs/", "moviepilot://skills/moviepilot-api", "moviepilot://skills/moviepilot-api/api",
    "moviepilot://skills/moviepilot-api/../moviepilot-api/SKILL.md", "moviepilot://skills/../docs/mcp-api.md", "moviepilot://docs/../skills/moviepilot-api/SKILL.md",
    "moviepilot://docs/../../Cargo.toml", "moviepilot://skills/../../../../etc/passwd", "moviepilot://docs//etc/passwd", "moviepilot://../resources/docs/mcp-api.md",
    "moviepilot://skills/%2e%2e/docs/mcp-api.md", "moviepilot://docs/%6dcp-api.md", "moviepilot://docs/mcp-api%2emd", "moviepilot://docs%2Fmcp-api.md", "moviepilot://skills/moviepilot-api%2FSKILL.md",
    "moviepilot://skills\\moviepilot-api\\SKILL.md", "moviepilot://docs\\mcp-api.md", "moviepilot://SKILLS/moviepilot-api/SKILL.md", "moviepilot://skills/moviepilot-api/skill.md",
    "moviepilot://docs/MCP-API.md", "moviepilot://docs/mcp-api.MD", "moviepilot://docs/mcp-api", "moviepilot://docs/sub/mcp-api.md", "moviepilot://docs/.hidden.md", "moviepilot://skills/.git/config.md",
    f"moviepilot://{SKILL}?x=1", f"moviepilot://{SKILL}#top", f" moviepilot://{SKILL}", f"moviepilot://{SKILL} ", f"moviepilot://{SKILL}\n", "moviepilot://app/main.py", "moviepilot://config/app.env",
    "moviepilot://skills/downloader-operation/scripts/mp-downloader.py", "moviepilot://skills/database-operation/scripts/mp-db.py", "moviepilot://docs/development-setup.md", "moviepilot://docs/secrets.md",
]


def export(payload: dict[str, Any]) -> dict[str, Any]:
    load("export_user_contract").transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    from app.agent import resources  # noqa: PLC0415

    resources._root_path = lambda: ROOT  # noqa: SLF001
    listed = [resource.to_mcp() for resource in resources.list_resources()]
    reads = []
    for uri in [*(item["uri"] for item in listed), *URIS]:
        try:
            content = resources.read_resource(uri)
        except resources.ResourceNotFoundError as error:
            reads.append({"uri": uri, "error": str(error)})
            continue
        digest = hashlib.sha256(content.pop("text").encode()).hexdigest()
        reads.append({"uri": uri, "content": content, "sha256": digest})
    return {"resources": listed, "reads": reads}


def summary(document: dict[str, Any]) -> dict[str, Any]:
    return {"resources": len(document["resources"]), "reads": len(document["reads"])}
