"""
站点资源辅助进程入口（计划 D1）：只加载上游闭源站点资源扩展，对主进程提供 JSON RPC。

用法（由 Rust ``mp-sitebridge`` 拉起，``-I`` 隔离模式）::

    python3.14 -I sitebridge_helper.py --socket /path/bridge.sock --resources /path/to/site-resources

- ``--resources`` 目录放资源包（``sites.cpython-314-<arch>-linux-gnu.so`` 与 ``user.sites.v3.bin``），
  按当前解释器的扩展后缀找 ``sites`` 模块，以 ``app.application.site.sites`` 的名字加载；
- 扩展导入的 ``app.*`` 模块由本目录下的替身包提供（见各模块文档），读配置、站点表与发 HTTP
  都回调主进程；
- 扩展在第一次被调用（通常是主进程的 ``selfcheck``）时才加载，``SitesHelper`` 为进程内单例。

主进程可调用的方法：``ping``、``selfcheck``，以及 ``SitesHelper`` 的 9 个接口 ``get_indexers``、
``get_indexer``、``get_indexsites``、``get_authsites``、``check_user``、``auth_level``、``auth_version``、
``indexer_version``、``check``。
"""

from __future__ import annotations

import argparse
import importlib
import importlib.machinery
import importlib.util
import os
import platform
import socket
import sys
import threading
from pathlib import Path
from typing import Any, Optional

HELPER_DIR = Path(__file__).resolve().parent
# -I 模式不把脚本目录放进 sys.path，替身包与 RPC 模块要显式加入。
if str(HELPER_DIR) not in sys.path:
    sys.path.insert(0, str(HELPER_DIR))

import _sitebridge_rpc as rpc  # noqa: E402

EXTENSION_MODULE = "app.application.site.sites"
#: 协议版本：主进程据此拒绝不匹配的辅助进程脚本。
PROTOCOL_VERSION = 1


class SitesRuntime:
    """
    延迟加载扩展并持有 ``SitesHelper`` 单例。
    """

    def __init__(self, resources: Path, allow_source: bool = False) -> None:
        self._resources = resources
        self._allow_source = allow_source
        self._lock = threading.Lock()
        self._helper: Optional[Any] = None
        self._module: Optional[Any] = None

    def extension_path(self) -> Path:
        """
        按解释器扩展后缀找资源目录里的 ``sites`` 扩展。
        """
        for suffix in importlib.machinery.EXTENSION_SUFFIXES:
            candidate = self._resources / f"sites{suffix}"
            if candidate.is_file():
                return candidate
        source = self._resources / "sites.py"
        if self._allow_source and source.is_file():
            return source
        raise FileNotFoundError(
            f"资源目录 {self._resources} 中没有适用于 Python {platform.python_version()} 的站点资源扩展"
        )

    def helper(self) -> Any:
        with self._lock:
            if self._helper is None:
                module = self._load()
                self._helper = module.SitesHelper()
            return self._helper

    def _load(self) -> Any:
        if self._module is not None:
            return self._module
        path = self.extension_path()
        importlib.import_module("app.application.site")
        spec = importlib.util.spec_from_file_location(EXTENSION_MODULE, path)
        if spec is None or spec.loader is None:
            raise ImportError(f"无法加载站点资源扩展 {path}")
        module = importlib.util.module_from_spec(spec)
        sys.modules[EXTENSION_MODULE] = module
        try:
            spec.loader.exec_module(module)
        except BaseException:
            sys.modules.pop(EXTENSION_MODULE, None)
            raise
        setattr(sys.modules["app.application.site"], "sites", module)
        self._module = module
        return module


def _pair(value: Any) -> list[Any]:
    """
    ``(bool, str)`` 结果转成两项列表。
    """
    state, message = value
    return [bool(state), "" if message is None else str(message)]


def make_handler(runtime: SitesRuntime):
    """
    主进程请求的分发函数。
    """

    def handle(method: str, params: dict[str, Any]) -> Any:
        if method == "ping":
            return {"pong": True}
        if method == "selfcheck":
            helper = runtime.helper()
            indexers = helper.get_indexers() or []
            return {
                "protocol": PROTOCOL_VERSION,
                "python": platform.python_version(),
                "extension": str(runtime.extension_path().name),
                "auth_version": rpc.to_json(helper.auth_version),
                "indexer_version": rpc.to_json(helper.indexer_version),
                "indexer_count": len(indexers),
            }
        helper = runtime.helper()
        if method == "get_indexers":
            return rpc.to_json(helper.get_indexers() or [])
        if method == "get_indexer":
            return rpc.to_json(helper.get_indexer(params["domain"]))
        if method == "get_indexsites":
            return rpc.to_json(helper.get_indexsites())
        if method == "get_authsites":
            return rpc.to_json(helper.get_authsites())
        if method == "check_user":
            return _pair(helper.check_user(params.get("site"), params.get("params")))
        if method == "check":
            return _pair(helper.check(params["domain"]))
        if method == "auth_level":
            return int(helper.auth_level or 0)
        if method == "auth_version":
            return rpc.to_json(helper.auth_version)
        if method == "indexer_version":
            return rpc.to_json(helper.indexer_version)
        raise NotImplementedError(f"未知方法：{method}")

    return handle


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="MoviePilot 站点资源辅助进程")
    parser.add_argument("--socket", required=True, help="主进程监听的 Unix socket")
    parser.add_argument("--resources", required=True, help="站点资源包目录")
    parser.add_argument("--workers", type=int, default=4, help="并发处理主进程请求的线程数")
    parser.add_argument(
        "--allow-source-extension",
        action="store_true",
        help="资源目录没有编译扩展时接受 sites.py（只供测试用合成扩展）",
    )
    args = parser.parse_args(argv)

    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(args.socket)
    connection = rpc.Connection(sock, workers=max(1, args.workers))
    rpc.install(connection)
    connection.notify(
        "hello",
        {"protocol": PROTOCOL_VERSION, "pid": os.getpid(), "python": platform.python_version()},
    )
    runtime = SitesRuntime(Path(args.resources), allow_source=args.allow_source_extension)
    connection.serve(make_handler(runtime), inline=frozenset({"ping"}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
