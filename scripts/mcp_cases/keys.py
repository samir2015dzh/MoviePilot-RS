"""``/mcp/keys`` 五个接口的请求与响应，以及每步之后 ``mcpapikey`` 表的变化。

随机编号与密钥换成按创建次序编号的占位符；时间写成与当前时刻的差（``<now+秒>``）。
"""

import json
import re
from pathlib import Path
from typing import Any

from mcp_export import load, write_ordered

NEEDS_DATABASE = True
NOW = 1772716029.0
ADMIN, USER, OTHER, DISABLED, CHANNEL, LEGACY = 1, 2, 3, 4, 5, 6
UNSET = object()
MISSING = "00000000-0000-4000-8000-00000000ffff"


def account(user_id: int, name: str, **extra: Any) -> dict[str, Any]:
    return {"id": user_id, "name": name, "account_type": "local", "is_active": True, "is_superuser": False,
            "identity": f"{user_id:032x}", **extra}


USERS = [account(ADMIN, "admin", is_superuser=True), account(USER, "user"), account(OTHER, "other"), account(DISABLED, "disabled", is_active=False),
         account(CHANNEL, "channel", account_type="channel", is_superuser=True), account(LEGACY, "legacy", identity="legacy-identity")]


def http(user: int, method: str, path: str, body: Any = UNSET, **extra: Any) -> dict[str, Any]:
    return {"http": {"user": user, "method": method, "path": f"/mcp/keys{path}", **({} if body is UNSET else {"body": body}), **extra}}


def new(user: int = USER, name: Any = "客户端", **extra: Any) -> dict[str, Any]:
    return http(user, "POST", "", {"name": name, **extra})


def seed(user_id: int, number: int, *, owner: str | None = None, expires: float | None = None, scopes: str | None = None,
         operations: str | None = None, used: float | None = None) -> dict[str, Any]:
    """直接写入一行（时间是相对当前时刻的秒数）；编号固定为 ``…-seed<number>``。"""
    return {"seed": {"user_id": user_id, "owner": owner or f"{user_id:032x}", "key_id": f"00000000-0000-4000-9000-{number:012d}",
                     "expires_at": expires, "scopes": scopes, "operations": operations, "last_used_at": used}}


def sql(text: str) -> dict[str, Any]:
    return {"sql": text}


