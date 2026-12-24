#!/bin/bash
# 镜像自检：在一次性网络和一次性 PostgreSQL 18 上从空的配置目录启动真实镜像，核对启动、停止、重启与权限。
#
#   docker/selftest.sh <镜像> [PostgreSQL 镜像]
#
# 网络是 --internal 的，容器访问不到外网：不会连接任何站点、下载器，也不下载东西。结束时删掉自己建的容器、网络和
# 目录。账号与口令都是合成值。
# shellcheck disable=SC2015,SC2016,SC2317,SC2329
set -uo pipefail

IMAGE="${1:?用法：selftest.sh <镜像> [PostgreSQL 镜像]}"
PG_IMAGE="${2:-postgres:18}"
NAME="mp-selftest-$$"
WORK="$(mktemp -d)"
RUN_UID=12345
RUN_GID=12346
USERNAME=selftest
PASSWORD='S3lf-test-pass'
API_KEY='selftest-api-key-0123456789'
FAILED=0

cleanup() {
    [ "${FAILED}" -eq 0 ] || {
        echo "---------------- 主容器日志 ----------------"
        docker logs --tail 80 "${NAME}" 2>&1
    }
    docker rm -f "${NAME}" "${NAME}-pg" "${NAME}-ro" > /dev/null 2>&1
    docker network rm "${NAME}" > /dev/null 2>&1
    # 配置目录里的文件属于容器里的用户，用容器删。
    docker run --rm --network none -v "${WORK}:/work" --entrypoint find "${IMAGE}" /work -mindepth 1 -delete > /dev/null 2>&1
    rm -rf "${WORK}"
}
trap cleanup EXIT

pass() { printf '通过  %s\n' "$1"; }
fail() {
    FAILED=1
    printf '不符  %s\n' "$1"
}
expect() {
    if [ "$2" = "$3" ]; then pass "$1"; else fail "$1：应为 [$2]，实为 [$3]"; fi
}
includes() {
    case "$3" in *"$2"*) pass "$1" ;; *) fail "$1：没有找到 [$2]，实际是 [${3:0:300}]" ;; esac
}

in_app() { docker exec "${NAME}" "$@"; }
now() { date +%s; }

# 经 nginx 访问，返回正文；curl 在容器里执行，不必开放端口。
request() {
    in_app curl -sS --max-time 20 "$@"
}

wait_healthy() {
    local begun deadline
    begun="$(now)"
    deadline=$((begun + ${2:-150}))
    while [ "$(now)" -lt "${deadline}" ]; do
        # Docker 每 30 秒才检查一次，这里直接执行同一个检查脚本。
        if in_app /usr/local/lib/moviepilot/healthcheck.sh > /dev/null 2>&1; then
            pass "$1（$(($(now) - begun)) 秒）"
            return 0
        fi
        if [ "$(docker inspect -f '{{.State.Running}}' "${NAME}")" != true ]; then
            break
        fi
        sleep 1
    done
    fail "$1：没有就绪"
    return 1
}

# 主程序的进程号：命令行只有程序本身，没有子命令。
backend_pid() {
    in_app sh -c 'for d in /proc/[0-9]*; do
        [ "$(tr "\0" "|" < "$d/cmdline")" = "/app/moviepilot|" ] && echo "${d#/proc/}"
    done 2> /dev/null'
}

login() {
    request -X POST http://127.0.0.1:3000/api/v1/login/access-token \
        -d "username=${USERNAME}" --data-urlencode "password=${PASSWORD}"
}
token() { login | sed -n 's/.*"access_token": *"\([^"]*\)".*/\1/p'; }

stop_app() {
    local begun
    begun="$(now)"
    docker stop -t 180 "${NAME}" > /dev/null
    expect "$1：退出码" 0 "$(docker inspect -f '{{.State.ExitCode}}' "${NAME}")"
    STOP_SECONDS=$(($(now) - begun))
    if [ "${STOP_SECONDS}" -le 60 ]; then
        pass "$1：用时 ${STOP_SECONDS} 秒"
    else
        fail "$1：用时 ${STOP_SECONDS} 秒"
    fi
    includes "$1：主程序走完收尾" "停机完成" "$(docker logs --since "${begun}" "${NAME}" 2>&1)"
}

DB_ENV=(-e "DB_POSTGRESQL_HOST=${NAME}-pg" -e DB_POSTGRESQL_PORT=5432 -e DB_POSTGRESQL_DATABASE=moviepilot
    -e DB_POSTGRESQL_USERNAME=moviepilot -e DB_POSTGRESQL_PASSWORD=selftest-db)

