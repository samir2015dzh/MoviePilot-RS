#!/usr/bin/env python3
"""从 Python 仓的 skills/ 与 docs/ 生成随程序提供的 MCP 只读资源。

改动只有三类：不带脚本；按 `mcp_cases/resource_edits.py` 逐条删改不适用的内容；
从操作清单里去掉目录中没有开放的操作。重新运行得到逐字节相同的文件。
"""

import argparse
import re
from pathlib import Path

from mcp_cases import names
from mcp_cases.resource_edits import DOCS, EDITS


def _operations(text: str, excluded: set[str]) -> str:
    """去掉没有开放的操作：分类文件里的整节，以及 frontmatter 里的名字。"""
    blocks = re.split(r"(?m)^(?=#{2,3} )", text)
    text = "".join(block for block in blocks if not ((found := re.match(r"### `([\w.]+)`", block)) and found.group(1) in excluded))
    listing = re.search(r"(?m)^allowed-api-operations: >-\n((?:  .+\n)+)", text)
    if listing:
        kept = [name for name in listing.group(1).split() if name not in excluded]
        lines, line = [], " "
        for name in kept:
            if len(line) + len(name) + 1 > 100:
                lines.append(line)
                line = " "
            line += f" {name}"
        text = text.replace(listing.group(1), "\n".join([*lines, line]) + "\n")
    return text


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python-repo", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    options = parser.parse_args()
    source, output = options.python_repo.resolve(), options.output_dir.resolve()
    excluded = names.excluded()
    paths = [path.relative_to(source) for path in sorted((source / "skills").rglob("*.md"))]
    paths += [Path("docs") / f"{name}.md" for name in DOCS]
    pending = dict(EDITS)
    written = set()
    for relative in paths:
        text = (source / relative).read_text(encoding="utf-8")
        for index, edit in enumerate(pending.pop(relative.as_posix(), [])):
            try:
                text = edit(text)
            except (AssertionError, ValueError) as error:
                raise SystemExit(f"{relative} 第 {index + 1} 条改动对不上：{error}") from error
        text = _operations(text, excluded)
        text = re.sub(r"\n{3,}", "\n\n", text).rstrip("\n") + "\n"
        target = output / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
        written.add(target)
    if pending:
        raise SystemExit(f"改动清单里有不存在的文件：{sorted(pending)}")
    extra = {path for path in output.rglob("*") if path.is_file()} - written
    if extra:
        raise SystemExit(f"输出目录里有不是本脚本生成的文件：{sorted(map(str, extra))}")
    print(f"生成 {len(written)} 个资源")


if __name__ == "__main__":
    main()
