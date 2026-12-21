"""
替身 ``app.adapters.network.http``：``RequestUtils`` 在辅助进程里组装请求，交给主进程发送。

构造参数、请求头与 Cookie 的处理照 Python ``RequestUtils``（``app/adapters/network/http.py``）：

- ``headers`` 非空时整体使用；否则按 ``ua``、``content_type``（默认表单类型）、``accept_type``、
  ``referer`` 组装，值为 ``None`` 的头不发送；
- ``cookies`` 为字符串时按 ``cookie_parse`` 拆成字典（只按第一个 ``=`` 分割、两端去空白）；
- ``request`` 的关键字参数 ``headers``/``cookies``/``proxies``/``timeout``/``verify`` 覆盖实例值，
  ``timeout`` 默认 20 秒，``verify`` 默认 ``False``；
- 失败时返回 ``None``，``raise_exception=True`` 时抛出 ``requests`` 的同类异常。

装了 ``requests`` 时（生产环境，扩展本身也导入它），请求经 ``requests.Session().prepare_request`` 准备，
方法、地址、查询串、请求体与合并后的请求头与 Python 版发出的完全相同；返回值是真正的
``requests.Response``。主进程只负责传输：代理、证书校验、重定向、解压。

与 Python 版的差异：``Accept-Encoding``/``Connection``/``Content-Length``/``Host`` 由主进程的 HTTP 客户端
自行决定；不加插件来源 ``Plugin/<名称>`` 标记（扩展不是插件）；``stream=True`` 也会读完整个正文；
代理 TLS 1.2 回退、会话失效重放由主进程客户端按自己的规则处理。
"""

from __future__ import annotations

import base64
import datetime
from typing import Any, Optional, Union
from urllib.parse import urlencode, urlsplit, urlunsplit

import _sitebridge_rpc as rpc

try:  # 生产环境装有 requests；单元测试与 CI 可以没有
    import requests
    from requests.structures import CaseInsensitiveDict
except ImportError:  # pragma: no cover - 由无 requests 的测试环境覆盖
    requests = None  # type: ignore[assignment]
    CaseInsensitiveDict = None  # type: ignore[assignment,misc]

DEFAULT_CONTENT_TYPE = "application/x-www-form-urlencoded; charset=UTF-8"
#: 由主进程 HTTP 客户端负责的请求头，不转发。
_TRANSPORT_HEADERS = frozenset({"accept-encoding", "connection", "content-length", "host"})


def cookie_parse(cookies_str: str, array: bool = False) -> Union[list[dict[str, str]], dict[str, str]]:
    """
    将 Cookie 请求头字符串解析为字典或浏览器 Cookie 数组（与 Python 版相同）。
    """
    if not cookies_str:
        return {}
    cookie_dict = {}
    for cookie in cookies_str.split(";"):
        cstr = cookie.split("=", 1)
        if len(cstr) > 1:
            cookie_dict[cstr[0].strip()] = cstr[1].strip()
    if array:
        return [{"name": k, "value": v} for k, v in cookie_dict.items()]
    return cookie_dict


if requests is not None:
    RequestException = requests.exceptions.RequestException
    ConnectionError_ = requests.exceptions.ConnectionError
    ReadTimeout = requests.exceptions.ReadTimeout
    InvalidHeader = requests.exceptions.InvalidHeader
    InvalidURL = requests.exceptions.InvalidURL
else:

    class RequestException(IOError):  # type: ignore[no-redef]
        """没有 requests 时的请求异常基类。"""

    class ConnectionError_(RequestException):  # type: ignore[no-redef]
        """连接失败。"""

    class ReadTimeout(RequestException):  # type: ignore[no-redef]
        """读取超时。"""

    class InvalidHeader(RequestException, ValueError):  # type: ignore[no-redef]
        """请求头不合法。"""

    class InvalidURL(RequestException, ValueError):  # type: ignore[no-redef]
        """地址不合法。"""


_ERROR_TYPES = {
    "timeout": ReadTimeout,
    "connect": ConnectionError_,
    "invalid_header": InvalidHeader,
    "invalid_url": InvalidURL,
}


