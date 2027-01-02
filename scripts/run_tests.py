#!/usr/bin/env python3
"""编译全部测试程序，再同时运行几个（cargo test 一次只运行一个，大部分时间花在等数据库上）。

用法：python3 scripts/run_tests.py [同时运行的个数]。参数与 `cargo test --workspace --all-targets --locked` 相同；
某个测试程序失败时继续运行其余的，最后把失败的输出列出来并返回非零。
"""

import json
import os
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

CARGO = ["cargo", "test", "--workspace", "--all-targets", "--locked", "--no-run"]
# 单个测试程序的时限：正常的都在一分钟以内
LIMIT = 600


def build() -> list[tuple[str, Path, Path]]:
    """编译并返回（名称，程序，所属 crate 的目录）。"""
    done = subprocess.run(
        [*CARGO, "--message-format=json-render-diagnostics"],
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    if done.returncode:
        sys.exit(done.returncode)
    found = []
    for line in done.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact" or not message["profile"]["test"]:
            continue
        if message.get("executable"):
            crate = Path(message["manifest_path"]).parent
            name = f"{crate.name}::{message['target']['name']}"
            found.append((name, Path(message["executable"]), crate))
    return found


def run(program: Path, crate: Path) -> tuple[int, str, float]:
    """在 crate 目录下运行一个测试程序，返回退出码、输出与用时。"""
    started = time.monotonic()
    env = {**os.environ, "CARGO_MANIFEST_DIR": str(crate)}
    try:
        done = subprocess.run(
            [program],
            cwd=crate,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            timeout=LIMIT,
            check=False,
        )
        code, output = done.returncode, done.stdout
    except subprocess.TimeoutExpired as error:
        output = (error.stdout or b"").decode(errors="replace")
        code, output = 1, f"{output}\n超过 {LIMIT} 秒没有结束"
    return code, output, time.monotonic() - started


def main() -> int:
    jobs = int(sys.argv[1]) if len(sys.argv) > 1 else os.cpu_count() or 2
    programs = build()
    if not programs:
        print("没有找到测试程序")
        return 1
    print(f"{len(programs)} 个测试程序，同时运行 {jobs} 个", flush=True)
    passed, failed = 0, []
    with ThreadPoolExecutor(jobs) as pool:
        waiting = {pool.submit(run, program, crate): name for name, program, crate in programs}
        for future in as_completed(waiting):
            name = waiting[future]
            code, output, seconds = future.result()
            passed += sum(line.endswith("... ok") for line in output.splitlines())
            print(f"{'通过' if code == 0 else '失败'} {seconds:6.1f}s {name}", flush=True)
            if code:
                failed.append((name, output))
    for name, output in failed:
        print(f"\n==== {name}\n{output}")
    print(f"\n通过 {passed} 个测试；失败的测试程序 {len(failed)} 个：{'、'.join(name for name, _ in failed) or '无'}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
