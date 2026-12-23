#!/bin/bash
# 容器脚本的测试：不需要 Docker、root 和网络。用法：bash docker/tests/control.sh
#
# nginx 与主程序用小脚本代替；真实镜像的行为由 docker/selftest.sh 核对。
# 被测函数通过全局变量取配置，shellcheck 看不出它们被用到；模板里的 ${…} 是文字。
# shellcheck disable=SC2034,SC2016,SC2329,SC2030,SC2031

set -u
HERE="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(cd "${HERE}/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
FAILED=0
COUNT=0

for part in env permissions nginx browser cert supervise; do
    # shellcheck source=/dev/null
    . "${HERE}/control/${part}.sh"
done

check() {
    COUNT=$((COUNT + 1))
    if [ "$2" != "$3" ]; then
        FAILED=$((FAILED + 1))
        printf '不符：%s\n  应为 [%s]\n  实为 [%s]\n' "$1" "$2" "$3"
    fi
}

ok() {
    local name="$1"
    shift
    "$@" > "${WORK}/out" 2>&1
    check "${name}" 0 $?
}

rejects() {
    local name="$1"
    shift
    if "$@" > "${WORK}/out" 2>&1; then
        check "${name}" "失败" "成功"
    else
        check "${name}" "失败" "失败"
    fi
}

contains() {
    case "$3" in
        *"$2"*) check "$1" yes yes ;;
        *) check "$1" "含有 $2" "$3" ;;
    esac
}

lacks() {
    case "$3" in
        *"$2"*) check "$1" "不含 $2" "$3" ;;
        *) check "$1" yes yes ;;
    esac
}

# ---------------------------------------------------------------- 配置读取

# 在子 shell 里读取一份 app.env，打印指定变量；环境变量由调用方在子 shell 里设置。
loaded() {
    local name
    load_config > "${WORK}/log" 2>&1
    for name in "$@"; do
        printf '%s=[%s]\n' "${name}" "${!name-未设置}"
    done
}

test_config() {
    CONFIG_DIR="${WORK}/config"
    mkdir -p "${CONFIG_DIR}"
    unset PORT NGINX_PORT SSL_DOMAIN PROXY_HOST ENABLE_SSL ACME_ENV_Token ACME_ENV_Key

    check "没有 app.env 时用默认值" $'PORT=[3001]\nNGINX_PORT=[3000]\nSSL_DOMAIN=[]' \
        "$(loaded PORT NGINX_PORT SSL_DOMAIN)"

    printf '%s\r\n' $'\xEF\xBB\xBFPORT='"'4001'" "NGINX_PORT = '4000' " "SSL_DOMAIN=''" \
        "PROXY_HOST='http://a:b@h:1/#x \\'q\\''" "# 注释" "" "OTHER='忽略'" \
        "ACME_ENV_Token='t\$(touch ${WORK}/pwned)'" > "${CONFIG_DIR}/app.env"
    check "BOM、CRLF、单引号与转义" \
        $'PORT=[4001]\nNGINX_PORT=[4000]\nSSL_DOMAIN=[]\nPROXY_HOST=[http://a:b@h:1/#x \'q\']\nOTHER=[未设置]' \
        "$(loaded PORT NGINX_PORT SSL_DOMAIN PROXY_HOST OTHER)"
    check "域名服务商凭据按原文读取" "ACME_ENV_Token=[t\$(touch ${WORK}/pwned)]" "$(loaded ACME_ENV_Token)"
    check "值里的命令不会执行" no "$([ -e "${WORK}/pwned" ] && echo yes || echo no)"

    check "环境变量优先，空值也算" $'PORT=[5001]\nNGINX_PORT=[]' \
        "$(PORT=5001 NGINX_PORT="" && loaded PORT NGINX_PORT)"
    check "环境变量里的命令不会执行" 'PROXY_HOST=[$(id)`id`]' "$(PROXY_HOST='$(id)`id`' && loaded PROXY_HOST)"

    printf '%s\n' "PORT=4002 # 端口" "NGINX_PORT=#空" "SSL_DOMAIN=a#b" "PROXY_HOST='带 # 号' # 注释" \
        "没有等号 s3cret-line" "ACME_ENV_Key=s3cret-value" "NGINX_CLIENT_MAX_BODY_SIZE='1g'" > "${CONFIG_DIR}/app.env"
    check "没有引号的写法与行尾注释" \
        $'PORT=[4002]\nNGINX_PORT=[]\nSSL_DOMAIN=[a#b]\nPROXY_HOST=[带 # 号]\nNGINX_CLIENT_MAX_BODY_SIZE=[1g]' \
        "$(loaded PORT NGINX_PORT SSL_DOMAIN PROXY_HOST NGINX_CLIENT_MAX_BODY_SIZE)"
    contains "指出写错的行" "第 5 行" "$(cat "${WORK}/log")"
    contains "指出没加引号的键" "ACME_ENV_Key" "$(cat "${WORK}/log")"
    lacks "日志里没有值" "s3cret" "$(cat "${WORK}/log")"
}

