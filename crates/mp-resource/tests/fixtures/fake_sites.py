"""
合成的站点资源扩展（测试用，不含任何真实站点定义）。

站点资源版本取同目录 ``user.sites.v3.bin`` 的文本，用来验证资源包安装后辅助进程加载的是新文件；
``check_user("alpha", {"ALPHA_UID": "42"})`` 认证成功（认证等级升到 2）。
"""

from pathlib import Path

from app.runtime.config import settings

_DIR = Path(__file__).resolve().parent
_DEFAULTS = getattr(settings, "_runtime_defaults", None)


class SitesHelper:
    def __init__(self):
        data = _DIR / "user.sites.v3.bin"
        self._indexer = data.read_text(encoding="utf-8").strip() if data.is_file() else "0"
        self._level = 1

    @property
    def auth_version(self):
        return "1.0"

    @property
    def indexer_version(self):
        return self._indexer

    @property
    def auth_level(self):
        return self._level

    def get_indexers(self):
        return []

    def get_indexer(self, domain):
        if self._level < 2:
            return {}
        return {"id": "alpha", "name": "Alpha", "domain": f"https://{domain}/",
                "category": {"movie": [{"id": "1", "cat": "Movies"}]}}

    def get_indexsites(self):
        return {"alpha.test": {"id": "alpha", "name": "Alpha", "url": "https://alpha.test/"}}

    def get_authsites(self):
        return {"alpha": {"name": "Alpha", "params": {"uid": {"name": "UID"}}}}

    def check(self, domain):
        return False, ""

    def check_user(self, site=None, params=None):
        if site == "alpha" and (params or {}).get("ALPHA_UID") == "42":
            self._level = 2
            return True, "Alpha"
        return False, "认证参数不正确"
