"""
校验 contracts/ 下的契约基准：JSON 可解析、元数据来源一致且不是脏工作区、结构基线文件齐全。

只用标准库，CI 的 contracts 任务直接用系统 python3 运行。
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "contracts"


def _meta(document: dict) -> dict:
    """取出导出元数据：openapi.json 在 x-moviepilot-export，其余在 meta。"""
    return document.get("x-moviepilot-export") or document.get("meta") or {}


def main() -> int:
    errors: list[str] = []
    shas: set[str] = set()
    files = sorted(ROOT.rglob("*.json"))
    if not files:
        errors.append("contracts/ 下没有 JSON 文件")
    for path in files:
        name = path.relative_to(ROOT.parent)
        try:
            document = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            errors.append(f"{name}: 无法解析：{exc}")
            continue
        git = _meta(document).get("git") or {}
        if not git.get("sha"):
            errors.append(f"{name}: 缺少来源 git sha")
        else:
            shas.add(git["sha"])
        if git.get("dirty") is not False:
            errors.append(f"{name}: 来源工作区不干净或未记录 dirty")
    if len(shas) > 1:
        errors.append(f"JSON 产物来自不同提交：{sorted(shas)}")

    revision_file = ROOT / "schema" / "baseline.revision"
    baseline_file = ROOT / "schema" / "baseline.sql"
    if not revision_file.is_file() or not baseline_file.is_file():
        errors.append("缺少 contracts/schema/baseline.sql 或 baseline.revision")
    else:
        revision = revision_file.read_text(encoding="utf-8").strip()
        if not re.fullmatch(r"[0-9a-f]{12}", revision):
            errors.append(f"baseline.revision 不是 Alembic revision：{revision!r}")
        if "CREATE TABLE public.alembic_version" not in baseline_file.read_text(encoding="utf-8"):
            errors.append("baseline.sql 缺少 alembic_version 表")

    for error in errors:
        print(f"::error::{error}")
    if errors:
        return 1
    print(f"契约基准检查通过：{len(files)} 个 JSON，来源提交 {next(iter(shas))[:7]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