def scenarios() -> dict[str, list[dict[str, Any]]]:
    create = [
        http(USER, "GET", ""), new(), new(name="  前后空白\u3000"), new(name="名" * 64), new(name="名" * 65), new(name=""), new(name="   "),
        new(name=" " + "名" * 64), new(name=None), new(name=1), http(USER, "POST", "", {}), http(USER, "POST", "", []), http(USER, "POST", ""),
        http(USER, "POST", "", raw="{"), http(USER, "POST", "", raw="null"), new(expires_in_days=1), new(expires_in_days=3650), new(expires_in_days="30"),
        new(expires_in_days=0), new(expires_in_days=3651), new(expires_in_days=-1), new(expires_in_days=1.5), new(expires_in_days=True), new(expires_in_days=None),
        new(expires_in_days="x"), new(read_only=True), new(read_only="yes"), new(read_only=None), new(read_only="maybe"),
        new(owner="x"), new(secret="x", key_id=MISSING, user_id=1), http(USER, "GET", ""), http(USER, "GET", "?page=1"), http(USER, "GET", "?page=2&count=3"),
        http(USER, "GET", "?count=0"), http(USER, "GET", "?count=201&page=x"),
    ]
    constraints = [
        new(scopes=["manage", "search", "manage"]), new(scopes=[]), new(scopes=None), new(scopes=["admin"]), new(scopes=["search", 1, None]),
        new(scopes="search"), new(scopes=["SEARCH"]), new(operations=["media.search", "subscription.*", " Media.Search "]), new(operations=[]), new(operations=["", "  "]),
        new(operations=["*"]), new(operations=["media.*.x"]), new(operations=["media..x"]), new(operations=[".media"]), new(operations=["media.*,download.add"]),
        new(operations=["1media"]), new(operations=["media-search"]), new(operations=["x" * 80 + "!"]), new(operations=["媒体"]), new(operations=["media\nsearch"]),
        new(operations=[1]), new(operations="media.search"), new(operations=["media.search", None]), new(operations=[f"op{i}" for i in range(200)]),
        new(operations=[f"op{i}" for i in range(201)]), new(operations=["a"] * 201), new(operations=[1] * 201), new(read_only=True, scopes=["subscribe"], operations=["b", "a", "a_1.b2.*"]),
        http(USER, "GET", ""),
    ]
    revoke = [
        new(), new(name="第二把"), new(OTHER, "别人的"), http(USER, "DELETE", "/{key:3}"), http(USER, "DELETE", "/{key:1}"), http(USER, "DELETE", "/{key:1}"),
        http(USER, "DELETE", "/{KEY:2}"), http(USER, "DELETE", f"/{MISSING}"), http(USER, "DELETE", "/x"), http(USER, "DELETE", "/1234"), http(USER, "DELETE", "/%20"),
        http(USER, "DELETE", "/" + "0" * 31), http(USER, "DELETE", "/00000000-0000-0000-000000000000"), http(USER, "DELETE", "/0-0-0-0-0"),
        http(USER, "DELETE", "/%7B{key:3}%7D"), http(USER, "DELETE", "/urn:uuid:{key:3}"), http(USER, "DELETE", "/%C3%A9"), http(USER, "DELETE", "/urn:uuid:zz"),
        http(OTHER, "DELETE", "/%7B{key:3}%7D"), http(OTHER, "GET", ""),
    ]
    admin = [
        new(), new(OTHER, "别人的"), new(ADMIN, "管理员的"), http(ADMIN, "GET", f"/users/{USER}"), http(ADMIN, "GET", f"/users/{USER}?page=1&count=1"), http(ADMIN, "GET", "/users/77"),
        http(ADMIN, "GET", "/users/x"), http(ADMIN, "GET", f"/users/{DISABLED}"), http(ADMIN, "GET", f"/users/{LEGACY}"), http(USER, "GET", f"/users/{USER}"),
        http(USER, "GET", "/users/x"), http(USER, "DELETE", f"/users/{OTHER}/{{key:2}}"), http(ADMIN, "DELETE", f"/users/{USER}/{{key:2}}"), http(ADMIN, "DELETE", f"/users/{OTHER}/{{key:2}}"),
        http(ADMIN, "DELETE", f"/users/{OTHER}/{{key:2}}"), http(ADMIN, "DELETE", "/users/77/{key:1}"), http(ADMIN, "DELETE", "/users/x/y"), http(ADMIN, "DELETE", f"/users/{USER}/y"),
        http(ADMIN, "DELETE", f"/users/{LEGACY}/{{key:1}}"), seed(DISABLED, 1), http(ADMIN, "GET", f"/users/{DISABLED}"), http(ADMIN, "DELETE", f"/users/{DISABLED}/00000000-0000-4000-9000-000000000001"),
        http(ADMIN, "GET", ""),
    ]
    accounts = [
        *[http(user, method, path) for user in (CHANNEL, DISABLED, LEGACY) for method, path in (("GET", ""), ("DELETE", f"/{MISSING}"), ("DELETE", "/x"))],
        new(CHANNEL), new(DISABLED), new(LEGACY), http(CHANNEL, "GET", f"/users/{USER}"), http(CHANNEL, "DELETE", f"/users/{USER}/{MISSING}"),
        new(), sql(f"UPDATE \"user\" SET notification_identity = '{'f' * 32}' WHERE id = {USER}"), http(USER, "GET", ""), http(ADMIN, "GET", f"/users/{USER}"),
        http(USER, "DELETE", "/{key:1}"), new(name="新身份"), http(USER, "GET", ""), sql(f'DELETE FROM "user" WHERE id = {USER}'),
    ]
    limit = [
        *[seed(USER, number) for number in range(1, 19)], seed(USER, 19, expires=-1), seed(USER, 20, expires=0), seed(USER, 21, owner="e" * 32), seed(OTHER, 22, expires=-5),
        http(USER, "GET", "?count=3"), new(expires_in_days=1), new(name="第二十把"), new(name="超出"), http(USER, "GET", "?count=1"), http(USER, "DELETE", "/{key:1}"), new(name="腾出名额"), new(name="又满了"),
        new(OTHER, "他人不受影响"),
    ]
    stored = [
        seed(USER, 1, scopes="manage, search,unknown", operations="b, A ,b"), seed(USER, 2, scopes="", operations=""), seed(USER, 3, scopes="unknown", operations="bad!"),
        seed(USER, 4, operations=" , "), seed(USER, 5, operations=",".join(f"op{i}" for i in range(201))), seed(USER, 6, expires=-1, used=-10.5), seed(USER, 7, expires=3600.25, used=-1),
        http(USER, "GET", ""),
    ]
    return {"create": create, "constraints": constraints, "revoke": revoke, "admin": admin, "accounts": accounts, "limit": limit, "stored": stored}


