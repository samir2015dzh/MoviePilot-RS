"""可乐：开放 API、签名下载地址与限流。"""

PARSER = "ColaPT"


def scenarios(h):  # noqa: C901
    base = "https://www.colapt.com/"

    def site(**overrides):
        return h.site(PARSER, name="可乐", **{"domain": base, "apikey": " cola-key ", **overrides})

    def version(**overrides):
        return {"id": 11, "release_name": "Movie.One", "subtitle": "副标题", "published_at": "2026-01-02T03:04:05Z",
                "size_bytes": "2147483648", "seeders": 3, "leechers": 1, "completions": 9, "promotion": None, "hit_and_run": True,
                "tags": ["中字", 5], **overrides}

    def group(media=None, **overrides):
        return {"media": {"title": "作品", "category": "movie", "imdb_id": "tt1234567", "douban_id": "99", **(media or {})},
                "versions": [version(**overrides)]}

    def page(items, number=1, total=3):
        return h.reply({"items": items, "page": number, "page_size": 100, "total_pages": total})

    def ratio(download=(1, 1), upload=(1, 1), ends_at="2026-02-01T00:00:00+08:00"):
        return {"download": dict(zip(("num", "den"), download)), "upload": dict(zip(("num", "den"), upload)), "ends_at": ends_at}

    bare = {"id": "12", "release_name": "Bare", "size_bytes": "0"}
    ok = page([
        group(), {"media": None, "versions": [bare]}, {"versions": []}, group({"category": "tv", "imdb_id": None}, id=13, subtitle=None),
        group({"category": "variety", "imdb_id": "x", "douban_id": "0"}, id=14, tags=None),
        group({"category": "anime"}, id=15, promotion=ratio((0, 1), (2, 1))), group(id=16, promotion=ratio((3, 10))),
        group(id=17, promotion=ratio()), group(id=18, promotion=ratio((1, 2), ends_at=None), published_at=None)])

    def one(label, /, **overrides):
        return h.search(label, site(), page([group(**overrides)]))

    def failure(name, status, code=None, **error):
        return h.search(name, site(), h.reply({"error": {"code": code, **error}}, status))

    params = {"protocol": "ColaPT", "header": {"X-API-Key": "cola-key"}, "torrent_id": 11, "result_base_url": "https://www.colapt.com"}
    signed = "https://www.colapt.com/downloads/abc_-1/11?exp=1&sig=2"

    def link(name, url, status=201, **overrides):
        return h.download(name, {**params, **overrides}, status, {"download_url": url})

    limited = h.reply({"error": {"code": "rate_limited", "retry_after": 30}}, 429)
    stats = h.reply({"user": {"id": 1}})
    detail = {"page_url": base + "torrents/11", "enclosure": None}
    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1, timeout=40), page([group()], 3), keyword=" 流浪 ", page=2),
        h.search("long_keyword", site(), page([]), keyword="长" * 300), h.search("imdb", site(), page([]), keyword="tt1234567"),
        h.search("short_imdb", site(), page([]), keyword="tt123"), h.search("movie", site(), page([]), keyword="x", mtype="movie"),
        h.search("tv", site(), page([]), mtype="tv"), h.search("cat", site(), page([]), mtype="tv", cat="other, movie,x,movie"),
        h.search("unknown_cat", site(), page([]), mtype="movie", cat="x"),
        h.search("defaults", h.site(PARSER, name=None, domain=None, apikey="k"), page([group()])),
        h.search("api_url", site(api_url="https://api.example.net/v1/"), page([group()])), h.search("no_key", site(apikey=None), ok),
        h.search("last_page", site(), page([], 1, 0)), h.search("wrong_page", site(), page([], 2)),
        one("bad_id", id=0), one("bool_id", id=True), one("no_title", release_name=" "), one("bad_hr", hit_and_run=None),
        one("naive_time", published_at="2026-01-02T03:04:05"), one("bad_time", published_at="x"), one("offset_time", published_at="2026-01-02 03:04:05.5+09:30"),
        one("bad_size", size_bytes=1.5), one("text_seeders", seeders="x"), one("null_seeders", seeders=None), one("bad_promotion", promotion="x"),
        one("bad_ratio", promotion={"download": 1}), one("zero_den", promotion=ratio((1, 0))),
        h.search("bad_group", site(), page(["x"])), h.search("bad_media", site(), page([{"media": "x", "versions": [version()]}])),
        h.search("bad_version", site(), page([{"versions": ["x"]}])), h.search("bad_items", site(), h.reply({"items": None})),
        h.search("null_total", site(), page([], 1, None)), failure("http_401", 401), failure("invalid", 400, "invalid_credentials"),
        failure("scope", 403, "api_key_scope_denied"), failure("password", 403, "password_change_required"),
        failure("denied", 403, message="ip cola-key"), failure("missing", 404), failure("error_200", 200, "other"),
        failure("http_500", 500, message="a  b\n" + "长" * 400), h.search("text_error", site(), h.reply({"error": "x"}, 500)),
        h.search("not_json", site(), h.html("x")), h.search("list_body", site(), h.reply([])), h.search("no_response", site(), h.FAIL),
        h.calls("rate_limited", site(), [limited], [{}, {}]), h.calls("rate_default", site(), [h.reply({}, 429)], [{}, {}]),
        h.calls("own_limit", site(limit_interval=600, limit_count=1), [page([])], [{}, {}]), h.page_size(site()),
        h.connection("ok", site(), stats), h.connection("proxy", site(proxy=1, ua=None), stats), h.connection("no_user", site(), h.reply({})),
        h.connection("text_user", site(), h.reply({"user": "x"})), h.connection("http_401", site(), h.reply({}, 401)),
        h.connection("not_json", site(), h.html("x")), h.connection("no_response", site(), h.FAIL), h.connection("no_key", site(apikey=None)),
        h.connection("rate_limited", site(), limited, times=2),
        h.connection("own_limit", site(limit_interval=600, limit_count=1), stats, times=2),
        link("signed", signed), link("bare_host", signed.replace("www.", "")), link("http", signed.replace("https", "http")),
        link("other_host", signed.replace("colapt.com", "example.net")), link("unsigned", signed.split("?")[0]),
        link("no_sig", signed.replace("&sig=2", "")), link("other_id", signed.replace("/11", "/12")), link("userinfo", signed.replace("//", "//a:b@")),
        link("detail_page", base + "torrents/11?exp=1&sig=2"), link("long", signed + "&x=" + "a" * 2100), link("number", 5), link("none", None),
        link("no_params", signed, header=None, torrent_id=None), link("no_base", signed, result_base_url=None), link("no_status", signed, None),
        h.download("rejected", params, 403, {"error": {"code": "permission_denied", "message": "no cola-key"}}),
        h.download("null_payload", params, 200, None),
        h.restore("restore", site(), detail), h.restore("restore_proxy", site(proxy=1, ua=None), detail),
        h.restore("restore_no_key", site(apikey=None), detail), h.restore("restore_unknown", site(), {"enclosure": None}),
    ]
