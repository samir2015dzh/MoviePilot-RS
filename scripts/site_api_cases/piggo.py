"""猪猪：实验室 API，目录缓存、分区标签、共享限流与换票响应。"""

PARSER = "Piggo"


def scenarios(h):  # noqa: C901, PLR0915
    def site(**overrides):
        return {**h.site(PARSER, name="猪猪样例"), "apikey": "synthetic-piggo-key", **overrides}

    def reply(data, status=200, code=0, **extra):
        return h.reply({"code": code, "data": data, "msg": "ok", **extra}, status)

    sections = [{"id": 11, "name": "电影"}, {"id": 22, "name": "剧集"}]
    categories = [{"id": 101, "section_id": 11, "name": "华语"}, {"id": "202", "section_id": "22", "name": "海外"}]

    def catalog(more=(), more_categories=(), **extra):
        return reply({"sections": [*sections, *more], "categories": [*categories, *more_categories], **extra})

    def item(**overrides):
        return {"id": 56354, "name": "The Silent Rift 2026 S01 2160p", "small_descr": "全16集", "size": 78726120572, "section_id": 22,
                "category_ids": [202], "media": {"douban": "36457187", "imdb": "TT33265527", "tmdb": "", "tmdb_kind": ""},
                "seeders": 3, "leechers": 0, "times_completed": "9", "added_at": "2026-04-21 10:26:30",
                "page_url": "https://piggo.me/detail/56354", **overrides}

    def rows(*items, **extra):
        return reply({"items": list(items), "page": 1, "per_page": 100, "pages": 1, "total_capped": False, **extra})

    def tags(*pairs):
        return [{"id": i, "name": n} for i, n in pairs]

    base, one = catalog(), rows(item())
    ambiguous = {"id": 33, "name": "纪录片"}
    music = {"id": 77, "name": "音乐 Music"}
    music_catalog = catalog([music], [{"id": 707, "section_id": 77, "name": "无损"}])
    album = item(id=90001, name="Album FLAC", section_id=77, category_ids=[707], media={})
    movies = {"id": 12, "name": "Cinema 经典"}
    limited = reply({"message": "请在 60 秒后重试"}, 429, 429)
    notice = reply({"code": "notice_unread", "notice_gate": {"title": "必读公告"}}, 403)

    def listed(name, *items, **extra):
        return h.search(name, site(), base, rows(*items, **extra))

    def filtered(name, reply_, **call):
        return h.search(name, site(), reply_, one, **{"mtype": "movie", **call})

    def keyword(name, text, **call):
        return h.search(name, site(), base, rows(), keyword=text, **call)

    def failing(name, *replies, **call):
        return h.search(name, site(), *replies, **call)

    def connection(name, *replies, **overrides):
        return h.connection(f"connection_{name}", site(**overrides), *replies)

    params = {"header": {"Authorization": "Bearer synthetic-piggo-key"}, "protocol": "Piggo", "result": "data.url"}

    def ticket(name, status, payload, params_=None):
        return h.download(f"ticket_{name}", params if params_ is None else params_, status, payload)

    def url(value):
        return {"code": 0, "data": {"url": value}}

    changes = [
        {"id": 0}, {"id": 1.5}, {"id": True}, {"id": "007"}, {"id": 56354}, {"name": ""}, {"name": None}, {"size": -1}, {"size": None},
        {"seeders": "x"}, {"leechers": None}, {"media": []}, {"category_ids": "202"}, {"category_ids": [0]}, {"small_descr": {}},
        {"page_url": []}, {"added_at": 5}, {"section_id": None}, {"tag_ids": None}, {"tag_ids": [0]}, {"media": {"imdb": {}}},
        {"media": {"imdb": "not-an-id"}}, {"media": {"imdb": 5}}, {"media": {"douban": True}}, {"media": {"tmdb": "0"}},
    ]
    bad_catalogs = {
        "missing_sections": {"categories": []}, "duplicate_section": {"sections": sections + sections[:1], "categories": []},
        "unnamed_section": {"sections": [{"id": 1}], "categories": []}, "text_section": {"sections": ["x"], "categories": []},
        "unknown_section": {"sections": sections, "categories": [{"id": 1, "section_id": 9, "name": "x"}]},
        "duplicate_category": {"sections": sections, "categories": categories[:1] * 2}, "null_categories": {"sections": [], "categories": None},
        **{f"tags_{n}": {"sections": sections, "categories": categories, "tags": value} for n, value in enumerate([
            None, {}, [{"id": 1}], [{"id": 1, "name": " "}], tags((1, "a"), (1, "b")), ["x"], [{"id": "x", "name": "a"}]])},
    }
    return [
        h.search("browse", site(), base, one), h.search("proxy_ua", site(proxy=1, ua=None, timeout=25), base, one, keyword="流浪 地球&x：二"),
        h.search("token_field", site(apikey="  ", token=" synthetic-token ", api_url="https://api.custom.test/v1/api/"), base, one),
        h.search("no_token", site(apikey=" ", token=None), base, keyword="x"),
        h.search("page", site(), base, rows(item(), page=3, pages=5), page=2),
        # 关键词
        keyword("blank_keyword", "  "), keyword("imdb", " TT1234567 "), keyword("imdb_url", "https://www.imdb.com/title/tt1234567/?ref=x"),
        keyword("douban_url", "https://movie.douban.com/subject/36457187/"), keyword("tmdb_url", "http://themoviedb.org/tv/42-some-name?language=zh"),
        keyword("tmdb_movie", "https://www.themoviedb.org/movie/42#x"), keyword("other_url", "https://example.org/title/tt1234567/"),
        keyword("bad_douban_url", "https://movie.douban.com/subject/036/"), keyword("imdb_with_text", "tt1234567 1080p"),
        # 分类与媒体类型
        filtered("movie_section", base), filtered("tv_section", base, mtype="tv"), filtered("cat", base, cat=" 202 , 303,202"),
        failing("bad_cat", base, cat="202,x"), failing("zero_cat", base, cat="0"),
        filtered("ambiguous_section", catalog([ambiguous])), filtered("music_section", music_catalog),
        filtered("category_union", catalog([movies], [{"id": 101, "section_id": 12, "name": "A"}, {"id": 105, "section_id": 12, "name": "B"}])),
        filtered("union_missing_category", catalog([movies])),
        h.search("match_by_category", site(), reply({"sections": [{"id": 22, "name": "TV"}], "categories": [
            {"id": 5, "section_id": 22, "name": "剧场版电影"}, {"id": 6, "section_id": 22, "name": "x"}]}), rows(), mtype="movie"),
        h.search("no_match", site(), reply({"sections": [{"id": 22, "name": "TV"}], "categories": []}), rows(), mtype="movie"),
        h.search("music_named_drama", site(), reply({"sections": [{"id": 5, "name": "音乐剧"}], "categories": []}), rows(item(section_id=5)),
                 mtype="tv"),
        h.search("music_dropped", site(), music_catalog, rows(item(), album, pages=2)),
        h.search("music_kept_by_cat", site(), music_catalog, rows(album), cat="707"),
        # 条目
        listed("media_types", item(id=1, media={"tmdb": 42, "tmdb_kind": "movie"}), item(id=2, media={}, section_id=11, category_ids=[101, 202]),
               item(id="3", media=None, section_id=999, category_ids=[999]), item(id=4, media={"tmdb": "7", "tmdb_kind": "x"}, category_ids=[]),
               item(id=5, media={"douban": 5, "tmdb_kind": "tv"}, page_url=None, added_at=None, small_descr=None)),
        h.search("conflicting_categories", site(), catalog([], [{"id": 9, "section_id": 22, "name": "电影"}]),
                 rows(item(media={}, category_ids=[202, 9]), item(id=2, media={}, category_ids=[9]))),
        listed("bare_item", {"id": 9, "name": " Bare ", "size": "0"}), listed("empty"),
        *[listed(f"bad_item_{n}", item(id=56354), item(**{"id": 56355, **change})) for n, change in enumerate(changes)],
        failing("text_item", base, reply({"items": ["x"]})), failing("missing_items", base, reply({})),
        failing("too_many_items", base, rows(*[{"id": n, "name": "x", "size": 1} for n in range(1, 102)])),
        # 分页
        listed("capped_boundary", item(), total_capped=True), listed("capped_more", item(), total_capped=True, pages="2"),
        listed("bad_capped", item(), total_capped=1), listed("wrong_page", item(), page=2), listed("bad_page", item(), page="x"),
        listed("bad_pages", item(), pages=None), failing("no_pages", base, reply({"items": [item()]})),
        # 标签
        h.search("section_tags", site(), catalog(tags=tags((4, "全站"))), rows(
            item(tag_ids=[4, "5", 4, 999]), item(id=2, section_id=11, category_ids=[101], tag_ids=[4]), item(id=3, tag_ids=[])),
            reply({"tags": tags((4, " 国语 "), (5, "双语"))}), reply({"tags": tags((4, "电影标签"))})),
        h.calls("section_tags_cached", site(), [base, rows(item(tag_ids=[4])), reply({"tags": tags((4, "国语"))}), rows(item(tag_ids=[4]))],
                [{}, {"keyword": "x"}]),
        h.search("global_tags", site(), catalog(tags=tags((4, "全站"))), rows({"id": 9, "name": "x", "size": 1, "tag_ids": [4]})),
        h.search("section_without_tags", site(), base, rows(item(tag_ids=[4])), reply({})),
        h.calls("bad_section_tags", site(), [base, rows(item(tag_ids=[4])), reply({"tags": None}), rows(item())], [{}, {}]),
        h.calls("section_tags_failed", site(), [base, rows(item(tag_ids=[4])), reply({}, 500, 500), base, one], [{}, {}]),
        # 目录与缓存
        *[failing(f"catalog_{name}", reply(data)) for name, data in bad_catalogs.items()],
        h.calls("catalog_cached", site(), [base, one, one], [{}, {"mtype": "tv"}]),
        h.calls("catalog_dropped_after_error", site(), [base, reply({}, 200, 422), base, one], [{}, {}]),
        h.calls("catalog_kept_after_no_response", site(), [base, h.FAIL, one], [{}, {}]),
        # 失败与限流
        failing("catalog_down", h.FAIL), failing("catalog_not_json", h.html("<p>x</p>")), failing("waf_401", h.html("x", 401)),
        failing("notice", notice), failing("notice_code", reply({}, 200, "notice_unread")), failing("notice_no_gate", reply(
            {"code": "notice_unread", "notice_gate": "x"})), failing("inner_code", reply({"code": 7, "message": " 参数  无效 "})),
        failing("echoed_token", reply({"message": "synthetic-piggo-key 参数无效"}, 422, 422)), failing("list_data", reply([])),
        failing("long_error", reply({"message": "错" * 400}, 500, 500)), failing("message_field", h.reply({"code": 5, "message": "外层"})),
        h.calls("rate_limited", site(), [base, limited, base, one], [{}, {}]), h.calls("waf_429", site(), [h.html("x", 429), base], [{}, {}]),
        h.calls("local_limit", site(limit_interval=3600, limit_count=3), [base, one, one, one], [{}, {}, {}]),
        h.page_size(site()),
        # 连接检测
        connection("ok", reply({"user": {"id": 42}}), proxy=1, timeout=25), connection("no_token", apikey=None),
        connection("bound_domain", reply({"user": {"id": 42}}), domain="https://piggo.me/", parser=None),
        connection("disabled", reply({"user": {"id": 42, "enabled": False}})),
        connection("no_download", reply({"user": {"id": 42, "download_allowed": False}})), connection("bad_id", reply({"user": {"id": 0}})),
        connection("bad_user", reply({"user": []})), connection("unauthorized", reply({}, 401, 401)), connection("notice", notice),
        connection("not_json", h.html("x")), connection("no_response", h.FAIL),
        h.connection("connection_rate_limited", site(), limited, times=2),
        # 换票
        ticket("ok", 200, url(" https://piggo.me/dl/1?sign=x ")), ticket("no_response", None, None), ticket("missing", 200, url(None)),
        ticket("relative", 200, url("/dl/1")), ticket("magnet", 200, url("magnet:?xt=urn:btih:a")), ticket("userinfo", 200, url("https://u:p@piggo.me/x")),
        ticket("empty_userinfo", 200, url("https://@piggo.me/x")), ticket("bad_port", 200, url("https://piggo.me:99999/x")),
        ticket("too_long", 200, url("https://piggo.me/" + "x" * 2048)), ticket("notice", 200, {"code": 0, "data": {
            "code": "notice_unread", "notice_gate": {"title": "公告"}, "url": "https://piggo.me/dl/1"}}),
        ticket("error_with_url", 500, url("https://piggo.me/dl/1")), ticket("rate_limited", 429, {"code": 429, "data": {"message": "请在 60 秒后重试"}}),
        ticket("not_json", 200, None), ticket("echoed_token", 422, {"code": 422, "data": {"message": "synthetic-piggo-key 无效"}}),
        ticket("no_header", 401, None, {"protocol": "Piggo"}),
        # 恢复候选
        h.restore("restore", site(proxy=1), {"site": 1, "site_name": "猪猪样例", "page_url": "https://pt.example.org/detail/56354"}),
        h.restore("restore_torrent_id", site(apikey="rotated-key"), {"site": 1, "torrent_id": "39", "enclosure": "https://old.example/x"}),
        h.restore("restore_no_token", site(apikey=None), {"site": 1, "torrent_id": "39", "enclosure": "https://old.example/x"}),
        h.restore("restore_bad_id", site(), {"site": 1, "torrent_id": "039x"}),
    ]