echo "== 镜像内容"
docker run --rm --network none --entrypoint bash "${IMAGE}" -c '
    set -e
    /usr/lib/postgresql/16/bin/pg_dump --version
    /usr/lib/postgresql/18/bin/pg_dump --version
    nginx -v
    "${SITEBRIDGE_PYTHON}" -c "import requests, Crypto, cryptography, ruamel.yaml, platform; print(\"Python\", platform.python_version())"
    # 内置浏览器已去掉，镜像里不该再有它的东西
    test -z "$("${SITEBRIDGE_PYTHON}" -c "import importlib.util as u; print(*filter(u.find_spec, (\"playwright\", \"cloakbrowser\", \"lxml\")))")"
    test -z "$(command -v Xvfb)"
    test -s /app/app/application/site/user.sites.v3.bin
    test -s /public/index.html
    test -e /usr/share/zoneinfo/Asia/Shanghai
    test -z "$(find / -xdev -name "*.git" -prune -print 2>/dev/null)"' ||
    fail "镜像内容"
if docker run --rm --network none "${IMAGE}" precheck --help > /dev/null; then
    pass "docker run … precheck 可用"
else
    fail "docker run … precheck"
fi

echo "== 全新启动（运行用户 ${RUN_UID}:${RUN_GID}）"
docker network create --internal "${NAME}" > /dev/null || exit 1
docker run -d --name "${NAME}-pg" --network "${NAME}" -e POSTGRES_USER=moviepilot -e POSTGRES_DB=moviepilot \
    -e POSTGRES_PASSWORD=selftest-db "${PG_IMAGE}" > /dev/null || exit 1
mkdir "${WORK}/config" "${WORK}/config/media"
touch "${WORK}/config/media/keep.mkv"
# 数据库还在启动也没关系：入口会隔几秒重试。
docker run -d --name "${NAME}" --network "${NAME}" "${DB_ENV[@]}" -e "PUID=${RUN_UID}" -e "PGID=${RUN_GID}" \
    -e UMASK=022 -v "${WORK}/config:/config" \
    -v "${WORK}/config/media:/config/media" "${IMAGE}" > /dev/null || exit 1
wait_healthy "启动到健康" || {
    FAILED=1
    exit 1
}
includes "前端页面" "<title>MoviePilot" "$(request http://127.0.0.1:3000/)"
includes "前端路由回到首页" "<title>MoviePilot" "$(request http://127.0.0.1:3000/login)"
includes "接口可访问" '"initialized"' "$(request http://127.0.0.1:3000/api/v1/login/initialization)"
request -X POST http://127.0.0.1:3000/api/v1/login/initialization -H 'Content-Type: application/json' \
    -d "{\"username\":\"${USERNAME}\",\"password\":\"${PASSWORD}\",\"confirm_password\":\"${PASSWORD}\",\"api_key\":\"${API_KEY}\"}" > /dev/null
TOKEN="$(token)"
[ -n "${TOKEN}" ] && pass "建立管理员并登录" || fail "建立管理员并登录：$(login | head -c 200)"

echo "== 用户与权限"
BACKEND="$(backend_pid)"
expect "主程序只有一个" 1 "$(printf '%s\n' "${BACKEND}" | grep -c .)"
expect "主程序的用户" "${RUN_UID} ${RUN_GID}" "$(in_app awk '/^Uid/{u=$2} /^Gid/{g=$2} END{print u, g}' "/proc/${BACKEND}/status")"
expect "配置目录里没有别的用户的文件" "" "$(in_app find /config -path /config/media -prune -o ! -uid "${RUN_UID}" -print)"
expect "单独挂载的目录不改所有者" "$(id -u)" "$(stat -c %u "${WORK}/config/media/keep.mkv")"
expect "资源目录可由主程序更新" "${RUN_UID}" "$(in_app stat -c %u /app/app/application)"
includes "站点资源辅助进程可用" "站点资源辅助进程：/opt/venv/bin/python3" "$(docker logs "${NAME}" 2>&1)"

echo "== 命令"
CHECKED="$(find "${WORK}/config" -type f -printf '%P %s %T@\n' 2> /dev/null | grep -v '^logs/' | sort)"
docker run --rm --network "${NAME}" "${DB_ENV[@]}" -e "PUID=${RUN_UID}" -e "PGID=${RUN_GID}" \
    -v "${WORK}/config:/config:ro" "${IMAGE}" precheck --json > "${WORK}/precheck.json"
STATUS=$?
case "${STATUS}" in 0 | 1) pass "precheck 查完（退出码 ${STATUS}）" ;; *) fail "precheck 退出码 ${STATUS}" ;; esac
python3 -c 'import json, sys; json.load(open(sys.argv[1]))' "${WORK}/precheck.json" || fail "precheck --json 的输出不是 JSON"
expect "precheck 不改配置目录" "${CHECKED}" "$(find "${WORK}/config" -type f -printf '%P %s %T@\n' 2> /dev/null | grep -v '^logs/' | sort)"
in_app moviepilot database backup > "${WORK}/backup" 2>&1 && pass "PostgreSQL 18 备份" || fail "备份：$(cat "${WORK}/backup")"
in_app moviepilot doctor > "${WORK}/doctor" 2>&1
expect "doctor 没有报错误" "" "$(grep -F '[ERROR]' "${WORK}/doctor")"
expect "doctor 知道可以网页重启" 1 "$(grep -c '内建重启：已声明' "${WORK}/doctor")"
expect "exec 进去的命令也用运行用户" "" "$(in_app find /config -path /config/media -prune -o ! -uid "${RUN_UID}" -print)"

