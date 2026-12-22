#!/usr/bin/env python3
r"""
从 Python 版导出站点用户数据解析契约（工单 #68）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓：

    /path/to/MoviePilot/.venv/bin/python scripts/export_site_userdata_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/site_userdata \
        --pg-url postgresql://postgres@127.0.0.1:55432/postgres [--only nexus_php,mtorrent]

用例在 ``scripts/site_userdata_cases/<名称>.py``，每个文件提供 ``scenarios(h)``，``h`` 为本文件的 :class:`Helper`；输出
``<名称>.json``。每个场景经真实的 ``IndexerModule.refresh_userdata`` 刷新一次，记录 ``SiteUserData`` 与全部请求。站点、
凭据与页面都是合成的，HTTP 换成按地址应答的替身，不访问网络；重试等待换成记录。运行环境与
``export_site_access_contract.py`` 相同。

解析器抛出异常时结果为 ``{"error": true}``（异常文本不属于契约）。Python 内部异常的文本若进入 ``err_msg``，写成占位
``<内部异常>``。``updated_day`` 写成占位 ``<当天>``。
"""

from __future__ import annotations

import argparse
import copy
import importlib.util
import json
import math
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any
from urllib.parse import urlencode

GENERATOR = "scripts/export_site_userdata_contract.py"
SCRIPTS = Path(__file__).resolve().parent
CASES = SCRIPTS / "site_userdata_cases"
TODAY = "<当天>"


