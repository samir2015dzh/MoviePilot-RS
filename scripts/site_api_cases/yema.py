"""YemaPT：开放 API，多个分类逐个查询后合并。"""

PARSER = "Yema"


def scenarios(h):
    def site(**overrides):
        return {**h.site(PARSER, name="Yema 样例"), "apikey": "synthetic-yema-key", **overrides}

    def item(**overrides):
        return {"id": 11, "showName": "Movie.One.2026.1080p", "shortDesc": "副标题", "listingTime": "2026-01-01T08:00:00.000+00:00",
                "fileSize": 2147483648, "seedNum": 5, "leechNum": 2, "completedNum": 9, "categoryId": 4,
                "downloadPromotion": "free", "uploadPromotion": "double_upload", "downloadPromotionEndTime": "2026-01-03 08:00:00",
                "tagList": ["5", "6", "99", 7, "05", None], "hrPunishEnable": True, **overrides}

    def listing(*items):
        return h.reply({"success": True, "data": list(items)})

    ok = listing(item(), item(id=12, categoryId=5, downloadPromotion="half", uploadPromotion="one_half", tagList=None,
                              downloadPromotionEndTime=None, hrPunishEnable=0),
                 item(id=13, categoryId=99, downloadPromotion="none", uploadPromotion="none", tagList=["12", "1"]),
                 item(id=14, categoryId="4", downloadPromotion=None, uploadPromotion="other", listingTime=None, tagList="12"),
                 item(id=15, categoryId=17.0, tagList={}), item(id="16"), item(id=None), item(id=1.5), item(id=True), "跳过", None)
    down, business = h.FAIL, h.reply({"success": False, "errorMessage": "x"})
    main = "https://www.yemapt.org/"
    valid = h.reply({"success": True, "data": {"id": 1}})

    def fail(name, reply):
        return h.search(name, site(), reply)

    def connection(name, *replies, **overrides):
        return h.connection(f"connection_{name}", site(**overrides), *replies)

    return [
        h.search("browse", site(), ok), h.search("keyword", site(ua=None, proxy=1), ok, keyword="流浪 地球&x", page=2),
        h.search("imdb_movie", site(timeout=40), ok, keyword="tt1234567", mtype="movie"),
        h.search("tv_merged", site(), listing(item(id=1), item(id=2)), listing(item(id=2), item(id=3)), down, business, listing(),
                 h.reply({}, 500), mtype="tv", page=1),
        h.search("tv_all_failed", site(), *[down, business] * 3, mtype="tv"), h.search("cat", site(), ok, listing(), cat="13, 4", mtype="movie"),
        h.search("bad_cat", site(), ok, cat="4,x y"), h.search("empty_cat_part", site(), ok, cat="4,"),
        h.search("no_key", site(apikey=None), ok), h.search("trailing_slashes", site(domain="https://pt.example.org//"), ok),
        fail("empty", listing()), fail("business", business), fail("mapping_data", h.reply({"success": True, "data": {}})),
        fail("null_data", h.reply({"success": True, "data": None})), fail("list_payload", h.reply([1])), fail("null_payload", h.reply(None)),
        fail("not_json", h.html("<p>x</p>")), fail("http_500", h.reply({}, 500)), fail("no_response", down),
        fail("bad_tags", listing(item(tagList=5))),
        fail("tag_mapping", listing(item(tagList={"2": 1, "x": 2, "10": 3}))), fail("nested_tag", listing(item(tagList=["1", ["2"]]))),
        h.page_size(site()),
        connection("ok", valid, ua=None, proxy=1, timeout=9), connection("main_site", valid, domain=main),
        connection("missing_id", h.reply({"success": True, "data": {}})), connection("list_data", h.reply({"success": True, "data": [1]})),
        connection("message", h.reply({"success": False, "errorMessage": "密钥停用"})), connection("null_payload", h.reply(None)),
        connection("not_mapping", h.reply([1])), connection("not_json", h.html("x")), connection("http_401", h.reply({}, 401)),
        connection("no_response", down), connection("no_key", apikey=None),
        connection("cookie", h.reply({"success": True}), domain=main, apikey=None, proxy=1),
        connection("cookie_expired", h.reply({"success": False}), domain=main, apikey=None, cookie=None),
        connection("cookie_not_mapping", h.reply([1]), domain=main, apikey=""), connection("cookie_not_json", h.html("x"), domain=main, apikey=""),
        connection("cookie_500", h.reply({}, 500), domain=main, apikey=""), connection("cookie_down", down, domain=main, apikey=""),
        connection("key_failure_keeps_result", h.reply({}, 403), domain=main),
        h.restore("restore_missing", site(), {"site": 1, "torrent_id": "39"}),
    ]
