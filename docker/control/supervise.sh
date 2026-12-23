# shellcheck shell=bash
# 托管 nginx 与主程序。
#
# | 情况 | 处理 |
# |---|---|
# | 收到 SIGTERM/SIGINT | 只转给主程序，不设时限地等它收尾；期间 nginx 照常转发，主程序退出后再停 nginx，容器以主程序的退出码退出 |
# | 主程序以 75 退出（网页或命令请求重启） | 停 nginx，由入口从头执行一遍，重新读取 app.env |
# | 主程序以 0 退出 | 视为主动停止，容器以 0 退出 |
# | 主程序或 nginx 异常退出 | 隔 1、2、4…30 秒拉起；连续 10 次都没有运行满一分钟时，停掉另一个，容器以它的退出码退出 |
#
# 容器里不会只剩 nginx：主程序不在运行时，要么正在等待拉起，要么容器已经退出。

RESTART_EXIT_CODE=75
STEADY_SECONDS="${STEADY_SECONDS:-60}"
MAX_QUICK_FAILURES="${MAX_QUICK_FAILURES:-10}"
MAX_RESTART_DELAY="${MAX_RESTART_DELAY:-30}"
NGINX_STOP_SECONDS="${NGINX_STOP_SECONDS:-10}"

STOPPING=false
BACKEND_PID=""
NGINX_PID=""
declare -A STARTED_AT=() QUICK_FAILURES=()

# setsid 让子进程离开入口的进程组：终端 Ctrl+C 或发给整组的信号不会越过入口直接送到 nginx。
start_nginx() {
    setsid "${NGINX_BIN:-/usr/sbin/nginx}" -g "daemon off;" &
    NGINX_PID=$!
    STARTED_AT[nginx]=${SECONDS}
}

start_backend() {
    (
        umask "${UMASK}"
        export MOVIEPILOT_RESTART_MANAGED=true
        as_user_exec setsid "${BACKEND_BIN:-/app/moviepilot}"
    ) &
    BACKEND_PID=$!
    STARTED_AT[backend]=${SECONDS}
}

# as_user 的 exec 版：不留中间进程，记下的进程号就是主程序。
as_user_exec() {
    if [ "${START_NOGOSU:-false}" = "true" ]; then
        exec "$@"
    fi
    exec setpriv --reuid="${PUID}" --regid="${PGID}" --clear-groups "$@"
}

request_stop() {
    if [ "${STOPPING}" = "false" ]; then
        log_info "收到停止请求，等待主程序收尾"
    fi
    STOPPING=true
    [ -z "${BACKEND_PID}" ] || kill -TERM "${BACKEND_PID}" 2> /dev/null || true
}

stop_nginx() {
    [ -n "${NGINX_PID}" ] || return 0
    kill -TERM "${NGINX_PID}" 2> /dev/null || true
    local deadline=$((SECONDS + NGINX_STOP_SECONDS))
    while kill -0 "${NGINX_PID}" 2> /dev/null; do
        if [ "${SECONDS}" -ge "${deadline}" ]; then
            kill -KILL "${NGINX_PID}" 2> /dev/null || true
            break
        fi
        sleep 0.1
    done
    NGINX_PID=""
}

# 停机途中等主程序退出，返回它的退出码。
finish_backend() {
    local status
    while kill -0 "${BACKEND_PID}" 2> /dev/null; do
        wait "${BACKEND_PID}"
    done
    # 上面的 wait 可能是被信号打断的，再取一次真正的退出码。
    wait "${BACKEND_PID}"
    status=$?
    BACKEND_PID=""
    return "${status}"
}

# 记一次异常退出并等待；返回 1 表示不再拉起。等待期间收到停止请求立即返回。
back_off() {
    local name="$1" status="$2" failures delay
    if [ $((SECONDS - STARTED_AT[${name}])) -ge "${STEADY_SECONDS}" ]; then
        QUICK_FAILURES[${name}]=0
    fi
    failures=$((${QUICK_FAILURES[${name}]:-0} + 1))
    QUICK_FAILURES[${name}]=${failures}
    if [ "${failures}" -ge "${MAX_QUICK_FAILURES}" ]; then
        log_error "${name} 连续 ${failures} 次启动后很快退出（退出码 ${status}），容器退出"
        return 1
    fi
    delay=$((failures > 5 ? MAX_RESTART_DELAY : 1 << (failures - 1)))
    [ "${delay}" -le "${MAX_RESTART_DELAY}" ] || delay="${MAX_RESTART_DELAY}"
    log_warn "${name} 异常退出（退出码 ${status}），${delay} 秒后重新启动"
    local deadline=$((SECONDS + delay))
    while [ "${STOPPING}" = "false" ] && [ "${SECONDS}" -lt "${deadline}" ]; do
        sleep 0.2
    done
}

# 运行到需要退出为止，返回容器的退出码；RESTART_EXIT_CODE 表示要重新执行入口。
supervise() {
    local exited status
    trap request_stop TERM INT
    start_nginx
    start_backend
    while :; do
        exited=""
        wait -n -p exited ${BACKEND_PID:+"${BACKEND_PID}"} ${NGINX_PID:+"${NGINX_PID}"}
        status=$?
        if [ "${exited}" = "${BACKEND_PID}" ]; then
            BACKEND_PID=""
            if [ "${STOPPING}" = "true" ] || [ "${status}" -eq 0 ] || [ "${status}" -eq "${RESTART_EXIT_CODE}" ]; then
                stop_nginx
                # 重启途中收到停止请求：不再启动。
                if [ "${STOPPING}" = "true" ] && [ "${status}" -eq "${RESTART_EXIT_CODE}" ]; then
                    status=0
                fi
                return "${status}"
            fi
            if ! back_off backend "${status}"; then
                stop_nginx
                return "${status}"
            fi
            if [ "${STOPPING}" = "true" ]; then
                stop_nginx
                return 0
            fi
            start_backend
        elif [ -n "${exited}" ] && [ "${exited}" = "${NGINX_PID}" ]; then
            NGINX_PID=""
            [ "${STOPPING}" = "false" ] || continue
            if ! back_off nginx "${status}"; then
                request_stop
                finish_backend || true
                return "$((status == 0 ? 1 : status))"
            fi
            [ "${STOPPING}" = "true" ] || start_nginx
        fi
    done
}
