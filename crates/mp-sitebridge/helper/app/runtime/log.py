"""
替身 ``app.runtime.log``：``logger`` 把日志转发给主进程，由主进程按自己的日志配置输出。
"""

from __future__ import annotations

import traceback
from typing import Any

import _sitebridge_rpc as rpc


class _Logger:
    """
    与 Python 后端 ``logger`` 同名的方法：``debug``、``info``、``warning``/``warn``、``error``、``critical``、
    ``exception``。消息按 ``logging`` 的 ``msg % args`` 规则格式化。
    """

    def _emit(self, level: str, msg: Any, args: tuple[Any, ...], exc_info: bool = False) -> None:
        text = str(msg)
        if args:
            try:
                text = text % args
            except (TypeError, ValueError):
                text = " ".join([text, *map(str, args)])
        if exc_info:
            trace = traceback.format_exc()
            if trace and trace != "NoneType: None\n":
                text = f"{text}\n{trace.rstrip()}"
        rpc.notify("log", {"level": level, "message": text})

    def debug(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("debug", msg, args, bool(kwargs.get("exc_info")))

    def info(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("info", msg, args, bool(kwargs.get("exc_info")))

    def warning(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("warning", msg, args, bool(kwargs.get("exc_info")))

    warn = warning

    def error(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("error", msg, args, bool(kwargs.get("exc_info")))

    def critical(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("critical", msg, args, bool(kwargs.get("exc_info")))

    def exception(self, msg: Any, *args: Any, **kwargs: Any) -> None:
        self._emit("error", msg, args, kwargs.get("exc_info", True) is not False)


logger = _Logger()

__all__ = ["logger"]
