"""
替身 ``app.runtime.config``：``settings`` 按属性名向主进程读取配置。

扩展只读配置（版本标识、``AUTH_SITE`` 及认证参数、``USER_AGENT``、``PROXY`` 等），每次读取都回调主进程，
不做缓存，配置热更新后立即生效。主进程没有的名称、以及下划线开头的名称抛出 ``AttributeError``，
与 pydantic ``Settings`` 访问不存在属性时一致（扩展导入时会用 ``getattr`` 探测 ``_runtime_defaults``）。
"""

from __future__ import annotations

from typing import Any

import _sitebridge_rpc as rpc


class _Settings:
    """
    只读配置代理。
    """

    def __getattr__(self, name: str) -> Any:
        if name.startswith("_"):
            raise AttributeError(name)
        reply = rpc.call("config.get", {"name": name}) or {}
        if not reply.get("found"):
            raise AttributeError(f"'Settings' object has no attribute '{name}'")
        return reply.get("value")

    def __setattr__(self, name: str, value: Any) -> None:
        raise AttributeError(f"替身配置只读，不能设置 {name}")


settings = _Settings()

__all__ = ["settings"]