# 用法：valid 变量=值…，在合法的基础上改几个再校验
valid() (
    PUID=1000 PGID=1000 UMASK=022 CONFIG_DIR=/config
    rm -f "${WORK}/none"
    unset PORT NGINX_PORT SSL_NGINX_PORT SSL_DOMAIN ENABLE_SSL NGINX_CLIENT_MAX_BODY_SIZE
    for name in "${!CONTROL_DEFAULTS[@]}"; do declare -g "${name}=${CONTROL_DEFAULTS[${name}]}"; done
    for pair in "$@"; do declare -g "${pair}"; done
    validate_config
)

test_validation() {
    ok "默认值合法" valid
    ok "端口可以有前导零" valid PORT=03001
    for pair in PORT= PORT=0 PORT=65536 PORT=80a "NGINX_PORT=80;" SSL_NGINX_PORT=-1 PUID=root PGID= UMASK=9 \
        UMASK=u+x "NGINX_CLIENT_MAX_BODY_SIZE=5m;" "SSL_DOMAIN=a.b; evil" "CONFIG_DIR=config" 'CONFIG_DIR=/c"x'; do
        rejects "拒绝 ${pair}" valid "${pair}"
    done
    valid "PORT=s3cret" > "${WORK}/out" 2>&1
    contains "指出变量名" "PORT" "$(cat "${WORK}/out")"
    lacks "不回显写错的值" "s3cret" "$(cat "${WORK}/out")"
    valid ENABLE_SSL=True > "${WORK}/out" 2>&1
    contains "True 不启用 HTTPS 时提醒" "只认小写" "$(cat "${WORK}/out")"
}

# ---------------------------------------------------------------- nginx 与证书

test_nginx() {
    NGINX_PORT=4000 PORT=4001 NGINX_CLIENT_MAX_BODY_SIZE=1g ENABLE_SSL=false SSL_NGINX_PORT=8443
    CONFIG_DIR=/config SSL_DOMAIN='*.example.org' IPV6_TABLE=/dev/null
    render_nginx_config "${HERE}/nginx.template.conf" "${WORK}/nginx.conf"
    local text
    text="$(< "${WORK}/nginx.conf")"
    contains "前端端口" "listen 4000;" "${text}"
    contains "后端端口" "server 127.0.0.1:4001;" "${text}"
    contains "上传大小" "client_max_body_size 1g;" "${text}"
    lacks "没有剩下的占位符" '${' "${text}"
    lacks "默认没有 HTTPS" "ssl_certificate" "${text}"
    lacks "图标缓存不放 /tmp" "proxy_cache_path /tmp" "${text}"
    ENABLE_SSL=true
    render_nginx_config "${HERE}/nginx.template.conf" "${WORK}/nginx.conf"
    text="$(< "${WORK}/nginx.conf")"
    contains "HTTPS 端口" "listen 8443 ssl;" "${text}"
    contains "HTTPS 域名" "server_name *.example.org;" "${text}"
    contains "监听 IPv6" "listen [::]:8443 ssl;" "${text}"
    IPV6_TABLE="${WORK}/no-ipv6"
    render_nginx_config "${HERE}/nginx.template.conf" "${WORK}/nginx.conf"
    lacks "没有 IPv6 时不监听" "[::]" "$(< "${WORK}/nginx.conf")"
    contains "没有 IPv6 时照常监听 IPv4" "listen 8443 ssl;" "$(< "${WORK}/nginx.conf")"
    contains "证书位置" 'ssl_certificate "/config/certs/latest/fullchain.pem";' "${text}"
}

