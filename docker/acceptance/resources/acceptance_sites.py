"""合成的站点资源（不含任何真实站点定义）：两个 NexusPHP 样式的替身站点。

接口与返回值照 docs/sitebridge-calls.md 记录的真资源包；认证成功前同样没有站点可用。
"""

import copy
import threading
import time

from app.adapters.network.http import RequestUtils
from app.db.site_oper import SiteOper
from app.domain.string import StringUtils
from app.runtime.config import settings
from app.runtime.log import logger

_TEXT = "{% if fields['title_optional'] %}{{ fields['title_optional'] }}{% else %}{{ fields['title_default'] }}{% endif %}"
_VOLUME = {"img.pro_free": 0, "img.pro_50pctdown": 0.5, "*": 1}


def _indexer(number, key, name, domain):
    link = {"selector": 'a[href*="details.php?id="]'}
    return {
        "id": key, "name": name, "domain": f"https://{domain}/", "encoding": "UTF-8", "public": False,
        "schema": "NexusPhp", "number": number,
        "search": {"paths": [{"path": "torrents.php", "method": "get"}], "params": {"search": "{keyword}", "search_area": 4}},
        "browse": {"path": "torrents.php?page={page}", "start": 0},
        "category": {"movie": [{"id": 401, "cat": "Movies", "desc": "电影"}],
                     "tv": [{"id": 402, "cat": "TV", "desc": "剧集"}, {"id": 403, "cat": "TV/Anime", "desc": "动漫"}]},
        "torrents": {
            "list": {"selector": 'table.torrents > tr:has("table.torrentname")'},
            "fields": {
                "title_default": link,
                "title_optional": {"optional": True, "selector": 'a[title][href*="details.php?id="]', "attribute": "title"},
                "title": {"text": _TEXT},
                "details": {**link, "attribute": "href"},
                "download": {"selector": 'a[href*="download.php?id="]', "attribute": "href"},
                "date_added": {"selector": "td:nth-child(4) > span", "attribute": "title", "optional": True},
                "date": {"text": "{{ fields['date_added'] }}", "filters": [{"name": "dateparse", "args": "%Y-%m-%d %H:%M:%S"}]},
                "size": {"selector": "td:nth-child(5)"}, "seeders": {"selector": "td:nth-child(6)"},
                "leechers": {"selector": "td:nth-child(7)"}, "grabs": {"selector": "td:nth-child(8)"},
                "downloadvolumefactor": {"case": _VOLUME}, "uploadvolumefactor": {"case": {"*": 1}},
                "description": {"selector": "span.sub"},
                "category": {"selector": 'a[href^="?cat="]', "attribute": "href", "filters": [{"name": "querystring", "args": "cat"}]},
            },
        },
    }


_INDEXERS = [_indexer(1, "acceptance1", "甲站", "pt-one.test"), _indexer(2, "acceptance2", "乙站", "pt-two.test")]


class SitesHelper:
    _instance = None
    _guard = threading.Lock()

    def __new__(cls):
        with cls._guard:
            if cls._instance is None:
                cls._instance = super().__new__(cls)
                cls._instance._prepare()
            return cls._instance

    def _prepare(self):
        self._level = 1
        self._last = {}
        self._limits = {site.domain: site.limit_seconds or site.limit_interval or 0 for site in SiteOper().list_active()}
        logger.info("认证资源版本：%s", self.auth_version)
        self._domains = {StringUtils.get_url_domain(item["domain"]): item for item in _INDEXERS}
        logger.info(f"站点资源版本：{self.indexer_version}")

    @property
    def auth_version(self):
        return "3.0.0"

    @property
    def indexer_version(self):
        return "3.0.0"

    @property
    def auth_level(self):
        return self._level

    @staticmethod
    def _merge(indexer, site):
        """把站点表里的连接设置并到站点定义上。"""
        merged = copy.deepcopy(indexer)
        merged.pop("number")
        merged |= {"id": site.id, "name": site.name, "domain": site.url, "url": site.url, "pri": site.pri,
                   "cookie": site.cookie, "ua": site.ua, "apikey": site.apikey, "token": site.token,
                   "proxy": bool(site.proxy), "render": bool(site.render), "timeout": site.timeout,
                   "downloader": site.downloader, "is_active": site.is_active}
        return merged

    def get_indexers(self):
        if self._level < 2:
            logger.error("用户未认证，无法使用站点功能！")
            return []
        return [self._merge(self._domains[site.domain], site) for site in SiteOper().list_active() if site.domain in self._domains]

    def get_indexer(self, domain):
        if self._level < 2:
            logger.error("用户未认证，无法使用站点功能！")
            return {}
        if domain not in self._domains:
            return {}
        site = SiteOper().get_by_domain(domain)
        if site is None:
            return {key: value for key, value in copy.deepcopy(self._domains[domain]).items() if key != "number"}
        return self._merge(self._domains[domain], site)

    def get_indexsites(self):
        return {key: {"id": item["id"], "name": item["name"], "url": item["domain"], "public": False}
                for key, item in self._domains.items()}

    def get_authsites(self):
        return {"acceptance": {"name": "验收认证站", "icon": "", "params": {
            "ACCEPTANCE_UID": {"name": "用户编号", "type": "text", "placeholder": "", "tooltip": ""}}}}

    def check(self, domain):
        seconds, now, last = self._limits.get(domain, 0), time.time(), self._last.get(domain, 0)
        self._last[domain] = now
        if seconds and now - last < seconds:
            return True, f"触发流控规则，访问间隔不得小于 {seconds} 秒"
        return False, ""

    def check_user(self, site=None, params=None):
        import os
        try:
            site = site or settings.AUTH_SITE
        except AttributeError as error:
            return False, f"用户认证出错（{type(error).__name__}）"
        uid = (params or {}).get("ACCEPTANCE_UID") or os.environ.get("ACCEPTANCE_UID")
        try:
            response = RequestUtils(content_type=None, accept_type="application/json", ua=settings.USER_AGENT,
                                    proxies=None).post_res(url="https://auth.acceptance.test/check", raise_exception=True,
                                                           data={"uid": uid, "site": site})
        except Exception as error:  # noqa: BLE001 - 与真资源包一样只返回失败原因
            return False, f"认证请求失败：{type(error).__name__}"
        payload = response.json()
        self._level = 2 if payload.get("ok") else 1
        return bool(payload.get("ok")), payload.get("message", "")
