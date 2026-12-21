"""
替身 ``app.db.site_oper``：``SiteOper`` 的方法调用全部转给主进程的站点仓储执行。

主进程按方法名返回三种结果之一，替身据此还原 Python 返回值：

- ``{"sites": [行, ...]}``：``list[Site]``（``list``、``list_active``、``list_order_by_pri`` 等）；
- ``{"site": 行或 null}``：``Optional[Site]``（``get``、``get_by_domain`` 等）；
- ``{"value": 任意 JSON}``：其余返回值；``[bool, str]`` 形态还原成元组（``update_cookie`` 等）。

主进程不支持的方法返回 ``unsupported`` 错误，这里转成 ``NotImplementedError``，并留下日志供核对扩展的
真实调用。
"""

from __future__ import annotations

from typing import Any, Callable

import _sitebridge_rpc as rpc
from app.db.models.site import Site


def _restore(reply: Any) -> Any:
    if not isinstance(reply, dict):
        return reply
    if "sites" in reply:
        return [Site.from_row(row) for row in reply["sites"] or []]
    if "site" in reply:
        return Site.from_row(reply["site"])
    value = reply.get("value")
    if reply.get("tuple") and isinstance(value, list):
        return tuple(value)
    return value


class SiteOper:
    """
    站点数据操作代理。构造参数（旧版可传 ``db``）被忽略。
    """

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        del args, kwargs

    def __getattr__(self, name: str) -> Callable[..., Any]:
        if name.startswith("_"):
            raise AttributeError(name)

        def invoke(*args: Any, **kwargs: Any) -> Any:
            try:
                reply = rpc.call(
                    "site_oper.call",
                    {"method": name, "args": rpc.to_json(list(args)), "kwargs": rpc.to_json(kwargs)},
                )
            except rpc.RemoteError as error:
                if error.kind == "unsupported":
                    raise NotImplementedError(f"SiteOper.{name} 未在主进程实现") from error
                raise
            return _restore(reply)

        invoke.__name__ = name
        return invoke


__all__ = ["SiteOper"]