test_cert() {
    CONFIG_DIR="${WORK}/cert" ENABLE_SSL=true AUTO_ISSUE_CERT=false SSL_DOMAIN="" SSL_EMAIL="" DNS_PROVIDER=""
    rejects "手动证书缺失" prepare_cert
    contains "说明放在哪里" "${CONFIG_DIR}/certs/latest" "$(cat "${WORK}/out")"
    mkdir -p "${CONFIG_DIR}/certs/latest"
    touch "${CONFIG_DIR}/certs/latest/"{fullchain,privkey}.pem
    ok "手动证书" prepare_cert
    AUTO_ISSUE_CERT=true
    rejects "自动签发缺域名" prepare_cert

    # acme.sh 替身：记下参数与环境，安装时生成证书
    SSL_DOMAIN=a.example.org ACME_ENV_CF_Token='tok$(id)'
    mkdir -p "${CONFIG_DIR}/acme.sh"
    cat > "${CONFIG_DIR}/acme.sh/acme.sh" << 'ACME'
#!/bin/bash
printf '%s|%s\n' "$*" "${CF_Token-}" >> "${LE_WORKING_DIR}/calls"
while [ $# -gt 0 ]; do
    case "$1" in --key-file | --fullchain-file) : > "$2" ;; esac
    shift
done
ACME
    chmod +x "${CONFIG_DIR}/acme.sh/acme.sh"
    # shellcheck disable=SC2317,SC2329
    schedule_renewal() { :; }
    rejects "自动签发缺服务商" prepare_cert
    DNS_PROVIDER=dns_cf
    prepare_cert > "${WORK}/out" 2>&1
    check "自动签发" 0 $?
    contains "签发时带上凭据" "--issue --dns dns_cf --domain a.example.org --force|tok\$(id)" "$(cat "${CONFIG_DIR}/acme.sh/calls")"
    check "凭据不留在入口的环境里" "未设置" "${CF_Token-未设置}"
    lacks "日志没有凭据" "tok" "$(cat "${WORK}/out")"
    check "latest 指向签发的证书" "${CONFIG_DIR}/certs/a.example.org" "$(readlink "${CONFIG_DIR}/certs/latest")"
    check "手动证书改名保留" 1 "$(find "${CONFIG_DIR}/certs" -name 'latest.manual-*' | wc -l)"
    : > "${CONFIG_DIR}/acme.sh/calls"
    ok "已有证书时不再签发" prepare_cert
    check "没有调用 acme.sh" "" "$(cat "${CONFIG_DIR}/acme.sh/calls")"
}

# ---------------------------------------------------------------- 权限与浏览器目录

test_permissions() {
    PUID="$(id -u)" PGID="$(id -g)"
    local config="${WORK}/perm" calls="${WORK}/chowned"
    mkdir -p "${config}/logs" "${config}/media lib/sub" "${config}/cache[1]/x"
    touch "${config}/app.env" "${config}/media lib/sub/a.mkv" "${config}/cache[1]/x/b"
    printf '1 2 0:1 / %s rw - ext4 a rw\n' "/" "${config}" "${config}/media\\040lib" "${config}-other" > "${WORK}/mounts"
    # 假装所有文件的所有者都不对，chown 只记下要改的路径
    export calls
    cat > "${WORK}/chown" << 'FAKE'
#!/bin/bash
printf '%s\n' "${@:3}" >> "${calls}"
FAKE
    chmod +x "${WORK}/chown"
    : > "${calls}"
    (PUID=$((PUID + 1)) MOUNTINFO="${WORK}/mounts" PATH="${WORK}:${PATH}" chown_tree "${config}" "${config}/cache[1]") > "${WORK}/out"
    check "跳过单独挂载的目录与浏览器缓存" "$(printf '%s\n' "${config}" "${config}/app.env" "${config}/logs")" "$(sort "${calls}")"
    contains "日志说明跳过了哪里" "${config}/media lib" "$(cat "${WORK}/out")"
    : > "${calls}"
    (MOUNTINFO="${WORK}/mounts" PATH="${WORK}:${PATH}" chown_tree "${config}") > /dev/null
    check "所有者正确时什么都不改" "" "$(cat "${calls}")"

    START_NOGOSU=true CONFIG_DIR="${config}"
    ok "可写的配置目录" require_writable_config
    check "探测文件已删除" "" "$(find "${config}" -name '.moviepilot-write*')"
    CONFIG_DIR="${WORK}/missing"
    rejects "不可写的配置目录" require_writable_config
    contains "说明原因" "只读" "$(cat "${WORK}/out")"
}