def _load(name: str, directory: Path = SCRIPTS) -> Any:
    spec = importlib.util.spec_from_file_location(name, directory / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access_contract = _load("export_site_access_contract")
site_contract = access_contract.site_contract
transfer = access_contract.transfer


class Helper:
    """用例文件使用的场景构造工具。"""

    FAIL = {"fail": True}
    BASE = access_contract.BASE

    reply = staticmethod(access_contract.reply)
    html = staticmethod(access_contract.html)
    python_repo = ""

    @classmethod
    def fixture(cls, name: str) -> str:
        """Python 仓 ``tests/fixtures`` 下的脱敏页面。"""
        return (Path(cls.python_repo) / "tests" / "fixtures" / name).read_text(encoding="utf-8")

    @staticmethod
    def site(schema: str, **overrides: Any) -> dict[str, Any]:
        """合成站点：索引定义加上当前用户配置。值为 ``None`` 的项照样写出。"""
        return {"id": 1, "name": "合成站", "domain": access_contract.BASE, "url": access_contract.BASE, "schema": schema,
                "cookie": "uid=1; pass=x", "ua": "UA/1", "proxy": 0, "public": False, **overrides}

    @classmethod
    def case(cls, name: str, site: dict[str, Any], pages: dict[str, Any], *, messages: bool = True) -> dict[str, Any]:
        """
        刷新一次。

        :param pages: 地址（相对 ``BASE``，或完整地址）到响应的映射；值为页面文本、``h.reply``/``h.html`` 结果，或按到达
            顺序应答的列表（最后一项重复使用）。没有登记的地址返回 404
        :param messages: ``SITE_MESSAGE`` 设置
        """
        def spec(value: Any) -> Any:
            return cls.html(value) if isinstance(value, str) else value

        routes = {(url if "://" in url else cls.BASE + url.lstrip("/")):
                  [spec(v) for v in value] if isinstance(value, list) else [spec(value)] for url, value in pages.items()}
        return {"name": name, "site": site, "routes": routes, "messages": messages}


class MailPage(str):
    """固定散列值的页面地址：基类用集合保存两个消息页，这里让遍历顺序固定为先用户消息、后系统消息。"""

    order: int

    def __new__(cls, value: str, order: int) -> "MailPage":
        page = super().__new__(cls, value)
        page.order = order
        return page

    def __hash__(self) -> int:
        return self.order

    __eq__ = str.__eq__


def _install_routes(http: Any) -> dict[str, list[Any]]:
    """按地址应答；解析器逐次传入 Cookie、代理与超时，以这些参数为准。"""
    from app.adapters.network.http import cookie_parse  # noqa: PLC0415

    routes: dict[str, list[Any]] = {}
    take = type(http).take

    class Client:
        def __init__(self, client: Any, options: dict[str, Any]) -> None:
            cookies = options.get("cookies", client._cookies)  # noqa: SLF001
            self._headers = client._headers  # noqa: SLF001
            self._cookies = cookie_parse(cookies) if isinstance(cookies, str) else cookies
            self._proxies = options.get("proxies", client._proxies)  # noqa: SLF001
            self._timeout = options.get("timeout", client._timeout)  # noqa: SLF001

    def routed(client: Any, method: str, url: str, options: dict[str, Any]) -> Any:
        # 解析器翻页时会改写同一个参数字典，记录请求发出时的内容；查询参数算作地址的一部分
        options = copy.deepcopy(options)
        params = options.get("params")
        replies = routes.get(f"{url}?{urlencode(params)}" if params else url)
        reply = {"status": 404, "headers": access_contract.HTML, "body": "no route"} if not replies else (
            replies.pop(0) if len(replies) > 1 else replies[0])
        http.replies = [reply]
        return take(http, Client(client, options), method, url, options)

    http.take = routed
    return routes


def child_cases(payload_: dict[str, Any]) -> dict[str, Any]:
    runtime = access_contract.Runtime(payload_)
    import asyncio  # noqa: PLC0415
    import time  # noqa: PLC0415

    from app.modules.indexer.parser import SiteParserBase  # noqa: PLC0415

    module = runtime.module
    module.init_module()
    routes = _install_routes(runtime.http)
    sleeps: list[float] = []

    async def async_sleep(seconds: float, *_args: Any) -> None:
        sleeps.append(seconds)

    asyncio.sleep, time.sleep = async_sleep, sleeps.append  # type: ignore[assignment]
    initialize = SiteParserBase.__init__

    def ordered(self: Any, *args: Any, **kwargs: Any) -> None:
        initialize(self, *args, **kwargs)
        self._user_mail_unread_page = MailPage(self._user_mail_unread_page, 0)
        self._sys_mail_unread_page = MailPage(self._sys_mail_unread_page, 1)

    SiteParserBase.__init__ = ordered  # type: ignore[method-assign]
    Helper.python_repo = payload_["python_repo"]
    cases = _load(payload_["case"], CASES)
    scenarios = []
    for scenario in cases.scenarios(Helper):
        runtime.reset(scenario)
        sleeps.clear()
        routes.clear()
        routes.update({url: list(replies) for url, replies in scenario["routes"].items()})
        runtime.settings.SITE_MESSAGE = scenario["messages"]
        try:
            data = module.refresh_userdata(dict(scenario["site"]))
            result: Any = data and {**data.model_dump(mode="json"), "updated_day": TODAY}
        except Exception as err:  # noqa: BLE001
            print(f"{scenario['name']}: {type(err).__name__}: {err}", file=sys.stderr)
            result = {"error": True}
        scenarios.append({**scenario, "result": access_contract._mask_time(result), "requests": runtime.http.requests,  # noqa: SLF001
                          "sleeps": list(sleeps)})
    runtime.engine.dispose()
    return {"scenarios": scenarios, "site_user_agent": access_contract.SITE_UA, "user_agent": runtime.settings.USER_AGENT,
            "normal_user_agent": runtime.settings.NORMAL_USER_AGENT, "proxy": access_contract.PROXY,
            "timezone": transfer.TIMEZONE}


def _finite(value: Any) -> Any:
    """JSON 没有无穷与非数，统一写成 null。"""
    if isinstance(value, float) and not math.isfinite(value):
        return None
    if isinstance(value, dict):
        return {key: _finite(item) for key, item in value.items()}
    return [_finite(item) for item in value] if isinstance(value, (list, tuple)) else value


def main() -> int:
    names = sorted(p.stem for p in CASES.glob("*.py"))
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--pg-url")
    parser.add_argument("--pg-prefix", default="t68")
    parser.add_argument("--only", help="逗号分隔的用例名称，默认全部")
    parser.add_argument("--child", choices=["cases"])
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = child_cases(payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(_finite(result), ensure_ascii=True, default=str, allow_nan=False))
        return 0
    if not args.output_dir or not args.pg_url:
        parser.error("需要 --output-dir 与 --pg-url")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本

    def export(name: str) -> str:
        data = site_contract._with_database(args.pg_url, args.pg_prefix, lambda url, env: transfer._run_child(  # noqa: SLF001
            "cases", python_repo, {"db_url": url, "case": name}, env))
        items = len(data["scenarios"])
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": items})  # noqa: SLF001
        (output / f"{name}.json").write_text(
            json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
        failed = sum(1 for s in data["scenarios"] if s["result"] == {"error": True})
        return f"{name}：{items} 项，其中解析异常 {failed} 项"

    with ThreadPoolExecutor(4) as pool:
        for line in pool.map(export, args.only.split(",") if args.only else names):
            print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
