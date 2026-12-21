"""
辅助进程与 Rust 主进程之间的双向 JSON 行协议（Unix socket）。

每行一个 JSON 对象，UTF-8 编码，``\\n`` 结尾：

- 请求：``{"id": "h1", "method": "config.get", "params": {...}}``；辅助进程发出的请求 ID 以 ``h`` 开头，
  主进程发出的以 ``r`` 开头，两边各自递增，互不冲突。
- 响应：``{"id": "h1", "result": ...}`` 或 ``{"id": "h1", "error": {"type": "...", "message": "..."}}``。
- 通知：没有 ``id`` 的请求（目前只有日志 ``log``），不回响应。

替身模块通过 :func:`call` / :func:`notify` 回调主进程；单元测试用 :func:`install` 换成假连接。
"""

from __future__ import annotations

import itertools
import json
import socket
import sys
import threading
import traceback
from concurrent.futures import ThreadPoolExecutor
from typing import Any, Callable, Optional

#: 回调主进程的默认超时（秒）；HTTP 请求按请求自带的超时另加余量。
DEFAULT_CALL_TIMEOUT = 60.0


class RemoteError(Exception):
    """
    主进程处理回调失败；``kind`` 是主进程给出的错误类别。
    """

    def __init__(self, kind: str, message: str) -> None:
        super().__init__(message)
        self.kind = kind


class BridgeClosed(RemoteError):
    """
    与主进程的连接已断开。
    """

    def __init__(self, message: str = "与主进程的连接已断开") -> None:
        super().__init__("closed", message)


class Connection:
    """
    一条与主进程的连接：读线程分发响应和请求，主进程发来的请求交给线程池执行。
    """

    def __init__(self, sock: socket.socket, workers: int = 4) -> None:
        self._sock = sock
        self._reader = sock.makefile("rb")
        self._write_lock = threading.Lock()
        self._ids = itertools.count(1)
        self._pending: dict[str, list[Any]] = {}
        self._pending_lock = threading.Lock()
        self._closed = threading.Event()
        self._executor = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="sitebridge")

    def send(self, message: dict[str, Any]) -> None:
        """
        写出一条消息；连接已断开时抛出 :class:`BridgeClosed`。
        """
        data = (json.dumps(message, ensure_ascii=False, separators=(",", ":"), default=_json_default) + "\n").encode()
        with self._write_lock:
            try:
                self._sock.sendall(data)
            except OSError as error:
                self._closed.set()
                raise BridgeClosed(f"写入主进程失败：{error}") from error

    def call(self, method: str, params: dict[str, Any], timeout: Optional[float] = None) -> Any:
        """
        向主进程发请求并等待结果。

        :raises RemoteError: 主进程返回错误
        :raises BridgeClosed: 连接断开
        :raises TimeoutError: 超时未收到响应
        """
        if self._closed.is_set():
            raise BridgeClosed()
        request_id = f"h{next(self._ids)}"
        waiter: list[Any] = [threading.Event(), None]
        with self._pending_lock:
            self._pending[request_id] = waiter
        try:
            self.send({"id": request_id, "method": method, "params": params})
            if not waiter[0].wait(DEFAULT_CALL_TIMEOUT if timeout is None else timeout):
                raise TimeoutError(f"主进程 {method} 未在规定时间内响应")
        finally:
            with self._pending_lock:
                self._pending.pop(request_id, None)
        reply = waiter[1]
        if reply is None:
            raise BridgeClosed()
        if "error" in reply:
            error = reply["error"] or {}
            raise RemoteError(str(error.get("type") or "error"), str(error.get("message") or ""))
        return reply.get("result")

    def notify(self, method: str, params: dict[str, Any]) -> None:
        """
        发出不需要响应的通知；连接已断开时静默丢弃。
        """
        try:
            self.send({"method": method, "params": params})
        except BridgeClosed:
            pass

    def serve(self, handler: Callable[[str, dict[str, Any]], Any], inline: frozenset[str] = frozenset()) -> None:
        """
        读循环：直到主进程关闭连接。``inline`` 里的方法在读线程直接处理（心跳），其余进线程池。
        """
        try:
            for raw in self._reader:
                try:
                    message = json.loads(raw)
                except ValueError:
                    _stderr(f"忽略无法解析的消息：{raw[:200]!r}")
                    continue
                if "method" in message:
                    method = str(message["method"])
                    if method in inline:
                        self._handle(handler, message)
                    else:
                        self._executor.submit(self._handle, handler, message)
                    continue
                request_id = message.get("id")
                with self._pending_lock:
                    waiter = self._pending.get(request_id)
                if waiter is not None:
                    waiter[1] = message
                    waiter[0].set()
        finally:
            self._closed.set()
            with self._pending_lock:
                waiters = list(self._pending.values())
            for waiter in waiters:
                waiter[0].set()
            self._executor.shutdown(wait=False, cancel_futures=True)

    def _handle(self, handler: Callable[[str, dict[str, Any]], Any], message: dict[str, Any]) -> None:
        request_id = message.get("id")
        try:
            result = handler(str(message["method"]), message.get("params") or {})
            reply: dict[str, Any] = {"id": request_id, "result": result}
        except Exception as error:  # noqa: BLE001 - 扩展抛出的任何异常都要回给主进程
            _stderr("".join(traceback.format_exception(error)))
            reply = {"id": request_id, "error": {"type": type(error).__name__, "message": str(error)}}
        if request_id is None:
            return
        try:
            self.send(reply)
        except BridgeClosed:
            pass


_connection: Optional[Any] = None


def install(connection: Any) -> None:
    """
    设置替身模块使用的连接（辅助进程入口或单元测试的假连接）。
    """
    global _connection
    _connection = connection


def call(method: str, params: dict[str, Any], timeout: Optional[float] = None) -> Any:
    """
    回调主进程；尚未建立连接时抛出 :class:`BridgeClosed`。
    """
    if _connection is None:
        raise BridgeClosed("辅助进程尚未连接主进程")
    return _connection.call(method, params, timeout)


def notify(method: str, params: dict[str, Any]) -> None:
    """
    向主进程发通知；尚未建立连接时写到标准错误。
    """
    if _connection is None:
        _stderr(f"{method}: {params}")
        return
    _connection.notify(method, params)


def to_json(value: Any) -> Any:
    """
    把扩展返回的 Python 对象转成可 JSON 序列化的形态：元组、集合转列表，字节按 UTF-8 解码。
    """
    if isinstance(value, dict):
        return {str(key): to_json(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [to_json(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return sorted((to_json(item) for item in value), key=repr)
    if isinstance(value, bytes):
        return value.decode("utf-8", "replace")
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    return str(value)


def _json_default(value: Any) -> Any:
    converted = to_json(value)
    if converted is value:
        return str(value)
    return converted


def _stderr(text: str) -> None:
    try:
        sys.stderr.write(text.rstrip("\n") + "\n")
        sys.stderr.flush()
    except Exception:  # noqa: BLE001
        pass
