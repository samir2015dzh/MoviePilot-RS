"""
替身 ``app.db.models.site``：站点行的普通对象，字段与 Python ORM 模型 ``Site`` 相同。

扩展只读字段（流控三项、域名、Cookie、UA 等），不做数据库操作；行数据由主进程经
``app.db.site_oper.SiteOper`` 读出后构造。
"""

from __future__ import annotations

from typing import Any, Optional

#: 与 Python ``app/db/models/site.py`` 中 ``Site`` 的列一致，顺序相同。
SITE_FIELDS: tuple[str, ...] = (
    "id",
    "name",
    "domain",
    "url",
    "pri",
    "rss",
    "cookie",
    "ua",
    "apikey",
    "token",
    "proxy",
    "filter",
    "render",
    "public",
    "note",
    "limit_interval",
    "limit_count",
    "limit_seconds",
    "timeout",
    "is_active",
    "lst_mod_date",
    "downloader",
)


class Site:
    """
    站点表的一行。未给出的列为 ``None``。
    """

    def __init__(self, **kwargs: Any) -> None:
        for field in SITE_FIELDS:
            setattr(self, field, kwargs.get(field))

    @classmethod
    def from_row(cls, row: Optional[dict[str, Any]]) -> Optional["Site"]:
        """
        由主进程返回的行字典构造；``None`` 原样返回。
        """
        if row is None:
            return None
        return cls(**{field: row.get(field) for field in SITE_FIELDS})

    def to_dict(self) -> dict[str, Any]:
        """
        与 Python ``Base.to_dict`` 一样返回全部列。
        """
        return {field: getattr(self, field) for field in SITE_FIELDS}

    def __repr__(self) -> str:
        return f"Site(id={self.id!r}, domain={self.domain!r})"


__all__ = ["SITE_FIELDS", "Site"]
