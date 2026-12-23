"""验收环境：在访问不到外网的一次性网络里启动 PostgreSQL、替身与真实镜像，并提供接口、数据库与替身的访问。

只用标准库；要求在 Linux 上运行（直接访问容器地址，不开放端口），有 docker、gcc、openssl。所有容器、网络与目录
都带本次运行的名字，`Stack.close` 只删这些。账号与口令全是合成值。
"""

import http.client
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

HERE = Path(__file__).resolve().parent
UID, GID = 12345, 12346
ADMIN, PASSWORD = "acceptance", "Acc3pt-test-pass"
API_KEY = "acceptance-api-key-0123456789"
DB_PASSWORD = "acceptance-db"
COOKIE = "uid=1; pass=cookie-000000"
SITE_PASSWORD = "site-password-000000"
#: 放着 `chrome` 的目录，代替要从外网下载的浏览器内核；不写时跳过站点自动更新的登录
BROWSER = os.environ.get("ACCEPTANCE_BROWSER")
#: 浏览器不读 `SSL_CERT_FILE`，用企业策略信任替身的 CA
POLICY = "/etc/opt/chrome_for_testing/policies/managed/acceptance.json"
TELEGRAM_TOKEN = "123456:telegram-token-synthetic"
SECRETS = [PASSWORD, API_KEY, DB_PASSWORD, "cookie-000000", SITE_PASSWORD, "passkey-000000", "telegram-token-synthetic",
           "emby-test-api-key-0000", "qb-test-password"]
#: 都指到替身的域名：正式的外部服务与合成的站点、下载器、媒体服务器
ALIASES = ["api.themoviedb.org", "image.tmdb.org", "www.themoviedb.org", "api.telegram.org", "pt-one.test",
           "pt-two.test", "qb.acceptance.test", "emby.acceptance.test", "auth.acceptance.test",
           "hook.acceptance.test"]


class Failed(Exception):
    """核对不符。"""


def docker(*args, check=True, **options):
    result = subprocess.run(["docker", *map(str, args)], capture_output=True, text=True, **options)
    if check and result.returncode:
        raise Failed(f"docker {args[0]} 失败：{result.stderr.strip()[-2000:]}")
    return result.stdout if check else result


class Reply:
    def __init__(self, status, headers, body):
        self.status, self.headers, self.body = status, headers, body

    @property
    def text(self):
        return self.body.decode(errors="replace")

    def json(self):
        return json.loads(self.body)

    @property
    def data(self):
        """成功响应的 `data`。"""
        found = self.json() if self.body else None
        if self.status != 200 or (isinstance(found, dict) and found.get("success") is False):
            raise Failed(f"接口返回 {self.status}：{self.text[:600]}")
        return found.get("data", found) if isinstance(found, dict) else found


def request(address, method, path, body=None, headers=None, timeout=60):
    connection = http.client.HTTPConnection(*address, timeout=timeout)
    headers = dict(headers or {})
    if isinstance(body, (dict, list, bool, int)) or body is None and method in ("POST", "PUT"):
        body = json.dumps(body, ensure_ascii=False).encode() if body is not None else b""
        headers.setdefault("Content-Type", "application/json")
    try:
        connection.request(method, urllib.parse.quote(path, safe="/?&=%:+,-_.~@!$'()*;"), body, headers)
        reply = connection.getresponse()
        return Reply(reply.status, dict(reply.getheaders()), reply.read())
    finally:
        connection.close()


def resource_cookie(reply):
    return next((value for key, value in reply.headers.items() if key.lower() == "set-cookie"), "").split(";")[0]