class _PlainResponse:
    """
    没有 ``requests`` 时的最小响应对象（属性与 ``requests.Response`` 同名）。
    """

    def __init__(self, status: int, reason: str, url: str, headers: list[list[str]], content: bytes) -> None:
        self.status_code = status
        self.reason = reason
        self.url = url
        self.headers = {key: value for key, value in headers}
        self.content = content
        self.encoding = "utf-8"
        self.cookies: dict[str, str] = {}

    @property
    def ok(self) -> bool:
        return self.status_code < 400

    @property
    def text(self) -> str:
        return self.content.decode(self.encoding or "utf-8", "replace")

    def json(self) -> Any:
        import json

        return json.loads(self.content)

    def __bool__(self) -> bool:
        return self.ok

    def close(self) -> None:
        pass


def _prepare(method: str, url: str, kwargs: dict[str, Any]) -> tuple[str, str, list[list[str]], Optional[bytes]]:
    """
    准备请求，返回方法、最终地址、请求头与请求体。
    """
    headers = kwargs.get("headers") or {}
    cookies = kwargs.get("cookies") or {}
    if requests is not None:
        with requests.Session() as session:
            prepared = session.prepare_request(
                requests.Request(
                    method=method.upper(),
                    url=url,
                    headers=headers,
                    files=kwargs.get("files"),
                    data=kwargs.get("data") or {},
                    json=kwargs.get("json"),
                    params=kwargs.get("params") or {},
                    auth=kwargs.get("auth"),
                    cookies=cookies,
                )
            )
        body = prepared.body
        if isinstance(body, str):
            body = body.encode("utf-8")
        return str(prepared.method), str(prepared.url), [[k, v] for k, v in prepared.headers.items()], body
    # 无 requests：只覆盖测试用到的形态（查询串、表单、JSON、原始正文）
    params = kwargs.get("params") or {}
    if params:
        parts = urlsplit(url)
        query = "&".join(item for item in (parts.query, urlencode(params, doseq=True)) if item)
        url = urlunsplit((parts.scheme, parts.netloc, parts.path, query, parts.fragment))
    merged = {key: value for key, value in headers.items() if value is not None}
    body: Optional[bytes] = None
    data = kwargs.get("data")
    if kwargs.get("json") is not None and not data:
        import json

        body = json.dumps(kwargs["json"]).encode()
        merged.setdefault("Content-Type", "application/json")
    elif isinstance(data, dict) and data:
        body = urlencode(data, doseq=True).encode()
    elif isinstance(data, str):
        body = data.encode()
    elif isinstance(data, bytes):
        body = data
    if cookies:
        merged["Cookie"] = "; ".join(f"{k}={v}" for k, v in cookies.items())
    return method.upper(), url, [[str(k), str(v)] for k, v in merged.items()], body


def _timeout_seconds(timeout: Any) -> Optional[float]:
    if timeout is None:
        return None
    if isinstance(timeout, (tuple, list)):
        values = [float(item) for item in timeout if item is not None]
        return sum(values) if values else None
    return float(timeout)


def _build_response(reply: dict[str, Any], prepared_url: str) -> Any:
    content = base64.b64decode(reply.get("body_b64") or "")
    headers = reply.get("headers") or []
    status = int(reply.get("status") or 0)
    reason = str(reply.get("reason") or "")
    final_url = str(reply.get("url") or prepared_url)
    if requests is None:
        return _PlainResponse(status, reason, final_url, headers, content)
    response = requests.Response()
    response.status_code = status
    response.reason = reason
    response.url = final_url
    response.headers = CaseInsensitiveDict()
    set_cookies: list[str] = []
    for key, value in headers:
        if key.lower() == "set-cookie":
            set_cookies.append(value)
        if key in response.headers:
            # 与 urllib3 合并重复响应头的方式相同
            response.headers[key] = f"{response.headers[key]}, {value}"
        else:
            response.headers[key] = value
    response._content = content  # noqa: SLF001 - 与 requests 读取正文后的状态一致
    response._content_consumed = True  # noqa: SLF001
    response.encoding = requests.utils.get_encoding_from_headers(response.headers)
    response.elapsed = datetime.timedelta(milliseconds=float(reply.get("elapsed_ms") or 0))
    if set_cookies:
        from http.cookies import SimpleCookie

        host = urlsplit(final_url).hostname or ""
        for raw in set_cookies:
            parsed = SimpleCookie()
            try:
                parsed.load(raw)
            except Exception:  # noqa: BLE001 - 非标准 Set-Cookie 只影响 response.cookies
                continue
            for name, morsel in parsed.items():
                response.cookies.set(name, morsel.value, domain=morsel["domain"] or host, path=morsel["path"] or "/")
    return response


