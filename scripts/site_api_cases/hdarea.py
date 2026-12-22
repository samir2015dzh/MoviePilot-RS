"""高清视界：REST API、换票与限流。"""

PARSER = "HDArea"


def scenarios(h):  # noqa: C901
    categories = {"movie": [{"id": 401}, {"id": "300"}], "tv": [{"id": 402}, {"id": 300}]}

    def site(**overrides):
        return h.site(PARSER, name="高清视界", **{"category": categories, "apikey": " area-key ", **overrides})

    def item(**overrides):
        return {"id": 11, "name": "Movie.One", "small_descr": "副标题", "detail_url": "/details.php?id=11", "category_id": 401,
                "added": "2026-01-02 03:04:05", "size": "2147483648", "seeders": 3, "leechers": 1, "times_completed": 9,
                "download_volume_factor": 1, "upload_volume_factor": 1, "promotion_until": "2026-02-01T00:00:00+08:00",
                "tags": ["中字"], "imdb_id": "tt1234567", "douban_id": 99, **overrides}

    def page(items, number=0, **pagination):
        return h.reply({"success": True, "code": 0, "data": {"items": items, "pagination": {
            "page": number, "has_more": True, **pagination}}})

    bare = {"id": "12", "name": "Bare", "size": 0}
    ok = page([
        item(), bare, item(id=13, category_id=402, download_volume_factor=0, imdb_id=None),
        item(id=14, category_id=300, upload_volume_factor="2.0", imdb_id="x", douban_id="0"),
        item(id=15, category_id=999, download_volume_factor="0.5", promotion_until=None, detail_url=None, tags=None)])

    def one(label, /, **overrides):
        return h.search(label, site(), page([item(**overrides)]))

    def failure(name, payload, status=200):
        return h.search(name, site(), h.reply(payload, status))

    params = {"protocol": "HDArea", "header": {"X-API-Key": "area-key"}, "json": {"id": 11}, "result_base_url": "https://pt.example.org"}

    def link(name, data, status=200, **overrides):
        return h.download(name, {**params, **overrides}, status, {"success": True, "code": 0, "data": data})

    limited = h.reply({"success": False, "code": 429, "message": "请 30 秒后重试"}, 429)
    profile = h.reply({"success": True, "code": 0, "data": {"id": 1, "enabled": True}})
    detail = {"page_url": h.BASE + "details.php?id=11", "enclosure": None}
    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1, timeout=40), page([item()], 2), keyword=" 流浪 ", page=2),
        h.search("imdb", site(), page([]), keyword="tt1234567"), h.search("movie", site(), page([]), keyword="x", mtype="movie"),
        h.search("tv", site(), page([]), mtype="tv"), h.search("cat", site(), page([]), mtype="tv", cat="401,402"),
        h.search("no_categories", site(category=None), page([item()]), mtype="movie"),
        h.search("defaults", h.site(PARSER, name=None, domain=None, apikey="k"), page([item()])),
        h.search("api_url", site(api_url="https://api.example.net/v1/"), page([item()], has_more="yes")),
        h.search("no_key", site(apikey=" "), ok), h.search("wrong_page", site(), page([], 3)),
        one("bad_id", id=0), one("float_id", id=1.0), one("bool_id", id=True), one("no_title", name=" "), one("null_seeders", seeders=None),
        one("negative_factor", download_volume_factor=-1), one("text_factor", upload_volume_factor="x"), one("bool_factor", upload_volume_factor=True),
        one("nan_factor", upload_volume_factor="nan"), one("null_size", size=None), one("padded_size", size="01"),
        one("absolute_url", detail_url="https://other.example.net/x"),
        h.search("bad_item", site(), page(["x"])), failure("bad_items", {"success": True, "code": 0, "data": {"items": {}, "pagination": {}}}),
        failure("http_401", {}, 401), failure("code_401", {"code": 401, "success": False}), failure("http_403", {"message": "ip area-key"}, 403),
        failure("code_403", {"code": "403"}), failure("http_500", {"message": "a  b\nc"}, 500), failure("http_502", None, 502),
        failure("business", {"success": False, "code": 1, "message": "失败" * 200}), failure("no_success", {"code": 0, "data": {}}),
        failure("no_data", {"success": True, "code": 0}), failure("list_body", []), h.search("not_json", site(), h.html("x")),
        h.search("no_response", site(), h.FAIL), h.calls("rate_limited", site(), [limited], [{}, {}]),
        h.calls("rate_default", site(), [h.reply({}, 429)], [{}, {}]), h.calls("own_limit", site(limit_interval=600, limit_count=1), [page([])], [{}, {}]),
        h.page_size(site()), h.connection("ok", site(), profile), h.connection("proxy", site(proxy=1, ua=None), profile),
        h.connection("disabled", site(), h.reply({"success": True, "code": 0, "data": {"id": 1, "enabled": False}})),
        h.connection("bad_id", site(), h.reply({"success": True, "code": 0, "data": {}})), h.connection("http_401", site(), h.reply({}, 401)),
        h.connection("not_json", site(), h.html("x")), h.connection("no_response", site(), h.FAIL), h.connection("no_key", site(apikey=None)),
        h.connection("rate_limited", site(), limited, times=2),
        h.connection("own_limit", site(limit_interval=600, limit_count=1), profile, times=2),
        link("full_url", {"download_url": "https://pt.example.org/download.php?id=11&dl_token=t"}),
        link("relative_url", {"download_url": "/download.php?id=11&dl_token=t"}), link("token", {"dl_token": "a/b c+"}),
        link("empty_url", {"download_url": "", "dl_token": "t"}), link("no_url", {}), link("bad_token", {"dl_token": 5}),
        link("number_url", {"download_url": 5}), link("other_origin", {"download_url": "https://other.example.net/download.php?id=11"}),
        link("http_origin", {"download_url": "http://pt.example.org/download.php?id=11"}),
        link("other_id", {"download_url": "/download.php?id=12"}), link("two_ids", {"download_url": "/download.php?id=11&id=11"}),
        link("userinfo", {"download_url": "https://a:b@pt.example.org/download.php?id=11"}),
        link("long_url", {"download_url": "/download.php?id=11&x=" + "a" * 2100}), link("space_url", {"download_url": "/download.php?id=11&x=a b"}),
        link("no_params", {"dl_token": "t"}, header=None, json=None, result_base_url=None), link("no_status", {}, None),
        h.download("rejected", params, 403, {"message": "no area-key"}), h.download("null_payload", params, 200, None),
        h.restore("restore", site(), detail), h.restore("restore_proxy", site(proxy=1, ua=None), detail),
        h.restore("restore_no_key", site(apikey=None), detail), h.restore("restore_unknown", site(), {"enclosure": None}),
    ]
