"""SunnyPT：MoviePilot API。分类缓存是进程级字典，每个场景用独立的接口地址隔离。"""

PARSER = "SunnyPT"


def scenarios(h):
    configured = {"movie": [{"id": 401}, 402, {"name": "x"}, None], "tv": [{"id": "501"}]}
    counter = iter(range(1, 1000))

    def site(**overrides):
        return {**h.site(PARSER, name="Sunny 样例"), "apikey": "synthetic-sunny-key", "category": configured,
                "domain": f"https://sunny{next(counter)}.test/", **overrides}

    def item(**overrides):
        return {"id": 11, "title": "Movie.One.2026.1080p", "subtitle": "副标题", "created_at": "2026-01-01T08:00:00Z",
                "size": "2147483648", "seeders": 5, "leechers": "2", "completed": 9, "media_type": "movie", "imdb_id": "tt7654321",
                "details_url": "https://sunny.test/torrents/11", "tags": ["国语", "中字"], "hit_and_run": True,
                "promotion": {"is_active": True, "down_multiplier": 0, "up_multiplier": 2, "until": "2026-01-03 08:00:00"}, **overrides}

    def envelope(data, **extra):
        return h.reply({"code": 0, "data": data, **extra})

    ok = envelope({"items": [
        item(), item(id=12, media_type="tv", promotion={"is_active": False, "down_multiplier": 0}, tags=None, hit_and_run=0),
        item(id=13, media_type="other", promotion=None, imdb_id=None), "跳过", None,
        item(id=14, promotion={"is_active": True}, size=None, seeders=None, created_at=None), {}]})
    categories = envelope([{"id": 1, "media_types": ["movie"]}, {"id": "2", "media_types": ["movie", "tv", "movie"]},
                           {"id": None, "media_types": ["tv"]}, "x", {"id": 3, "media_types": None}, {"id": 4, "media_types": ["music"]}])

    def typed(name, reply):
        return h.search(name, site(), reply, ok, mtype="movie")

    def fail(name, reply):
        return h.search(name, site(), reply)

    def connection(name, *replies, **overrides):
        return h.connection(f"connection_{name}", site(**overrides), *replies)

    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1), ok, keyword="流浪 地球&x", page=2),
        h.search("imdb_movie", site(timeout=40), categories, ok, keyword="tt1234567", mtype="movie"),
        h.search("tv", site(), categories, ok, mtype="tv"), h.search("cat", site(), ok, mtype="tv", cat="7,8"),
        h.calls("categories_cached", site(), [categories, ok, ok, ok], [{"mtype": "movie"}, {"mtype": "tv"}, {}]),
        h.calls("configured_not_cached", site(), [envelope([]), ok, categories, ok], [{"mtype": "movie"}] * 2),
        typed("categories_500", h.reply({}, 500)), typed("categories_down", h.FAIL), typed("categories_not_json", h.html("x")),
        typed("categories_business", h.reply({"code": 1, "msg": "x"})), typed("categories_mapping", envelope({"id": 1})),
        h.search("no_categories", site(category=None), envelope([]), ok, mtype="movie"),
        h.search("api_url", site(api_url="https://sunny-api.test/v1//"), ok), h.search("no_key", site(apikey=None), ok),
        fail("text_code", h.reply({"code": "0", "data": {"items": [item()]}})), fail("business", h.reply({"code": 7, "msg": None})),
        fail("missing_code", h.reply({"data": {"items": []}})), fail("bool_code", h.reply({"code": False, "data": {}})),
        fail("empty", envelope({"items": []})), fail("missing_items", envelope({})), fail("null_data", envelope(None)),
        fail("list_data", envelope([])), fail("zero_items", envelope({"items": 0})), fail("false_items", envelope({"items": False})),
        fail("bad_items", envelope({"items": 5})), fail("text_items", envelope({"items": "x"})),
        fail("list_payload", h.reply([1])), fail("empty_payload", h.reply([])), fail("not_json", h.html("<p>x</p>")),
        fail("http_403", h.reply({}, 403)), fail("no_response", h.FAIL), fail("bad_size", envelope({"items": [item(size="1.5")]})),
        fail("bad_promotion", envelope({"items": [item(promotion=[1])]})),
        fail("bad_factor", envelope({"items": [item(promotion={"is_active": True, "up_multiplier": "x"})]})),
        h.page_size(site()),
        connection("ok", envelope({"id": 1}), ua=None, proxy=1, timeout=9), connection("allowed", envelope({"download_allowed": True})),
        connection("bound_domain", envelope({"id": 1}), domain="https://sunnypt.top/", parser=None),
        connection("denied", envelope({"download_allowed": False})), connection("no_key", h.reply({"code": 401, "msg": "缺少 Key"}), apikey=None),
        connection("business", h.reply({"code": 1})), connection("null_data", envelope(None, msg="无数据")),
        connection("null_payload", h.reply(None)), connection("list_payload", h.reply([1])), connection("not_json", h.html("x")),
        connection("http_401", h.reply({}, 401)), connection("no_response", h.FAIL),
        h.restore("restore_missing", site(), {"site": 1, "torrent_id": "39"}),
    ]
