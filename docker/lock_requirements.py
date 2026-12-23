#!/usr/bin/env python3
"""
由 Python 版仓库的 uv.lock 生成镜像里辅助进程环境的 requirements.txt（带哈希，只含 CPython 3.14 在 amd64、arm64 上的 wheel）。

用法：python3 docker/lock_requirements.py <uv.lock 路径> > docker/requirements.txt

只取站点资源包与浏览器仿真直接需要的包及其依赖，版本与 Python 版镜像相同：

- requests、pycryptodome、cryptography、ruamel.yaml：闭源资源包导入（docs/sitebridge-calls.md）；
- cloakbrowser、pyvirtualdisplay、lxml：浏览器工作进程导入。
"""

import re
import sys
import tomllib
from pathlib import Path

WANTED = ("requests", "pycryptodome", "cryptography", "ruamel-yaml", "cloakbrowser", "pyvirtualdisplay", "lxml")
#: 认识的依赖标记及其在 CPython 上是否成立；遇到没见过的会报错停下，由人判断。
KNOWN_MARKERS = {
    None: True,
    "platform_python_implementation != 'PyPy'": True,
    "implementation_name != 'PyPy'": True,
}


def _supports(filename: str) -> bool:
    """
    wheel 能否用于 CPython 3.14（非自由线程）的 glibc Linux，限 amd64 与 arm64。
    """
    python, abi, platform = filename.removesuffix(".whl").split("-")[-3:]
    if platform == "any":
        return "py3" in python.split(".")
    if not re.search(r"manylinux\w*_(x86_64|aarch64)", platform):
        return False
    if abi == "abi3":
        return any(int(tag[3:]) <= 14 for tag in python.split(".") if re.fullmatch(r"cp3\d+", tag))
    return "cp314" in python.split(".") and abi == "cp314" or abi == "none" and "py3" in python.split(".")


def main() -> None:
    """
    从直接需要的包出发收集依赖并输出。
    """
    lock = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    # 自由线程版用的预发布版本不取。
    packages = {
        item["name"]: item
        for item in lock["package"]
        if item.get("wheels") and not re.search(r"\d(a|b|rc)\d", item["version"])
    }
    chosen: set[str] = set()
    pending = list(WANTED)
    while pending:
        name = pending.pop()
        if name in chosen:
            continue
        chosen.add(name)
        for dependency in packages[name].get("dependencies", ()):
            if KNOWN_MARKERS[dependency.get("marker")]:
                pending.append(dependency["name"])
    print("# 由 docker/lock_requirements.py 从 Python 版的 uv.lock 生成，不要手改。")
    for name in sorted(chosen):
        package = packages[name]
        files = [(item["url"].rsplit("/", 1)[1], item["hash"]) for item in package["wheels"]]
        hashes = sorted(digest for filename, digest in files if _supports(filename))
        if not hashes:
            raise SystemExit(f"{name} {package['version']} 没有可用的 wheel")
        print(" \\\n".join([f"{name}=={package['version']}", *(f"    --hash={digest}" for digest in hashes)]))


if __name__ == "__main__":
    main()
