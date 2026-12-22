"""TNode：首页 CSRF 令牌与 ``api/torrent/advancedSearch``。"""

PARSER = "TNodeSpider"


def scenarios(h):
    def site(**overrides):
        return h.site(PARSER, name="朱雀样例", **overrides)

    def home(token="tok-1"):
        return h.html(f'<html><head><meta name="x-csrf-token" content="{token}"></head></html>')

    def item(**overrides):
        return {"id": 11, "title": "Movie.One.2026.1080p", "subtitle": "副标题", "upload_time": 1767225600, "size": 2147483648,
                "seeding": 5, "leeching": 2, "complete": 9, "downloadRate": 0, "uploadRate": 2, "imdb": "tt7654321", **overrides}

    ok = h.reply({"data": {"torrents": [
        item(), item(id="12", upload_time="1767225600", imdb="", downloadRate=0.5, uploadRate=1),
        item(id=13, upload_time="2026-01-01 00:00:00", imdb=None, downloadRate=0.3), {}]}})
    error = [home(), h.reply({}, 500)]
    bad = lambda payload: [home(), h.reply(payload)]  # noqa: E731
    return [
        h.search("browse", site(), home(), ok), h.search("keyword", site(ua=None, proxy=1), home(), ok, keyword="流浪 地球&x", page=2),
        h.search("imdb", site(timeout=40), home(), ok, keyword="tt1234567", mtype="movie", cat="501"),
        h.search("no_cookie", site(cookie=None), home(), ok),
        h.calls("token_cached", site(), [home(), ok, ok, h.reply({}, 403), ok], [{}, {"page": 1}, {"keyword": "x"}, {}]),
        h.calls("missing_token_not_cached", site(), [h.html("<p>登录</p>"), home("tok-2"), ok], [{}, {}]),
        h.search("home_403", site(), h.html("x", 403)), h.search("home_no_response", site(), h.FAIL),
        h.search("empty_token", site(), h.html('<meta name="x-csrf-token" content="">')),
        h.search("http_500", site(), *error), h.search("no_response", site(), home(), h.FAIL),
        h.search("not_json", site(), home(), h.html("<p>x</p>")), h.search("empty", site(), *bad({"data": {"torrents": []}})),
        h.search("null_torrents", site(), *bad({"data": {"torrents": None}})), h.search("missing_data", site(), *bad({"code": 1})),
        h.search("null_data", site(), *bad({"data": None})), h.search("list_payload", site(), *bad([])),
        h.search("bad_item", site(), *bad({"data": {"torrents": [item(), "x"]}})),
        h.search("bad_torrents", site(), *bad({"data": {"torrents": 5}})),
        h.page_size(site()),
        h.connection("connection_ok", site(proxy=1, timeout=33), home(), h.reply({"data": {"id": 1}})),
        h.connection("connection_twice", site(), *[home(), h.reply({"data": {"id": 1}})] * 2, times=2),
        h.connection("connection_bound_domain", {**site(), "domain": "https://zhuque.in/", "parser": None}, home(),
                     h.reply({"data": {"id": 1}})),
        h.connection("connection_schema", {**site(), "parser": None, "schema": "TNode"}, home(), h.reply({"data": {"id": 1}})),
        h.connection("connection_expired", site(cookie=None, ua=None), home(), h.reply({"data": None})),
        h.connection("connection_not_mapping", site(), home(), h.reply([1])),
        h.connection("connection_no_token", site(), h.html("<p>x</p>")), h.connection("connection_home_404", site(), h.html("x", 404)),
        h.connection("connection_home_redirect", site(), h.html("", 302)),
        h.connection("connection_home_down", site(), h.FAIL), h.connection("connection_api_down", site(), home(), h.FAIL),
        h.connection("connection_api_500", site(), home(), h.reply({}, 500)),
        h.connection("connection_not_json", site(), home(), h.html("x")),
        h.restore("restore_keeps_enclosure", site(), {"site": 1, "torrent_id": "39", "enclosure": "https://pt.example.org/x"}),
        h.restore("restore_missing", site(), {"site": 1, "torrent_id": "39"}),
    ]