test_browser() {
    START_NOGOSU=true CONFIG_DIR="${WORK}/br" HOME="${WORK}/home" MOUNTINFO="${WORK}/nomounts"
    mkdir -p "${CONFIG_DIR}/.browser/cloakbrowser" "${HOME}/.cloakbrowser"
    : > "${MOUNTINFO}"
    # 解释器替身：目录里有 ready 就算内核已就绪
    cat > "${WORK}/python" << 'PY'
#!/bin/bash
case "$1" in
    -c) [ -e "${CLOAKBROWSER_CACHE_DIR}/ready" ] ;;
    -m) printf '%s|%s\n' "$*" "${HTTPS_PROXY-}" >> "${CLOAKBROWSER_CACHE_DIR}/calls"; exit "${INSTALL_STATUS:-0}" ;;
esac
PY
    chmod +x "${WORK}/python"
    SITEBRIDGE_PYTHON="${WORK}/python"
    chosen() { (unset CLOAKBROWSER_CACHE_DIR && resolve_browser_cache > /dev/null && printf '%s' "${CLOAKBROWSER_CACHE_DIR}"); }
    check "新安装放配置目录" "${CONFIG_DIR}/.browser/cloakbrowser" "$(chosen)"
    printf '1 2 0:1 / %s rw - ext4 a rw\n' "${HOME}/.cloakbrowser" > "${MOUNTINFO}"
    check "沿用旧位置的挂载" "${HOME}/.cloakbrowser" "$(chosen)"
    touch "${CONFIG_DIR}/.browser/cloakbrowser/ready"
    check "配置目录里已有的优先" "${CONFIG_DIR}/.browser/cloakbrowser" "$(chosen)"
    check "显式设置优先并规范化" "${WORK}/x" "$(CLOAKBROWSER_CACHE_DIR="${WORK}/a/../x/" && resolve_browser_cache > /dev/null && printf '%s' "${CLOAKBROWSER_CACHE_DIR}")"
    for bad in relative / "${CONFIG_DIR}/" "${HOME}/."; do
        CLOAKBROWSER_CACHE_DIR="${bad}"
        rejects "拒绝缓存目录 ${bad}" resolve_browser_cache
    done

    CLOAKBROWSER_CACHE_DIR="${WORK}/kernel" MOVIEPILOT_BROWSER_DOWNLOAD=true PROXY_HOST=http://u:s3cret@proxy:1
    mkdir -p "${CLOAKBROWSER_CACHE_DIR}"
    (unset HTTPS_PROXY https_proxy && download_browser) > "${WORK}/out" 2>&1
    check "经 PROXY_HOST 下载" "-m cloakbrowser install|${PROXY_HOST}" "$(cat "${CLOAKBROWSER_CACHE_DIR}/calls")"
    lacks "日志没有代理口令" "s3cret" "$(cat "${WORK}/out")"
    (export INSTALL_STATUS=1 && download_browser) > "${WORK}/out" 2>&1
    check "下载失败不影响启动" 0 $?
    contains "说明会重试" "重试" "$(cat "${WORK}/out")"
    : > "${CLOAKBROWSER_CACHE_DIR}/calls"
    MOVIEPILOT_BROWSER_DOWNLOAD=false
    download_browser > /dev/null
    MOVIEPILOT_BROWSER_DOWNLOAD=true
    touch "${CLOAKBROWSER_CACHE_DIR}/ready"
    download_browser > /dev/null
    check "关闭或已就绪时不下载" "" "$(cat "${CLOAKBROWSER_CACHE_DIR}/calls")"
}

# ---------------------------------------------------------------- 托管

NGINX_SCRIPT='trap "event nginx-stop; exit 0" TERM; event nginx-start; while :; do sleep 0.05; done'

