"""
合成的站点资源扩展（测试用，不含任何真实站点定义）。

按 2026-12-21 用真资源包确认的调用方式使用替身模块：导入时探测 ``settings._runtime_defaults``；
``SitesHelper()`` 是单例，构造时读 ``SiteOper().list_active()`` 的流控字段与 ``VERSION_FLAG``/
``RESOURCE_VERSION_FLAG``，对站点地址调 ``StringUtils.get_url_domain``；``check_user`` 读 ``AUTH_SITE``、
``SITE_USER_AGENT``/``USER_AGENT``、``SiteOper().get_by_domain``，用 ``RequestUtils(...).post_res(...,
raise_exception=True)`` 请求认证接口。另有几个测试钩子域名：``crash.test`` 让进程退出、``hang.test``
卡住调用、``boom.test`` 抛异常。
"""

import os
import threading
import time

from app.adapters.network.http import RequestUtils
from app.db.models.site import Site
from app.db.site_oper import SiteOper
from app.domain.string import StringUtils
from app.runtime.config import settings
from app.runtime.log import logger

_RUNTIME_DEFAULTS = getattr(settings, "_runtime_defaults", None)

_INDEXERS = [
    {"id": "alpha", "name": "Alpha", "domain": "https://www.alpha.test/", "public": False},
    {"id": "u2", "name": "U2", "domain": "https://u2.dmhy.org/", "public": False},
]


class SiteSingleton(type):
    _instances: dict = {}
    _lock = threading.Lock()

    def __call__(cls, *args, **kwargs):
        with cls._lock:
            if cls not in cls._instances:
                cls._instances[cls] = super().__call__(*args, **kwargs)
            return cls._instances[cls]


class SitesHelper(metaclass=SiteSingleton):
    def __init__(self):
        self._limits = {}
        for site in SiteOper().list_active():
            assert isinstance(site, Site)
            self._limits[site.domain] = (site.limit_interval or 0, site.limit_count or 0, site.limit_seconds or 0)
        self._last = {}
        self._level = 1
        logger.info("认证资源版本：%s", "9.9.1")
        self._version = f"{settings.VERSION_FLAG}-{settings.RESOURCE_VERSION_FLAG}"
        self._domains = {StringUtils.get_url_domain(item["domain"]): item for item in _INDEXERS}
        logger.info(f"站点资源版本：{self._version}")

    @property
    def auth_version(self):
        return "9.9.1"

    @property
    def indexer_version(self):
        return self._version

    @property
    def auth_level(self):
        return self._level

    def get_indexers(self):
        if self._level < 2:
            logger.error("用户未认证，无法使用站点功能！")
            return []
        return [dict(item) for item in _INDEXERS]

    def get_indexer(self, domain):
        if domain == "crash.test":
            os._exit(3)
        if domain == "hang.test":
            time.sleep(30)
        if domain == "boom.test":
            raise ValueError("boom")
        if self._level < 2:
            return {}
        return dict(self._domains.get(domain) or {})

    def get_indexsites(self):
        return {key: {"id": value["id"], "name": value["name"], "url": value["domain"]} for key, value in self._domains.items()}

    def get_authsites(self):
        return {"alpha": {"name": "Alpha", "params": {"uid": {"name": "UID", "type": "text"}}}}

    def check(self, domain):
        interval, count, seconds = self._limits.get(domain, (0, 0, 0))
        now = time.time()
        last = self._last.get(domain)
        self._last[domain] = now
        if seconds and last is not None and now - last < seconds:
            return True, f"触发流控规则，访问间隔不得小于 {seconds} 秒"
        return False, ""

    def check_user(self, site=None, params=None):
        try:
            if not site:
                site = settings.AUTH_SITE
                uid = os.environ.get(f"{site.upper()}_UID")
            else:
                uid = (params or {}).get(f"{site.upper()}_UID")
        except AttributeError as error:
            return False, f"用户认证出错（{type(error).__name__}）"
        record = SiteOper().get_by_domain("alpha.test")
        ua = settings.SITE_USER_AGENT or settings.USER_AGENT
        try:
            response = RequestUtils(
                content_type=None, accept_type="application/json", ua=ua, proxies=None, cookies=record.cookie if record else None
            ).post_res(url=settings.FAKE_AUTH_URL, raise_exception=True, data={"uid": uid, "site": site})
        except Exception as error:  # noqa: BLE001
            return False, f"认证请求失败：{type(error).__name__}"
        payload = response.json()
        if payload.get("ok"):
            self._level = 2
            return True, payload.get("message", "")
        return False, payload.get("message", "")