class Stack:
    """一套环境。`start` 之后可以多次停、杀、换镜像再启动主容器。"""

    def __init__(self, image, pg_image="postgres:18", name=None, subnet="11.110.0.0/24", keep=False, extra_env=None):
        self.image, self.pg_image, self.keep = image, pg_image, keep
        self.name = name or os.environ.get("ACCEPTANCE_NAME") or f"mp-acceptance-{os.getpid()}"
        self.subnet = subnet
        self.work = Path(tempfile.mkdtemp(prefix=f"{self.name}-", dir=os.environ.get("ACCEPTANCE_TMP")))
        self.config, self.media, self.site = self.work / "config", self.work / "media", self.work / "site"
        self.extra_env = extra_env or {}
        self.database = "moviepilot"
        self.token = self.cookie = None
        self.address = None
        self.stand_address = None

    @classmethod
    def attach(cls, name, work, image=""):
        """接上一套保留着的环境（`keep`），供人工排查。"""
        stack = cls.__new__(cls)
        stack.image, stack.pg_image, stack.keep, stack.name, stack.extra_env = image, "", True, name, {}
        stack.work, stack.database, stack.token = Path(work), "moviepilot", None
        stack.cookie = None
        stack.config, stack.media, stack.site = stack.work / "config", stack.work / "media", stack.work / "site"
        stack.address, stack.stand_address = (stack._ip(name), 3000), (stack._ip(f"{name}-stand"), 8000)
        return stack

    # ---- 建立与清理

    def prepare(self):
        """网络、数据库、证书、合成资源包与替身。"""
        for path in (self.config, self.media, self.site, self.work / "tls"):
            path.mkdir()
        for path in ("downloads", "library", "library/电影", "library/电视剧"):
            (self.media / path).mkdir()
        self._resources()
        self._certificates()
        # 公网网段：图片代理照常拒绝内网地址，替身要像外部服务一样能访问。网络是内部的，这个网段不会出本机。
        docker("network", "create", "--internal", "--subnet", self.subnet, self.name)
        docker("run", "-d", "--name", f"{self.name}-pg", "--network", self.name, "--network-alias", "postgres",
               "-e", "POSTGRES_USER=moviepilot", "-e", "POSTGRES_DB=moviepilot", "-e", f"POSTGRES_PASSWORD={DB_PASSWORD}",
               self.pg_image)
        self._own()
        aliases = [part for alias in ALIASES for part in ("--network-alias", alias)]
        docker("run", "-d", "--name", f"{self.name}-stand", "--network", self.name, *aliases, "--user", f"{UID}:{GID}",
               "-v", f"{HERE}:/acceptance:ro", "-v", f"{self.work}/tls:/tls:ro", "-v", f"{self.media}:/media",
               "-e", "PYTHONDONTWRITEBYTECODE=1", "-e", "TZ=Asia/Shanghai", "--no-healthcheck", "--entrypoint", "/opt/venv/bin/python3", self.image,
               "/acceptance/stand.py", "--media", "/media", "--cert", "/tls/cert.pem", "--key", "/tls/key.pem")
        self.stand_address = (self._ip(f"{self.name}-stand"), 8000)
        self.wait("替身启动", lambda: self._quiet(lambda: self.stand("state")), 30)
        self.wait("数据库启动", lambda: docker("exec", f"{self.name}-pg", "pg_isready", "-h", "127.0.0.1", "-U", "moviepilot",
                                          check=False).returncode == 0, 60)

    def _resources(self):
        """编译合成的资源包，文件名与真的一样带解释器与架构的后缀。"""
        include = self.work / "include"
        include.mkdir()
        tar = subprocess.run(["docker", "run", "--rm", "--network", "none", "--entrypoint", "tar", self.image, "-C",
                              "/usr/local/include", "-c", "python3.14"], capture_output=True, check=True).stdout
        subprocess.run(["tar", "-x", "-C", include], input=tar, check=True)
        suffix = docker("run", "--rm", "--network", "none", "--entrypoint", "/opt/venv/bin/python3", self.image, "-c",
                        "import sysconfig; print(sysconfig.get_config_var('EXT_SUFFIX'))").strip()
        subprocess.run(["gcc", "-shared", "-fPIC", "-O1", f"-I{include}/python3.14", HERE / "resources/sites.c", "-o",
                        self.site / f"sites{suffix}"], check=True)
        shutil.copy(HERE / "resources/acceptance_sites.py", self.site)
        shutil.rmtree(include)

    def _certificates(self):
        """替身的证书与签发它的 CA；主程序经标准的 `SSL_CERT_FILE` 信任这个 CA（Telegram 等连接会校验证书）。"""
        def openssl(*args):
            subprocess.run(["openssl", *args], check=True, capture_output=True, cwd=self.work / "tls")

        new = ["-newkey", "rsa:2048", "-nodes", "-days", "30"]
        openssl("req", "-x509", *new, "-subj", "/CN=acceptance-ca", "-keyout", "ca-key.pem", "-out", "ca.pem")
        openssl("req", "-x509", *new, "-subj", "/CN=acceptance", "-CA", "ca.pem", "-CAkey", "ca-key.pem", "-keyout", "key.pem",
                "-out", "cert.pem", "-addext", f"subjectAltName={','.join(f'DNS:{alias}' for alias in ALIASES)}",
                "-addext", "basicConstraints=critical,CA:FALSE")
        lines = (self.work / "tls/ca.pem").read_text().splitlines()
        policy = {"CACertificates": ["".join(line for line in lines if not line.startswith("---"))]}
        (self.work / "tls/policy.json").write_text(json.dumps(policy))

    def _own(self):
        for path in (self.media, self.site, self.work / "tls"):
            for found in [path, *path.rglob("*")]:
                os.chown(found, UID, GID)

    def _ip(self, container):
        return docker("inspect", "-f", f'{{{{(index .NetworkSettings.Networks "{self.name}").IPAddress}}}}', container).strip()

    def app_env(self):
        found = {"PUID": UID, "PGID": GID, "UMASK": "022", "TZ": "Asia/Shanghai", "MOVIEPILOT_BROWSER_DOWNLOAD": "false",
                 "DB_POSTGRESQL_HOST": "postgres", "DB_POSTGRESQL_PORT": 5432, "DB_POSTGRESQL_DATABASE": self.database,
                 "DB_POSTGRESQL_USERNAME": "moviepilot", "DB_POSTGRESQL_PASSWORD": DB_PASSWORD,
                 **({"CLOAKBROWSER_BINARY_PATH": "/browser/chrome"} if BROWSER else {}), "AUTH_SITE": "acceptance", "ACCEPTANCE_UID": "42", "SSL_CERT_FILE": "/tls/ca.pem", **self.extra_env}
        return [part for key, value in found.items() for part in ("-e", f"{key}={value}")]

    def app_mounts(self, mode=""):
        return ["-v", f"{self.config}:/config{mode}", "-v", f"{self.media}:/media", "-v", f"{self.site}:/app/app/application/site",
                "-v", f"{self.work}/tls/ca.pem:/tls/ca.pem:ro", *(["-v", f"{BROWSER}:/browser:ro", "-v", f"{self.work}/tls/policy.json:{POLICY}:ro"] if BROWSER else [])]

    def create(self, image=None):
        """建立并启动主容器；换镜像时先删掉原来的容器。返回从启动到就绪的秒数。"""
        docker("rm", "-f", self.name, check=False)
        began = time.time()
        docker("run", "-d", "--name", self.name, "--network", self.name, *self.app_env(), *self.app_mounts(), image or self.image)
        return self.ready(began)

    def ready(self, began=None, seconds=120):
        began = began or time.time()
        self.address = (self._ip(self.name), 3000)

        def healthy():
            if docker("inspect", "-f", "{{.State.Running}}", self.name).strip() != "true":
                raise Failed(f"主容器已退出：\n{docker('logs', '--tail', 40, self.name, check=False).stdout}")
            # nginx 不转发 /health，用镜像自己的健康检查
            return docker("exec", self.name, "/usr/local/lib/moviepilot/healthcheck.sh", check=False).returncode == 0

        self.wait("主容器就绪", healthy, seconds, 0.2)
        return round(time.time() - began, 1)

    def start(self):
        """再次启动停掉或被杀的主容器。"""
        began = time.time()
        docker("start", self.name)
        return self.ready(began)

    def kill(self):
        docker("kill", self.name)

    def stop(self, seconds=180):
        began = time.time()
        docker("stop", "-t", seconds, self.name)
        code = docker("inspect", "-f", "{{.State.ExitCode}}", self.name).strip()
        return code, round(time.time() - began, 1)

    def close(self):
        if self.keep:
            print(f"保留环境：{self.name}，目录 {self.work}，地址 http://{self.address and self.address[0]}:3000")
            return
        docker("rm", "-f", self.name, f"{self.name}-stand", f"{self.name}-pg", check=False)
        docker("network", "rm", self.name, check=False)
        # 目录里有容器用户的文件，不是 root 运行时要借容器来删
        docker("run", "--rm", "--network", "none", "-v", f"{self.work}:/work", "--entrypoint", "find", self.image, "/work",
               "-mindepth", 1, "-delete", check=False)
        shutil.rmtree(self.work, ignore_errors=True)

    # ---- 访问

    @staticmethod
    def _quiet(work):
        try:
            return work()
        except (OSError, http.client.HTTPException):
            return None

    @staticmethod
    def wait(what, found, seconds=60, every=0.5):
        until = time.time() + seconds
        while True:
            result = found()
            if result:
                return result
            if time.time() > until:
                raise Failed(f"等待超时（{seconds} 秒）：{what}")
            time.sleep(every)

    def stand(self, action, **form):
        return request(self.stand_address, "POST", f"/{action}", form, timeout=90).json()

    def http(self, method, path, body=None, token=None, headers=None, timeout=60):
        """经 nginx 访问接口。`token` 为空串时不带凭据。"""
        headers = dict(headers or {})
        token = self.token if token is None else token
        if token:
            headers["Authorization"] = f"Bearer {token}"
            headers.setdefault("Cookie", self.cookie or "")
        prefix = "" if path.startswith(("/api", "/health", "/cookiecloud", "//")) else "/api/v1"
        reply = request(self.address, method, prefix + path, body, headers, timeout)
        # 快到期时应答里会换一个新的，与浏览器一样记下来
        if token == self.token:
            self.cookie = resource_cookie(reply) or self.cookie
        return reply

    def get(self, path, **options):
        return self.http("GET", path, **options).data

    def post(self, path, body=None, **options):
        return self.http("POST", path, body, **options).data

    def put(self, path, body=None, **options):
        return self.http("PUT", path, body, **options).data

    def delete(self, path, body=None, **options):
        return self.http("DELETE", path, body, **options).data

    def login(self, username=ADMIN, password=PASSWORD):
        form = urllib.parse.urlencode({"username": username, "password": password}).encode()
        reply = request(self.address, "POST", "/api/v1/login/access-token", form,
                        {"Content-Type": "application/x-www-form-urlencoded"})
        if reply.status != 200:
            raise Failed(f"登录返回 {reply.status}：{reply.text[:300]}")
        self.level = reply.json()["level"]
        # 图片、日志与实时消息这些由浏览器直接打开的地址，凭登录时给的 Cookie 访问
        self.cookie = resource_cookie(reply)
        return reply.json()["access_token"]

    def sql(self, statement, database=None):
        """执行一条查询，返回各行（字符串列表）。"""
        out = docker("exec", f"{self.name}-pg", "psql", "-U", "moviepilot", "-d", database or self.database, "-At", "-F", "\x1f",
                     "-v", "ON_ERROR_STOP=1", "-c", statement)
        return [line.split("\x1f") for line in out.splitlines()]

    def value(self, statement, database=None):
        rows = self.sql(statement, database)
        return rows[0][0] if rows else None

    def logs(self, since=None):
        args = ["--since", str(since)] if since else []
        result = docker("logs", *args, self.name, check=False)
        return result.stdout + result.stderr

    def files(self, folder="library"):
        root = self.media / folder
        return sorted(str(path.relative_to(root)) for path in root.rglob("*") if path.is_file())

    def job(self, job):
        """像页面上点“执行”一样启动一个定时服务。"""
        return self.get(f"/system/runscheduler?jobid={job}", timeout=300)