# 在后台运行托管循环。$1 为主程序替身的脚本，$2 为 nginx 替身的脚本；输出在 ${WORK}/out，事件在 ${WORK}/events。
start_supervisor() {
    : > "${WORK}/events"
    printf '#!/bin/bash\nevent() { printf "%%s\\n" "$*" >> "%s/events"; }\n%s\n' "${WORK}" "$1" > "${WORK}/backend"
    printf '#!/bin/bash\nevent() { printf "%%s\\n" "$*" >> "%s/events"; }\n%s\n' "${WORK}" "${2:-${NGINX_SCRIPT}}" > "${WORK}/nginx"
    chmod +x "${WORK}/backend" "${WORK}/nginx"
    BACKEND_BIN="${WORK}/backend" NGINX_BIN="${WORK}/nginx" START_NOGOSU=true UMASK=027 \
        MAX_QUICK_FAILURES=3 MAX_RESTART_DELAY="${DELAY:-0}" STEADY_SECONDS="${STEADY:-60}" NGINX_STOP_SECONDS=1 \
        HERE="${HERE}" bash -c '
        . "${HERE}/control/env.sh"; . "${HERE}/control/supervise.sh"
        supervise; status=$?
        printf "%s\n" "${status}" > "'"${WORK}"'/status"
        exit "${status}"' > "${WORK}/out" 2>&1 &
    SUPERVISOR=$!
}

wait_event() {
    local _
    for _ in $(seq 200); do
        grep -qx -- "$1" "${WORK}/events" && return 0
        sleep 0.05
    done
    check "等到事件 $1" yes "$(tr '\n' ' ' < "${WORK}/events")"
}

finished() {
    wait "${SUPERVISOR}"
    check "$1" "$2" $?
}

test_supervise() {
    # 停止：等主程序做完再停 nginx；重复的信号照转，不缩短等待
    start_supervisor 'stop() { event "term umask=$(umask) managed=${MOVIEPILOT_RESTART_MANAGED}"; count=$((count + 1)); }
        count=0; trap stop TERM; event start
        while [ "${count}" -lt 1 ]; do sleep 0.05; done
        for _ in $(seq 20); do sleep 0.05; done
        event "done ${count}"; exit 0'
    wait_event start
    wait_event nginx-start
    kill -TERM "${SUPERVISOR}"
    sleep 0.3
    kill -TERM "${SUPERVISOR}"
    finished "停止后的退出码" 0
    check "收尾顺序" "$(printf '%s\n' "term umask=0027 managed=true" "term umask=0027 managed=true" "done 2" nginx-stop)" \
        "$(grep -v start "${WORK}/events")"

    # 重复多次，覆盖信号与退出撞在一起的情形
    local round
    for round in $(seq 15); do
        start_supervisor 'trap "exit 0" TERM; event start; while :; do sleep 0.01; done'
        wait_event start
        kill -TERM "${SUPERVISOR}"
        kill -TERM "${SUPERVISOR}" 2> /dev/null
        finished "连续停止第 ${round} 次" 0
    done

    # 主程序收尾后的退出码原样返回
    start_supervisor 'trap "exit 7" TERM; event start; while :; do sleep 0.05; done'
    wait_event start
    kill -TERM "${SUPERVISOR}"
    finished "收尾出错时的退出码" 7

    # 主程序自己退出
    start_supervisor 'exit 75'
    finished "请求重启" 75
    check "重启后没有剩下 nginx" 0 "$(pgrep -fc "${WORK}/nginx")"
    start_supervisor 'while ! grep -qx nginx-start "'"${WORK}"'/events"; do sleep 0.05; done; exit 75'
    finished "请求重启" 75
    check "重启前停掉 nginx" 1 "$(grep -c nginx-stop "${WORK}/events")"
    start_supervisor 'exit 0'
    finished "主动停止" 0

    # 异常退出：拉起，连续失败后容器退出，不剩下 nginx
    start_supervisor 'event start; exit 9'
    finished "连续失败的退出码" 9
    check "失败次数" 3 "$(grep -cx start "${WORK}/events")"
    check "没有剩下 nginx" 1 "$(grep -c nginx-stop "${WORK}/events")"
    start_supervisor 'event start; [ "$(grep -cx start "'"${WORK}"'/events")" -gt 1 ] || kill -KILL $$; trap "exit 0" TERM; event back; while :; do sleep 0.05; done'
    wait_event back
    kill -TERM "${SUPERVISOR}"
    finished "被杀后拉起，再正常停止" 0
    STEADY=0 start_supervisor 'event start; [ "$(grep -cx start "'"${WORK}"'/events")" -gt 5 ] && exit 0; exit 9'
    finished "运行够久后重新计数" 0

    # nginx 异常退出：拉起；一直起不来时先让主程序收尾
    start_supervisor 'trap "event backend-stop; exit 0" TERM; event start; while :; do sleep 0.05; done' 'event nginx-start; exit 4'
    finished "nginx 起不来的退出码" 4
    check "nginx 重试次数" 3 "$(grep -c nginx-start "${WORK}/events")"
    check "主程序正常收尾" 1 "$(grep -c backend-stop "${WORK}/events")"

    # 等待拉起期间收到停止请求
    DELAY=30 start_supervisor 'event start; exit 9'
    wait_event start
    kill -TERM "${SUPERVISOR}" 2> /dev/null
    wait "${SUPERVISOR}"
    check "等待期间停止后没有剩下 nginx" 1 "$(grep -c nginx-stop "${WORK}/events")"
}

