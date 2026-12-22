"""FluxTorrent 兼容层：503 重试、分类与促销映射。"""

PARSER = "FluxTorrent"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="好学", **{"apikey": " fxo_1 ", **overrides})

    def item(**overrides):
        return {"id": 11, "name": "Movie.One", "small_descr": "副标题", "added": 1767225600, "size": "2147483648", "seeders": 3,
                "leechers": "1", "completed": 9, "promotion": "free", "promotion_name": " 免费 ", "official": True,
                "category_newznab": 2000, "category_name": "电影", **overrides}

    def page(items):
        return h.reply({"code": 0, "message": "ok", "data": {"items": items}})

    promotions = [item(id=20 + n, promotion=p, promotion_name=None, official=1) for n, p in enumerate(
        ["x2free", "half", "x2half", "x2", " p30 ", "none", None])]
    types = [item(id=40 + n, category_newznab=number, category_name=name) for n, (number, name) in enumerate(
        [(5070, "x"), (7020, "x"), (3000, "短剧"), (None, "电子书"), (None, " 高中 "), (None, None), ("2000", "软件")])]
    ok = page([item(), "x", {"id": 12}, item(id=13, added="2026-01-02 03:04:05"), *promotions, *types])
    user = h.reply({"code": 0, "data": {"id": 1}})
    busy = h.html("busy", 503)
    default_ua = {"ua": None}
    detail = {"page_url": h.BASE + "torrent/11", "enclosure": "https://pt.example.org/x"}
    return [
        h.search("browse", site(), ok), h.search("keyword", site(proxy=1, timeout=5), page([]), keyword="a b", page=2, mtype="tv", cat="1"),
        h.search("default_ua", site(**default_ua), page([item()])), h.search("url", site(url="flux.example.net/", domain="x"), page([item()])),
        h.search("token", site(apikey=None, token="fxo_2"), page([])), h.search("no_token", site(apikey=" "), ok),
        h.search("null_items", site(), h.reply({"code": 0, "data": {}})), h.search("null_data", site(), h.reply({"code": 0, "data": None})),
        h.search("bad_size", site(), page([item(size="x")])), h.search("business", site(), h.reply({"code": 401, "message": "未认证"}, 401)),
        h.search("text_code", site(), h.reply({"code": "0", "data": {}})), h.search("no_code", site(), h.reply({"data": {}})),
        h.search("not_json", site(), h.html("x")), h.search("list_body", site(), h.reply([])), h.search("no_response", site(), h.FAIL),
        h.search("retry", site(), busy, busy, page([item()])), h.search("retry_failed", site(), busy, busy, busy),
        h.search("retry_no_response", site(), busy, h.FAIL),
        h.calls("own_limit", site(limit_interval=600, limit_count=1), [page([])], [{}, {}]),
        h.search("retry_own_limit", site(limit_interval=600, limit_count=1), busy, page([])), h.page_size(site()),
        h.connection("ok", site(), user), h.connection("proxy", site(proxy=1, **default_ua), user), h.connection("retry", site(), busy, user),
        h.connection("no_token", site(apikey=None)), h.connection("business", site(), h.reply({"code": 1, "message": "失效"})),
        h.connection("no_message", site(), h.reply({"code": 1})), h.connection("no_data", site(), h.reply({"code": 0})),
        h.connection("http_401", site(), h.reply({"message": "未认证"}, 401)), h.connection("http_404", site(), h.html("x", 404)),
        h.connection("not_json", site(), h.html("x")), h.connection("list_body", site(), h.reply([])), h.connection("no_response", site(), h.FAIL),
        h.connection("own_limit", site(limit_interval=600, limit_count=1), user, times=2), h.restore("restore", site(), detail),
        h.restore("restore_default_ua", site(**default_ua), detail),
    ]
