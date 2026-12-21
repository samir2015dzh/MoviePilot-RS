"""
替身 ``app.domain.string``：``StringUtils`` 里与站点地址有关的纯函数，在辅助进程本地计算。

实现逐行对应 Python 版（``app/sdk/string.py`` 的别名）：

- ``get_url_domain`` = ``IndexerModule.get_site_domain``（``app/modules/indexer/__init__.py``，含
  u2.dmhy.org 等多级域名例外）+ ``app.domain.site.extract_domain``；
- ``get_url_netloc``/``get_url_sld``/``get_url_host``/``get_base_url`` = ``app/foundation/url.py`` 的
  ``split_netloc``/``second_level_label``/``host_label``/``base_url``。

契约 ``contracts/sitebridge/string.json`` 由 Python 仓导出，``helper/tests`` 逐条对拍。
扩展用到这里没有的方法时抛出 ``AttributeError``，并留下日志供补齐。
"""

from __future__ import annotations

from typing import Any, Optional, Tuple
from urllib.parse import urlparse, urlsplit

import _sitebridge_rpc as rpc

#: 保留完整主机名作站点键的多级域名（Python ``_SPECIAL_SITE_DOMAINS``）。
SPECIAL_SITE_DOMAINS: tuple[str, ...] = ("u2.dmhy.org", "pt.ecust.pp.ua", "pt.gtkpw.xyz", "pt.gtk.pw")


def split_netloc(url: str) -> Tuple[str, str]:
    """
    返回 URL 的协议与网络位置，并兼容未带协议的历史输入。
    """
    if not url:
        return "", ""
    if not url.startswith("http"):
        return "http", url
    address = urlparse(url)
    return address.scheme, address.netloc


def extract_domain(url: Optional[str]) -> str:
    """
    按通用层级规则提取域名，不解释具体站点的多级域名例外。
    """
    if not url:
        return ""
    _scheme, netloc = split_netloc(url)
    if not netloc:
        return ""
    netloc = netloc.lstrip(".")
    if not netloc:
        return ""
    labels = netloc.split(".")
    if len(labels) > 3:
        return netloc
    return ".".join(labels[-2:])


def site_domain(url: Optional[str]) -> str:
    """
    站点目录及持久化使用的匹配域名。
    """
    if not url:
        return ""
    _scheme, netloc = split_netloc(url)
    hostname = (urlsplit(f"//{netloc.lstrip('.')}").hostname or "").lower()
    for domain in SPECIAL_SITE_DOMAINS:
        if hostname == domain or hostname.endswith(f".{domain}"):
            return domain
    return extract_domain(url)


def second_level_label(url: str) -> str:
    """
    返回去除端口后的倒数第二级域名标签。
    """
    if not url:
        return ""
    _scheme, netloc = split_netloc(url)
    if not netloc:
        return ""
    labels = netloc.split(":")[0].split(".")
    return labels[-2] if len(labels) >= 2 else labels[0]


def host_label(url: str) -> str:
    """
    返回兼容历史语义的一级主机标签。
    """
    if not url:
        return ""
    _scheme, netloc = split_netloc(url)
    if not netloc:
        return ""
    return netloc.split(".")[-2]


def base_url(url: str) -> str:
    """
    返回由协议和网络位置组成的根地址。
    """
    if not url:
        return ""
    scheme, netloc = split_netloc(url)
    return f"{scheme}://{netloc}"


class _StringUtilsMeta(type):
    def __getattr__(cls, name: str) -> Any:
        if not name.startswith("_"):
            rpc.notify("log", {"level": "warning", "message": f"站点资源扩展调用了替身未实现的 StringUtils.{name}"})
        raise AttributeError(f"type object 'StringUtils' has no attribute '{name}'")


class StringUtils(metaclass=_StringUtilsMeta):
    """
    历史 ``StringUtils`` 的站点地址子集。
    """

    get_url_netloc = staticmethod(split_netloc)
    get_url_domain = staticmethod(site_domain)
    get_url_sld = staticmethod(second_level_label)
    get_url_host = staticmethod(host_label)
    get_base_url = staticmethod(base_url)


__all__ = ["StringUtils"]