ROWS = ("SELECT key_id, user_id, owner, name, key_prefix, secret_digest, read_only, scopes, operations, created_at, expires_at, last_used_at "
        "FROM mcpapikey ORDER BY id")


def export(payload: dict[str, Any]) -> dict[str, Any]:  # noqa: C901, PLR0915
    transfer = load("export_user_contract").transfer
    transfer._bootstrap(payload["python_repo"], {})  # noqa: SLF001
    import hashlib  # noqa: PLC0415
    from functools import partial  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415
    from uuid import UUID  # noqa: PLC0415

    from fastapi import FastAPI, HTTPException, Request  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415
    from sqlalchemy import text  # noqa: PLC0415

    from app import factory as app_factory  # noqa: PLC0415
    from app.api.dependencies import auth as auth_deps  # noqa: PLC0415
    from app.api.dependencies.mcpkey import get_mcp_key_service  # noqa: PLC0415
    from app.api.endpoints import mcpkey as endpoint  # noqa: PLC0415
    from app.api.response import ResponseAPIRoute  # noqa: PLC0415
    from app.application.security import mcpkey as service_module  # noqa: PLC0415
    from app.db.adapters.mcpkey import mcp_key_scope  # noqa: PLC0415
    from app.db.adapters.user import SqlAlchemyUserRepository  # noqa: PLC0415
    from app.db.session import SessionFactory  # noqa: PLC0415

    clock = {"now": NOW}
    created: list[str] = []

    def uuid4() -> UUID:
        return UUID(f"00000000-0000-4000-8000-{len(created) + 1:012d}")

    def token_urlsafe(size: int) -> str:
        assert size == 32  # noqa: PLR2004
        created.append(f"{len(created) + 1:043d}")
        return created[-1]

    service_module.uuid4 = uuid4  # type: ignore[assignment]
    service_module.secrets = SimpleNamespace(token_urlsafe=token_urlsafe)  # type: ignore[assignment]
    service = service_module.McpKeyAuthService(partial(mcp_key_scope, SessionFactory), clock=lambda: clock["now"])

    def principal(request):  # type: ignore[no-untyped-def]  # noqa: ANN001, ANN202
        with SessionFactory() as db:
            return SqlAlchemyUserRepository(db).get_by_id(int(request.headers["x-contract-user"]))

    principal.__annotations__ = {"request": Request}
    app = FastAPI()
    app.add_exception_handler(HTTPException, app_factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, app_factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, app_factory.localized_unhandled_exception_handler)
    app.router.route_class = ResponseAPIRoute
    app.include_router(endpoint.router, prefix="/api/v1/mcp/keys")
    app.dependency_overrides.update({auth_deps.get_current_user: principal, get_mcp_key_service: lambda: service})
    client = TestClient(app, raise_server_exceptions=False)

    def secret_of(number: int) -> str:
        return f"mpm_00000000-0000-4000-8000-{number:012d}.{number:043d}"

    def normalize(value: Any, name: str = "") -> Any:
        if isinstance(value, dict):
            return {key: normalize(item, key) for key, item in value.items()}
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if name.endswith("_at") and value is not None:
            return f"<now{value - clock['now']:+.2f}>"
        if name == "secret_digest":
            numbers = [n for n in range(1, len(created) + 1) if hashlib.sha256(secret_of(n).encode()).hexdigest() == value]
            return f"<digest-{numbers[0]}>" if numbers else value
        if isinstance(value, str):
            for number in range(1, len(created) + 1):
                value = value.replace(secret_of(number), f"<secret-{number}>")
            value = re.sub(r"00000000-0000-4000-8000-0{9}(\d{3})", lambda found: f"<key-{int(found[1])}>", value)
            return value.replace("mpm_00000000...", "<prefix>")
        return value

    def resolve(path: str) -> str:
        def replace(found: re.Match[str]) -> str:
            key = f"00000000-0000-4000-8000-{int(found[2]):012d}"
            return key.upper() if found[1] == "KEY" else key

        return re.sub(r"\{(key|KEY):(\d+)\}", replace, path)

    def request(step: dict[str, Any]) -> dict[str, Any]:
        kwargs: dict[str, Any] = {"headers": {"x-contract-user": str(step["user"])}}
        if "raw" in step or "body" in step:
            kwargs["content"] = (step["raw"] if "raw" in step else json.dumps(step["body"], ensure_ascii=False)).encode()
            kwargs["headers"]["content-type"] = "application/json"
        response = client.request(step["method"], "/api/v1" + resolve(step["path"]), **kwargs)
        kept = ("cache-control", "pragma", "vary", "www-authenticate", "x-total-count", "x-result-count", "x-page", "x-page-size")
        return {"status": response.status_code, "headers": {name: response.headers[name] for name in kept if name in response.headers},
                "json": normalize(response.json())}

    def rows() -> list[dict[str, Any]]:
        with SessionFactory() as db:
            return [normalize(dict(row._mapping)) for row in db.execute(text(ROWS))]  # noqa: SLF001

    out = []
    for name, steps in scenarios().items():
        created.clear()
        clock["now"] = NOW
        with SessionFactory() as db:
            db.execute(text('TRUNCATE "user", mcpapikey RESTART IDENTITY CASCADE'))
            for user in USERS:
                db.execute(text('INSERT INTO "user" (id, name, account_type, is_active, is_superuser, avatar, is_otp, permissions, settings, notification_identity) '
                                "OVERRIDING SYSTEM VALUE VALUES (:id, :name, :account_type, :is_active, :is_superuser, '', FALSE, '{}', '{}', :identity)"), user)
            db.commit()
        previous: Any = []
        done = []
        for step in steps:
            result = None
            if "http" in step:
                result = request(step["http"])
            elif "sql" in step:
                with SessionFactory() as db:
                    db.execute(text(step["sql"]))
                    db.commit()
            else:
                given = step["seed"]
                times = {key: clock["now"] + given[key] if given[key] is not None else None for key in ("expires_at", "last_used_at")}
                with SessionFactory() as db:
                    db.execute(text("INSERT INTO mcpapikey (key_id, user_id, owner, name, key_prefix, secret_digest, read_only, scopes, operations, created_at, expires_at, last_used_at) "
                                    "VALUES (:key_id, :user_id, :owner, 'seed', 'mpm_seed...', 'seed', FALSE, :scopes, :operations, :created_at, :expires_at, :last_used_at)"),
                               {**given, **times, "created_at": clock["now"] - 100})
                    db.commit()
            current = rows()
            done.append({**step, **({"result": result} if result else {}), **({"rows": current} if current != previous else {})})
            previous = current
        out.append({"name": name, "steps": done})
    return {"users": USERS, "scenarios": out}


def write(folder: Path, meta: dict[str, Any], document: dict[str, Any]) -> bool:
    """请求体的字段顺序决定错误的次序，不能排序。"""
    write_ordered(folder / "keys.json", {"meta": meta, **document})
    return True


def summary(document: dict[str, Any]) -> dict[str, Any]:
    steps = [step for scenario in document["scenarios"] for step in scenario["steps"]]
    return {"scenarios": len(document["scenarios"]), "requests": sum("http" in step for step in steps)}
