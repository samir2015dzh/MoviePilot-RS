"""``database_operation``：直接调用 Python 版 ``mp-db.py`` 的词法检查与执行入口，数据库换成一次性库。"""

import contextlib
import io
import json
from pathlib import Path
from typing import Any

from mcp_export import load, write_ordered

NEEDS_DATABASE = True

SEEDS = [
    "CREATE TABLE systemconfig (id serial PRIMARY KEY, key varchar NOT NULL, value text)",
    "INSERT INTO systemconfig (key, value) VALUES ('Downloaders', 'secret-marker'), ('Other', 'secret-marker')",
    "CREATE TABLE sample (id serial PRIMARY KEY, name varchar(20) NOT NULL DEFAULT 'x', note text, flag boolean, size bigint, "
    "score double precision, ratio real, price numeric(10, 2), data json, extra jsonb, at timestamp, zoned timestamptz, day date, "
    "clock time, tags text[], counts integer[][], ref uuid)",
    "INSERT INTO sample (name, note, flag, size, score, ratio, price, data, extra, at, day, clock, tags, counts, ref) VALUES "
    "('甲', '行\n二', true, 9007199254740993, 1, 0.5, 1.50, '{\"b\": [1, 2.0], \"a\": null}', '{\"b\":1,\"a\":\"值\"}', '2026-01-02 03:04:05', "
    "'2026-01-02', '03:04:05.25', ARRAY['x', 'a,\"b', NULL], '{{1,2},{3,NULL}}', '00000000-0000-4000-8000-000000000001'), "
    "('乙', NULL, false, NULL, 1e300, NULL, NULL, NULL, NULL, '2026-01-02 03:04:05.5', NULL, NULL, '{}', NULL, NULL)",
    "CREATE VIEW sample_view AS SELECT id, name FROM sample",
]

LEXICAL = [
    "SELECT 1", " select 1 ; ", "SELECT 1; -- 尾注", "SELECT 1;;", "SELECT 1; SELECT 2", "SELECT ';'", "SELECT 'it''s; ok'", "SELECT E'a\\';b'",
    "SELECT E'a\\'; DROP TABLE x; --'", "SELECT type'a\\'; SELECT 2 --'", "SELECT $$;$$", "SELECT $tag$ ; $tag$ ;", "SELECT $1", "SELECT $1$;$1$",
    "SELECT $a", "SELECT $$ 未闭合", "SELECT 'x", 'SELECT "x', "SELECT /* 注释 ; */ 1", "SELECT /* 嵌套 /* ; */ ; */ 1", "SELECT /* 未闭合", "-- 只有注释",
    "/* */", "", "   ", ";", ";;", "-- 注\nSELECT 1", "WITH a AS (SELECT 1) SELECT * FROM a", "WITH a AS (DELETE FROM x RETURNING *) SELECT * FROM a",
    "EXPLAIN SELECT 1", "EXPLAIN ANALYZE DELETE FROM x", "SELECT 'delete'", 'SELECT "delete" FROM x', "SELECT updated FROM x", "SELECT replace(a, 'b', 'c') FROM x",
    "INSERT INTO x VALUES (1)", "update x set a = 1", "DROP TABLE x", "VACUUM", "VALUES (1)", "TABLE x", "SHOW all", "SELECT * FROM systemconfig",
    'SELECT * FROM "systemconfig"', "SELECT * FROM public.SystemConfig", "SELECT * FROM `systemconfig`", "SELECT 'systemconfig'", "SELECT 1 -- systemconfig",
    "SELECT * FROM systemconfig_old", "SELECT * FROM x LIMIT 5", "SELECT * FROM x limit  5", "SELECT * FROM x LIMIT ALL", "SELECT * FROM x -- LIMIT 5",
    "SELECT 'limit 5' FROM x", "(SELECT 1)", "SELECT(1)", "SELECTED", "select\u30001", "\u3000SELECT 1\u3000;", "SELECT ARRAY[1;2]", "SELECT a[1] FROM x",
    "SELECT * FROM x FETCH FIRST 5 ROWS ONLY",
]


def query(sql: str, **options: Any) -> dict[str, Any]:
    return {"query": {"sql": sql, **options}}


def change(sql: str, **options: Any) -> dict[str, Any]:
    return {"write": {"sql": sql, **options}}