class RequestUtils:
    """
    同步 HTTP 请求工具（替身）。
    """

    def __init__(
        self,
        headers: Optional[dict[str, Any]] = None,
        ua: Optional[str] = None,
        cookies: Optional[Union[str, dict[str, Any]]] = None,
        proxies: Optional[dict[str, Any]] = None,
        session: Any = None,
        use_session: bool = False,
        timeout: Optional[float] = None,
        verify: Union[bool, str] = False,
        referer: Optional[str] = None,
        content_type: Optional[str] = None,
        accept_type: Optional[str] = None,
    ) -> None:
        del session, use_session  # 会话由主进程客户端管理
        self._proxies = proxies
        self._timeout = timeout or 20
        self._verify = verify
        if not content_type:
            content_type = DEFAULT_CONTENT_TYPE
        if headers:
            self._headers = headers
        else:
            if isinstance(ua, str):
                ua = ua.strip()
            self._headers = {
                "User-Agent": ua,
                "Content-Type": content_type,
                "Accept": accept_type,
                "referer": referer,
            }
        self._cookies: Optional[dict[str, Any]]
        if cookies:
            if isinstance(cookies, str):
                parsed = cookie_parse(cookies)
                self._cookies = parsed if isinstance(parsed, dict) else None
            else:
                self._cookies = cookies
        else:
            self._cookies = None

    def update_headers(self, headers: dict[str, Any]) -> None:
        self._headers.update(headers)

    def update_cookies(self, cookies: dict[str, Any]) -> None:
        if self._cookies is None:
            self._cookies = {}
        self._cookies.update(cookies)

    def get_cookies(self) -> dict[str, Any]:
        return dict(self._cookies or {})

    def close(self) -> None:
        pass

    def request(self, method: str, url: str, raise_exception: bool = False, **kwargs: Any) -> Optional[Any]:
        """
        发起 HTTP 请求；失败返回 ``None``，``raise_exception=True`` 时抛出。
        """
        kwargs["headers"] = dict(kwargs.get("headers", self._headers) or {})
        request_cookies = kwargs.get("cookies")
        if isinstance(request_cookies, str):
            kwargs["cookies"] = cookie_parse(request_cookies)
        else:
            kwargs.setdefault("cookies", self._cookies)
        kwargs.setdefault("proxies", self._proxies)
        kwargs.setdefault("timeout", self._timeout)
        kwargs.setdefault("verify", self._verify)
        try:
            prepared_method, prepared_url, headers, body = _prepare(method, url, kwargs)
        except Exception as error:  # noqa: BLE001 - requests 准备阶段的异常同样按开关处理
            if raise_exception:
                raise
            rpc.notify("log", {"level": "warning", "message": f"站点资源扩展请求准备失败：{error}"})
            return None
        timeout = _timeout_seconds(kwargs.get("timeout"))
        params = {
            "method": prepared_method,
            "url": prepared_url,
            "headers": [pair for pair in headers if str(pair[0]).lower() not in _TRANSPORT_HEADERS],
            "body_b64": base64.b64encode(body).decode() if body else None,
            "timeout": timeout,
            "proxies": rpc.to_json(kwargs.get("proxies")),
            "verify": kwargs.get("verify") if isinstance(kwargs.get("verify"), (bool, str)) else bool(kwargs.get("verify")),
            "allow_redirects": bool(kwargs.get("allow_redirects", True)),
        }
        try:
            reply = rpc.call("http.request", params, timeout=(timeout or 20) + 10)
        except rpc.RemoteError as error:
            exception = _ERROR_TYPES.get(error.kind, RequestException)(str(error))
            if raise_exception:
                raise exception from error
            return None
        except TimeoutError as error:
            if raise_exception:
                raise ReadTimeout(str(error)) from error
            return None
        return _build_response(reply or {}, prepared_url)

    def get(self, url: str, params: Optional[dict[str, Any]] = None, **kwargs: Any) -> Optional[str]:
        response = self.request(method="get", url=url, params=params, **kwargs)
        if response:
            try:
                return str(response.content, "utf-8")
            except Exception:  # noqa: BLE001
                return None
        return None

    def post(self, url: str, data: Any = None, json: Optional[dict[str, Any]] = None, **kwargs: Any) -> Optional[Any]:
        return self.request(method="post", url=url, data=data, json=json, **kwargs)

    def put(self, url: str, data: Any = None, **kwargs: Any) -> Optional[Any]:
        return self.request(method="put", url=url, data=data, **kwargs)

    def get_res(
        self,
        url: str,
        params: Optional[dict[str, Any]] = None,
        data: Any = None,
        json: Optional[dict[str, Any]] = None,
        allow_redirects: bool = True,
        raise_exception: bool = False,
        **kwargs: Any,
    ) -> Optional[Any]:
        return self.request(
            method="get",
            url=url,
            params=params,
            data=data,
            json=json,
            allow_redirects=allow_redirects,
            raise_exception=raise_exception,
            **kwargs,
        )

    def post_res(
        self,
        url: str,
        data: Any = None,
        params: Optional[dict[str, Any]] = None,
        allow_redirects: bool = True,
        files: Any = None,
        json: Optional[dict[str, Any]] = None,
        raise_exception: bool = False,
        **kwargs: Any,
    ) -> Optional[Any]:
        return self.request(
            method="post",
            url=url,
            data=data,
            params=params,
            allow_redirects=allow_redirects,
            files=files,
            json=json,
            raise_exception=raise_exception,
            **kwargs,
        )

    def put_res(
        self,
        url: str,
        data: Any = None,
        params: Optional[dict[str, Any]] = None,
        allow_redirects: bool = True,
        files: Any = None,
        json: Optional[dict[str, Any]] = None,
        raise_exception: bool = False,
        **kwargs: Any,
    ) -> Optional[Any]:
        return self.request(
            method="put",
            url=url,
            data=data,
            params=params,
            allow_redirects=allow_redirects,
            files=files,
            json=json,
            raise_exception=raise_exception,
            **kwargs,
        )

    def delete_res(
        self,
        url: str,
        data: Any = None,
        params: Optional[dict[str, Any]] = None,
        allow_redirects: bool = True,
        raise_exception: bool = False,
        **kwargs: Any,
    ) -> Optional[Any]:
        return self.request(
            method="delete",
            url=url,
            data=data,
            params=params,
            allow_redirects=allow_redirects,
            raise_exception=raise_exception,
            **kwargs,
        )

    def get_json(self, url: str, params: Optional[dict[str, Any]] = None, **kwargs: Any) -> Optional[dict[str, Any]]:
        response = self.request(method="get", url=url, params=params, **kwargs)
        if response:
            try:
                return response.json()
            except Exception:  # noqa: BLE001
                return None
        return None

    def post_json(
        self, url: str, data: Any = None, json: Optional[dict[str, Any]] = None, **kwargs: Any
    ) -> Optional[dict[str, Any]]:
        if json is None:
            json = {}
        response = self.request(method="post", url=url, data=data, json=json, **kwargs)
        if response:
            try:
                return response.json()
            except Exception:  # noqa: BLE001
                return None
        return None


__all__ = ["RequestUtils", "cookie_parse"]
