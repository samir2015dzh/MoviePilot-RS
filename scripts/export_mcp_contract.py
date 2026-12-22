#!/usr/bin/env python3
"""
从 Python 版导出 MCP 契约（工单 #95）：个人密钥管理、操作目录与策略、协议、服务工具、资源与知识检索。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_mcp_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/mcp \\
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres [--only keys]

各部分的用例在 ``scripts/mcp_cases/<名称>.py``，每个文件提供 ``export(payload)``（在子进程里导入 Python 版真实代码
执行）；``NEEDS_DATABASE`` 为真时子进程连接一次性数据库。输出见 ``contracts/README.md``。
"""

import argparse
import importlib.util
import json
import os
import sys
from pathlib import Path
from typing import Any

SCRIPTS = Path(__file__).resolve().parent
CASES = SCRIPTS / "mcp_cases"
GENERATOR = "scripts/export_mcp_contract.py"
PARTS = ("keys_schema", "keys", "catalog", "core", "protocol", "database", "services", "resources")


def load(name: str, folder: Path = SCRIPTS) -> Any:
    """按文件加载脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    if name in sys.modules:
        return sys.modules[name]
    spec = importlib.util.spec_from_file_location(name, folder / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


def case(name: str) -> Any:
    return load(name, CASES)


def write_ordered(path: Path, content: Any) -> None:
    """保持 Python 的键顺序写出（顺序会原样发给客户端，也参与比较），不像其他契约那样排序。"""
    path.write_text(json.dumps(content, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")


def main() -> int:
    sys.modules["mcp_export"] = sys.modules[__name__]
    transfer = load("export_user_contract").transfer
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t95")
    parser.add_argument("--only", choices=PARTS, action="append")
    parser.add_argument("--child", choices=PARTS)
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)

    if args.child:
        payload = json.loads(sys.stdin.read() or "{}")
        payload.setdefault("python_repo", python_repo)
        result = case(args.child).export(payload)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0

    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    site = load("export_user_contract").site
    for name in args.only or PARTS:
        module = case(name)

        def run(url: str = "", extra: dict[str, str] | None = None, name: str = name) -> Any:
            return transfer._run_child(name, python_repo, {"db_url": url}, extra)  # noqa: SLF001

        document = site._with_database(args.pg_url, args.pg_prefix, run) if module.NEEDS_DATABASE else run()  # noqa: SLF001
        meta = transfer._meta(python_repo, {"generator": GENERATOR, **module.summary(document)})  # noqa: SLF001
        written = module.write(Path(args.output_dir), meta, document) if hasattr(module, "write") else None
        if written is None:
            transfer._write(Path(args.output_dir) / f"{name}.json", {"meta": meta, **document})  # noqa: SLF001
        print(f"{name}：{module.summary(document)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