STEPS = [
    {"tables": {}}, {"schema": {"table": "sample"}}, {"schema": {"table": "sample_view"}}, {"schema": {"table": "systemconfig"}}, {"schema": {"table": "missing"}},
    query("SELECT * FROM sample ORDER BY id"), query("SELECT id FROM sample ORDER BY id", limit=1), query("SELECT id FROM sample ORDER BY id LIMIT 2", limit=1),
    query("SELECT id FROM sample WHERE false"), query("SELECT 1 AS a, 2 AS a"), query("SELECT 1, 2"), query("SELECT 1, 'x'"), query("SELECT count(*) FROM sample;"),
    query("WITH a AS (SELECT generate_series(1, 3) AS n) SELECT n FROM a", limit=1), query("SELECT now() IS NOT NULL AS ok"), query("SELECT NULL AS empty"),
    query("SELECT 1.5 AS a, 1e0::float8 AS b, 2::numeric AS c, '1'::text AS d, 'x'::name AS e, 1::oid AS f"),
    query("SELECT TIMESTAMPTZ '2026-01-02 03:04:05.5+00' AT TIME ZONE 'UTC' AS a, DATE '2026-01-02' AS b, TIME '03:04:05' AS c"),
    query("SELECT ARRAY[1.5, 2.0]::float8[] AS a, ARRAY[true, NULL] AS b, ARRAY['x'] AS c"), query("SELECT '[1, {\"a\": 1.0}]'::json AS a, '\"x\"'::jsonb AS b"),
    query("SELECT row_to_json(s) AS a FROM (SELECT 1 AS x, '值' AS y) s"),
    query("SELECT * FROM missing"), query("SELECT missing FROM sample"), query("SELEC 1"), query("SELECT 1 +"), query("SELECT 1/0"), query("SELECT 1; SELECT 2"), query("; "),
    query("SELECT * FROM systemconfig"), query("SELECT key FROM systemconfig ORDER BY id", show_secrets=True), query("DELETE FROM sample"), query("DELETE FROM sample WHERE id = 99", write=True),
    change("INSERT INTO sample (name) VALUES ('丙'), ('丁')"), change("UPDATE sample SET note = 'n' WHERE id > 1"), change("UPDATE sample SET note = 'n' WHERE id > 1 RETURNING id"),
    change("UPDATE sample SET note = 'n' WHERE false RETURNING id"), change("DELETE FROM sample WHERE id = 99"), change("CREATE TABLE extra (id integer)"), change("ALTER TABLE extra ADD COLUMN b text"),
    change("CREATE TABLE copied AS SELECT id FROM sample"), change("DROP TABLE copied"), change("TRUNCATE extra"), change("SELECT count(*) FROM extra"), change("VACUUM extra"),
    change("INSERT INTO extra VALUES (1); INSERT INTO extra VALUES (2)"), change("INSERT INTO sample (id, name) VALUES (1, 'x')"), change("DELETE FROM systemconfig WHERE key = 'Other'"),
    change("DELETE FROM systemconfig WHERE key = 'Other'", show_secrets=True), change("COMMENT ON TABLE extra IS 'x'"), change("SET search_path TO public"), query("SELECT id, name, note FROM sample ORDER BY id"),
    query("SELECT id, b FROM extra"), {"tables": {}},
]


def export(payload: dict[str, Any]) -> dict[str, Any]:
    from sqlalchemy import create_engine

    root = Path(payload["python_repo"])
    module = load("mp-db", root / "skills/database-operation/scripts")
    # 导出环境没有 psycopg 3 时，脚本自己会退回 psycopg2；两者对这里用到的类型给出同样的文本
    url = module._sync_postgres_url(payload["db_url"].replace("postgresql+asyncpg://", "postgresql://", 1))  # noqa: SLF001
    engine = create_engine(url)
    with engine.begin() as connection:
        # 一次性库里已有全部业务表，换成只含样例表的空模式
        for statement in ["DROP SCHEMA public CASCADE", "CREATE SCHEMA public", *SEEDS]:
            connection.exec_driver_sql(statement)
    module._build_engine = lambda: engine  # noqa: SLF001

    lexical = []
    for sql in LEXICAL:
        normalized = module._normalize_sql(sql)  # noqa: SLF001
        supported = [module._is_supported_statement(normalized, write, show_secrets=secrets) for write in (False, True) for secrets in (False, True)]  # noqa: SLF001
        lexical.append({"sql": sql, "normalized": normalized, "supported": supported, "limited": module._append_limit(normalized, 100)})  # noqa: SLF001

    steps = []
    for step in STEPS:
        ((action, options),) = step.items()
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                if action == "tables":
                    module.list_tables()
                elif action == "schema":
                    module.show_schema(options["table"])
                else:
                    module.run_query(options["sql"], limit=0 if action == "write" else options.get("limit", 100),
                                     allow_write=action == "write" or options.get("write", False), show_secrets=options.get("show_secrets", False))
            except Exception as error:  # noqa: BLE001 脚本里未捕获的异常：Python 版把整段调用栈返回给调用方
                err.write(f"<调用栈> {type(error).__name__}")
        if err.getvalue():
            # 数据库错误带驱动与 SQLAlchemy 的附加说明，只保留第一行
            result = {"success": False, "error": "database_operation_failed", "message": err.getvalue().strip().splitlines()[0].replace("psycopg2.", "psycopg.")}
        else:
            result = json.loads(out.getvalue())
        steps.append({**step, "result": result})
    engine.dispose()
    return {"seeds": SEEDS, "lexical": lexical, "steps": steps}


def summary(document: dict[str, Any]) -> dict[str, int]:
    return {"lexical": len(document["lexical"]), "steps": len(document["steps"])}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    write_ordered(folder / "database.json", {"meta": meta, **document})
    return True
