"""
浏览器进程树清理（Linux ``/proc``）：主进程消失（连接断开）时，由工作进程自己收掉浏览器。

正常情况由 Rust 主进程清理（``src/proctree.rs``，规则相同）；这里只处理主进程已经不在的情形。

Playwright 让 Chromium 自成会话，渲染进程还会改写自己的环境区，单靠进程组、父子关系或环境标记都可能漏。
所以同时用三种归属：环境里的归属标记、已知进程的后代、已知进程所在会话的其他成员。
"""

from __future__ import annotations

import os
import signal
import time
from typing import NamedTuple

#: 归属标记的环境变量；主进程为每个工作进程设置唯一值，浏览器进程继承。
OWNER_ENV = "MOVIEPILOT_BROWSER_OWNER"


class _Process(NamedTuple):
    parent: int
    session: int
    marked: bool


def _snapshot(owner: str) -> dict[int, _Process]:
    """
    读取当前全部存活进程；读取期间退出的进程跳过，僵尸进程视为已退出。
    """
    marker = f"{OWNER_ENV}={owner}".encode()
    found: dict[int, _Process] = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/stat", "rb") as stream:
                # 进程名可能含空格和括号，从最后一个右括号之后取字段：状态、父进程、进程组、会话。
                fields = stream.read().rpartition(b")")[2].split()
        except OSError:
            continue
        if len(fields) < 4 or fields[0] in (b"Z", b"X"):
            continue
        try:
            with open(f"/proc/{name}/environ", "rb") as stream:
                marked = marker in stream.read().split(b"\0")
        except OSError:
            marked = False
        found[int(name)] = _Process(int(fields[1]), int(fields[3]), marked)
    return found


def owned_processes(owner: str, exclude: int, sessions: set[int] | None = None) -> set[int]:
    """
    归属于 ``owner`` 的存活进程，不含 ``exclude``（工作进程自己）。

    :param sessions: 已确认归属的会话；会话首进程先退出时，靠它找回其余成员，本次发现的会话也会加入
    """
    if not owner:
        return set()
    sessions = set() if sessions is None else sessions
    processes = _snapshot(owner)
    owned = {pid for pid, process in processes.items() if process.marked}
    while True:
        # 会话首进程不在归属内时，该会话属于启动浏览器的一方，不能连带清理。
        sessions |= {processes[pid].session for pid in owned if processes[pid].session in owned}
        extra = {
            pid for pid, process in processes.items()
            if pid not in owned and (process.parent in owned or process.session in sessions)
        }
        if not extra:
            break
        owned |= extra
    owned.discard(exclude)
    return owned


def kill_tree(owner: str, exclude: int, timeout: float = 5.0) -> bool:
    """
    反复扫描并强杀，直到没有存活成员；超过时限仍有剩余时返回 ``False``。
    """
    deadline = time.monotonic() + timeout
    sessions: set[int] = set()
    while True:
        remaining = owned_processes(owner, exclude, sessions)
        if not remaining:
            return True
        for pid in remaining:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.02)
