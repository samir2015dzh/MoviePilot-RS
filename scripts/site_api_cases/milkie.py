"""Milkie：``/api/v1/torrents``。"""

PARSER = "Milkie"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="Milkie", **{"apikey": "k/e y+1", **overrides})

    def item(**overrides):
        return {"id": "abc", "releaseName": "Movie.One.2026", "category": 1, "createdAt": "2026-01-02T03:04:05.123Z",
                "size": 1024, "seeders": 3, "leechers": 1, "downloaded": 8, "externals": {"imdb": "tt1234567"}, **overrides}

    ok = h.reply({"torrents": [
        item(), item(id="b", category=2, createdAt="2026-01-02 03:04:05", externals=None), item(id="c", category=3, createdAt="x"),
        item(id="d", category=None, createdAt=None, externals={}, size=None), item(id=5, createdAt="2026-01-02T03:04:05+08:00")]})
    return [
        h.search("browse", site(), ok, mtype="movie"), h.search("keyword", site(ua=None, proxy=1, timeout=5), ok, keyword="a b", page=2),
        h.search("movie", site(), ok, keyword="x", mtype="movie"), h.search("tv", site(), ok, keyword="x", mtype="tv", cat="9"),
        h.search("empty", site(), h.reply({"torrents": []})), h.search("null", site(), h.reply({})),
        h.search("no_key", site(apikey=None), ok), h.search("http_401", site(), h.reply({}, 401)),
        h.search("http_500", site(), h.reply({}, 500)), h.search("no_response", site(), h.FAIL),
        h.search("not_json", site(), h.html("x")), h.search("bad_externals", site(), h.reply({"torrents": [item(externals="x")]})),
        h.page_size(site()), h.connection("ok", site(), h.reply({"torrents": []})),
        h.connection("proxy", site(proxy=1, ua=None), h.reply({"torrents": []})), h.connection("invalid", site(), h.reply({"x": 1})),
        h.connection("list_body", site(), h.reply([])), h.connection("http_403", site(), h.reply({}, 403)),
        h.connection("http_502", site(), h.reply({}, 502)), h.connection("no_response", site(), h.FAIL),
        h.connection("not_json", site(), h.html("x")), h.connection("no_key", site(apikey=None), h.reply({}, 401)),
        h.restore("restore", site(), {"page_url": h.BASE + "browse/abc", "enclosure": "https://pt.example.org/x"}),
    ]