echo "== 网页重启"
STARTED="$(docker inspect -f '{{.State.StartedAt}}' "${NAME}")"
includes "受理重启" '"success":true' "$(request -H "Authorization: Bearer ${TOKEN}" http://127.0.0.1:3000/api/v1/system/restart | tr -d ' ')"
for _ in $(seq 60); do
    RESTARTED="$(backend_pid)"
    [ -n "${RESTARTED}" ] && [ "${RESTARTED}" != "${BACKEND}" ] && break
    sleep 1
done
wait_healthy "重启后恢复"
[ "${RESTARTED}" != "${BACKEND}" ] && pass "主程序已换新进程" || fail "主程序没有重启"
expect "容器没有重建" "${STARTED}" "$(docker inspect -f '{{.State.StartedAt}}' "${NAME}")"

echo "== 主程序被杀"
in_app sh -c "kill -KILL ${RESTARTED}" || fail "没有杀掉主程序"
sleep 1
wait_healthy "自动拉起"
[ "$(backend_pid)" != "${RESTARTED}" ] && pass "主程序已换新进程" || fail "主程序没有被杀掉"

echo "== 停止与再次启动"
# 停止时有一个只传了一半的登录请求，4 秒后才传完，应当做完并得到令牌。直接连主程序：经 nginx 的请求要收完才会转过去。
docker exec -d "${NAME}" /opt/venv/bin/python3 -c '
import socket, sys, time
from urllib.parse import urlencode

body = urlencode({"username": sys.argv[1], "password": sys.argv[2]}).encode()
head = (
    "POST /api/v1/login/access-token HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
    f"Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {len(body)}\r\n\r\n"
).encode()
with socket.create_connection(("127.0.0.1", 3001), timeout=60) as connection:
    connection.sendall(head + body[:5])
    open("/config/started", "w").close()
    time.sleep(4)
    connection.sendall(body[5:])
    answer = b""
    while chunk := connection.recv(65536):
        answer += chunk
open("/config/inflight", "wb").write(answer)
' "${USERNAME}" "${PASSWORD}"
for _ in $(seq 100); do
    [ -e "${WORK}/config/started" ] && break
    sleep 0.1
done
stop_app "docker stop"
[ "${STOP_SECONDS}" -ge 3 ] && pass "等了在途请求" || fail "没有等在途请求"
includes "在途请求做完" "access_token" "$(cat "${WORK}/config/inflight" 2>&1)"
docker start "${NAME}" > /dev/null
wait_healthy "再次启动"
[ -n "$(token)" ] && pass "重启后原来的账号仍可登录" || fail "重启后原来的账号不能登录"
LOGS="$(docker logs "${NAME}" 2>&1)"
for secret in "${PASSWORD}" "${API_KEY}" selftest-db; do
    case "${LOGS}" in *"${secret}"*) fail "容器日志里有口令或密钥" ;; esac
done
sleep 20
echo "空闲内存（启动约 20 秒后，仅供参考）：$(docker stats --no-stream --format '{{.MemUsage}}' "${NAME}")"
in_app sh -c 'for d in /proc/[0-9]*; do
    awk -v n="$(tr "\0" " " < "$d/cmdline" | cut -c1-60)" "/^VmRSS/{print \"  \" \$2 \" kB  \" n}" "$d/status"
done 2> /dev/null' | sort -rn
stop_app "再次停止"

echo "== 错误提示"
docker run --name "${NAME}-ro" --network none -v "${WORK}/config:/config:ro" "${IMAGE}" > "${WORK}/ro" 2>&1
expect "配置目录只读时的退出码" 1 "$?"
includes "说明是只读" "不能写入" "$(cat "${WORK}/ro")"
includes "不允许用 --user 启动服务" "以 root 启动" "$(docker run --rm --network none --user 1000:1000 "${IMAGE}" 2>&1)"
includes "端口写错" "NGINX_PORT" "$(docker run --rm --network none -e NGINX_PORT=80x "${IMAGE}" 2>&1)"

echo "== 大小"
docker image inspect -f '{{.Architecture}} {{.Size}}' "${IMAGE}" | awk '{printf "架构 %s，%.0f MB\n", $1, $2 / 1000000}'
docker history --format '{{.Size}}\t{{.CreatedBy}}' "${IMAGE}" | grep -v '^0B' | cut -c1-120

[ "${FAILED}" -eq 0 ] && echo "自检通过" || echo "自检没有通过"
exit "${FAILED}"
