"""馒头：``/api/torrent/search`` 与下载配方。"""

PARSER = "mTorrent"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="馒头", **{"apikey": "team-key", **overrides})

    def item(status=None, **overrides):
        base = {"seeders": "5", "leechers": "2", "timesCompleted": "9", "discount": "NORMAL"}
        return {"id": "11", "createdDate": "2026-01-02 03:04:05", "name": "Movie.One", "smallDescr": "副标题", "category": "401",
                "size": "2147483648", "labels": "7", "imdb": "https://www.imdb.com/title/tt1234567/",
                "status": {**base, **(status or {})}, **overrides}

    def page(items, **data):
        return h.reply({"code": "0", "message": "SUCCESS", "data": {"pageNumber": 1, "totalPages": 3, "data": items, **data}})

    discounts = [item({"discount": d}, id=str(20 + n)) for n, d in enumerate(
        ["FREE", "PERCENT_50", "PERCENT_70", "_2X", "_2X_FREE", "_2X_PERCENT_50", "OTHER", None])]
    ok = page([
        item(), item(id=12, category="402", labels="0", labelsNew=["中字", "DIY"], imdb=None, createdDate="1767225600"),
        item(id="13", category="404", labels=None), item(id="14", category="999", labels="9", size=None, imdb="none"),
        item({"discountEndTime": "2026-02-01 00:00:00", "seeders": None}, id="15"),
        item({"promotionRule": {"discount": "FREE", "endTime": "1767225600"}, "discountEndTime": "2026-02-01 00:00:00"}, id="16"),
        item({"promotionRule": {}}, id="17"), item({"promotionRule": {"endTime": "2026-03-01 00:00:00"}, "discount": "FREE"}, id="18"),
        item({"mallSingleFree": {"status": "ONGOING", "endDate": "2026-04-01 00:00:00"}}, id="19"),
        item({"mallSingleFree": {"status": "END", "endDate": "2026-04-01 00:00:00"}}, id="30"), *discounts])
    no_status = item()
    del no_status["status"]
    profile = h.reply({"code": 0, "data": {"id": "1"}})
    detail = {"page_url": h.BASE + "detail/11", "enclosure": None}
    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1, timeout=40), ok, keyword="流浪", page=2),
        h.search("imdb", site(), ok, keyword="tt1234567", mtype="movie"), h.search("tv", site(), ok, keyword="x", mtype="tv"),
        h.search("cat", site(), ok, mtype="tv", cat="401, 402"), h.search("last_page", site(), page([item()], pageNumber=3)),
        h.search("text_pages", site(), page([item()], pageNumber="1", totalPages="3")), h.search("empty", site(), page([])),
        h.search("null_items", site(), page(None)), h.search("no_status", site(), page([no_status])),
        h.search("null_status", site(), page([item(status=None) | {"status": None}])),
        h.search("bad_size", site(), page([item(size="1.5")])), h.search("no_key", site(apikey=None), ok),
        h.search("business", site(), h.reply({"code": "1", "message": "key無效"})), h.search("no_data", site(), h.reply({"code": "0"})),
        h.search("http_500", site(), h.reply({}, 500)), h.search("no_response", site(), h.FAIL),
        h.search("not_json", site(), h.html("x")), h.search("api_domain", site(api_domain="https://api2.example.net/x"), page([])),
        h.search("api_host", site(api_host="api3.example.net:8443/path"), page([])),
        h.search("api_site", site(domain="https://api.example.org/"), page([])),
        h.search("long_domain", site(domain="https://kp.m.pt.example.org/"), page([])), h.page_size(site()),
        h.connection("ok", site(), profile), h.connection("proxy", site(proxy=1, ua=None), profile),
        h.connection("business", site(), h.reply({"code": 1, "message": "無效"})), h.connection("no_message", site(), h.reply({"code": 1})),
        h.connection("no_data", site(), h.reply({"code": 0, "message": "SUCCESS"})), h.connection("null_body", site(), h.reply(None)),
        h.connection("http_401", site(), h.reply({}, 401)), h.connection("no_response", site(), h.FAIL),
        h.connection("not_json", site(), h.html("x")), h.connection("no_key", site(apikey=None), h.reply({}, 401)),
        h.restore("restore", site(), detail), h.restore("restore_proxy", site(proxy=1), detail),
        h.restore("restore_no_key", site(apikey=None), detail), h.restore("restore_unknown", site(), {"enclosure": None}),
    ]
