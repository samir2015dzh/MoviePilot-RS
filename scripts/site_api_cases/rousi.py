"""Rousi.pro：PeerGo 个人 API Key 接口。"""

PARSER = "RousiPro"


def scenarios(h):
    def site(**overrides):
        return {**h.site(PARSER, name="Rousi 样例"), "apikey": "synthetic-rousi-key", **overrides}

    def item(**overrides):
        return {"id": 11, "title": "Movie.One.2026.1080p", "subtitle": "副标题", "created_at": "2026-01-01T08:00:00Z",
                "size": "2147483648", "seeders": 5, "leechers": "2", "downloads": 9, "category": "movie",
                "promotion": {"is_active": True, "down_multiplier": 0, "up_multiplier": "2.0", "until": "2026-01-03T08:00:00+08:00"},
                **overrides}

    def listing(*items):
        return h.reply({"code": 0, "data": {"torrents": list(items)}})

    ok = listing(
        item(), item(id="uuid-12", category={"slug": "TV", "name": "剧集"}, promotion={"is_active": False, "down_multiplier": 0}),
        item(id=13, category={"slug": "", "name": "Movie"}, promotion={"is_active": 1}), item(id=14, category="music", promotion=None),
        item(id=15, category=5, promotion={"is_active": True, "down_multiplier": 0.5, "until": "未知"}),
        item(id=16, category={"slug": 7}, promotion={}, created_at=None, size=None, seeders=None, leechers=None, downloads=None),
        item(id=17, category=None, size=1.9, created_at="2026-01-02 03:04:05"), {})
    cats = [h.search(f"cat_{n}", site(), ok, cat=c, mtype="tv") for n, c in enumerate(["5", " 9 , 6 ,1", "9", "1,2", ","])]

    def connection(name, *replies, **overrides):
        return h.connection(f"connection_{name}", site(**overrides), *replies)

    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1), ok, keyword="流浪 地球&x", page=2),
        h.search("imdb", site(timeout=40), ok, keyword="tt1234567"), h.search("movie", site(), ok, keyword="x", mtype="movie"),
        h.search("tv", site(), ok, mtype="tv"), *cats, h.search("no_key", site(apikey=None), ok),
        h.search("subdomain", site(domain="https://www.rousi.pro/"), ok), h.search("empty", site(), listing()),
        h.search("null_torrents", site(), h.reply({"code": 0, "data": {"torrents": None}})),
        h.search("missing_torrents", site(), h.reply({"code": 0, "data": {}})), h.search("missing_data", site(), h.reply({"code": 0})),
        h.search("null_data", site(), h.reply({"code": 0, "data": None})), h.search("business", site(), h.reply({"code": 1, "message": "x"})),
        h.search("text_code", site(), h.reply({"code": "0", "data": {"torrents": [item()]}})),
        h.search("bool_code", site(), h.reply({"code": False, "data": {"torrents": [item()]}})),
        h.search("list_payload", site(), h.reply([])), h.search("not_json", site(), h.html("<p>x</p>")),
        h.search("http_401", site(), h.reply({}, 401)), h.search("no_response", site(), h.FAIL),
        h.search("bad_item", site(), listing(item(), "x")), h.search("bad_size", site(), listing(item(size="1.5"))),
        h.search("bad_promotion", site(), listing(item(promotion="x"))),
        h.search("bad_factor", site(), listing(item(promotion={"is_active": True, "down_multiplier": "免费"}))),
        h.search("null_factor", site(), listing(item(promotion={"is_active": True, "up_multiplier": None}))),
        h.page_size(site()),
        connection("ok", h.reply({"code": 0}), ua=None, proxy=1, timeout=9), connection("no_key", apikey=""),
        connection("bound_domain", h.reply({"code": 0}), domain="https://rousi.pro/", parser=None),
        connection("business", h.reply({"code": 1})), connection("not_mapping", h.reply([])), connection("not_json", h.html("x")),
        connection("http_401", h.reply({}, 401)), connection("http_403", h.html("x", 403)), connection("http_500", h.html("x", 500)),
        connection("no_response", h.FAIL),
        h.download("download_url", {"method": "get", "result": "data.download_url"}, 200,
                   {"code": 0, "data": {"download_url": "https://rousi.pro/dl/1?capability=x"}}),
        h.restore("restore_missing", site(), {"site": 1, "torrent_id": "39"}),
    ]