# ---------------------------------------------------------------- 镜像名、参数与文件

test_files() {
    check "正式镜像名与标签" "$(printf '%s\n' "someone/moviepilot-rs:0.1.0-abcdef0" "someone/moviepilot-rs:beta")" \
        "$(bash "${HERE}/image-ref.sh" someone 0.1.0 abcdef0123456789abcdef0123456789abcdef01)"
    for bad in "" "a/moviepilot" "a b" "someone/moviepilot-v3:latest#" "A"; do
        rejects "拒绝用户名 [${bad}]" bash "${HERE}/image-ref.sh" "${bad}" 0.1.0 abcdef0123456789abcdef0123456789abcdef01
    done
    rejects "拒绝版本 latest" bash "${HERE}/image-ref.sh" someone latest abcdef0123456789abcdef0123456789abcdef01
    rejects "拒绝不完整的提交号" bash "${HERE}/image-ref.sh" someone 0.1.0 abc
    for name in moviepilot-rs:beta moviepilot-rs:0.1.0-abcdef0; do
        ok "允许 ${name}" bash "${HERE}/image-ref.sh" --check "someone/${name}"
    done
    for name in moviepilot:beta moviepilot-v3:beta moviepilot-v3t:beta moviepilot-rs:latest moviepilot-rs moviepilot-rs2:beta x/moviepilot-rs:beta; do
        rejects "拒绝 ${name}" bash "${HERE}/image-ref.sh" --check "someone/${name}"
    done

    local toolchain
    toolchain="$(sed -n 's/^channel = "\(.*\)"$/\1/p' "${ROOT}/rust-toolchain.toml")"
    contains "构建用的 Rust 与固定工具链一致" "rust:${toolchain}-slim-trixie@sha256:" "$(cat "${HERE}/Dockerfile")"
    contains "构建时不换工具链" "RUSTUP_TOOLCHAIN=${toolchain}" "$(cat "${HERE}/Dockerfile")"
    check "内置插件用到的图标都进镜像" \
        "$(sed -n -e 's/^    icon: "\([^/"]*\)\.png",$/\1/p' -e 's/^        card("\([a-z]*\)", .*/\1/p' "${ROOT}"/crates/mp-plugin-*/src/*.rs |
            LC_ALL=C sort | tr '\n' ' ')" \
        "$(sed -n 's/^    for file in \(Chrome_A .*\); do.*/\1/p' "${HERE}/Dockerfile" | tr ' ' '\n' | LC_ALL=C sort | tr '\n' ' ')"
    check "requirements.txt 每个包都有哈希" "$(grep -c == "${HERE}/requirements.txt")" \
        "$(grep -A1 == "${HERE}/requirements.txt" | grep -c -- '--hash=sha256:')"
    check "脚本不使用 eval" "" "$(grep -nE '(^|[^a-z])eval([^a-z]|$)' "${HERE}"/*.sh "${HERE}"/control/*.sh "${HERE}/moviepilot" | grep -v '#')"
    local script
    for script in "${HERE}"/*.sh "${HERE}"/control/*.sh "${HERE}/moviepilot"; do
        ok "语法 ${script##*/}" bash -n "${script}"
    done
}

for suite in config validation nginx cert permissions browser supervise files; do
    # 每组在子 shell 里跑，互不影响；计数经文件带回。
    (
        COUNT=0 FAILED=0
        "test_${suite}"
        printf '%s %s\n' "${COUNT}" "${FAILED}" > "${WORK}/counts"
    )
    read -r count failed < "${WORK}/counts"
    COUNT=$((COUNT + count))
    FAILED=$((FAILED + failed))
done
printf '共 %s 项，%s 项不符\n' "${COUNT}" "${FAILED}"
[ "${FAILED}" -eq 0 ]