class Report:
    """逐条核对的结果。"""

    def __init__(self):
        self.failed = []

    def section(self, name):
        print(f"== {name}", flush=True)

    def check(self, what, passed, detail=""):
        print(f"{'通过' if passed else '不符'}  {what}{'' if passed else f'：{detail}'}", flush=True)
        if not passed:
            self.failed.append(what)
        return passed

    def equal(self, what, expected, actual):
        return self.check(what, expected == actual, f"应为 {expected!r}，实为 {actual!r}")

    def note(self, text):
        print(f"      {text}", flush=True)

    def finish(self):
        print(f"没有通过的核对（{len(self.failed)}）：{'；'.join(self.failed)}" if self.failed else "全部通过")
        return 1 if self.failed else 0


def main_guard(stack, report, work):
    """执行 `work`；出错时打印主容器的日志。总是清理环境。"""
    try:
        work()
    except (Failed, OSError, AssertionError, KeyError, IndexError, TypeError, ValueError) as error:
        report.check(f"中途出错（{type(error).__name__}）", False, str(error))
        if "--trace" in sys.argv:
            import traceback
            traceback.print_exc()
    finally:
        if report.failed:
            print("---------------- 主容器日志 ----------------")
            print(stack.logs()[-12000:] if stack.address else "（没有启动）")
        stack.close()
    return report.finish()
