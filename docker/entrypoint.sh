#!/bin/bash
# 容器入口：没有参数时启动服务；有参数时只执行主程序的子命令，不启动服务，也不改动配置目录。
#
#   docker run --rm … moviepilot-rs precheck
#   docker run --rm … moviepilot-rs moviepilot database list

CONTROL_DIR="${MP_CONTROL_DIR:-/usr/local/lib/moviepilot}"
CONFIG_DIR="${CONFIG_DIR:-/config}"
PUID="${PUID:-0}"
PGID="${PGID:-0}"
UMASK="${UMASK:-000}"
export CONFIG_DIR PUID PGID
# shellcheck disable=SC2034 # 由 permissions.sh 使用
SITE_RESOURCE_PARENT=/app/app/application

for part in env permissions nginx browser cert supervise; do
    # shellcheck source=/dev/null
    . "${CONTROL_DIR}/control/${part}.sh" || exit 1
done

case "${1:-}" in
    "") ;;
    moviepilot) shift && exec /usr/local/bin/moviepilot "$@" ;;
    precheck | doctor | database) exec /usr/local/bin/moviepilot "$@" ;;
    *) exec "$@" ;;
esac

if [ "$(id -u)" -ne 0 ]; then
    log_error "容器要以 root 启动（主程序仍以 PUID、PGID 指定的用户运行）：请去掉 compose 里的 user: 或 docker run 的 --user"
    exit 1
fi

log_info "启动 MoviePilot-RS，配置目录 ${CONFIG_DIR}，运行用户 ${PUID}:${PGID}"
load_config
validate_config || exit 1
apply_user_ids || {
    log_error "不能按 PUID、PGID 调整运行用户"
    exit 1
}
resolve_browser_cache || exit 1
fix_permissions
require_writable_config || exit 1
prepare_browser_cache
prepare_cert || exit 1
render_nginx_config "${CONTROL_DIR}/nginx.template.conf" /etc/nginx/nginx.conf || exit 1
if ! nginx -t -q; then
    log_error "nginx 配置检查没有通过"
    exit 1
fi
# 健康检查按实际端口访问；PORT 可能写在 app.env 里。
mkdir -p /run/moviepilot && printf '%s\n' "${PORT}" > /run/moviepilot/port || exit 1

download_browser &
download_pid=$!
supervise
status=$?
kill "${download_pid}" 2> /dev/null
if [ "${status}" -eq "${RESTART_EXIT_CODE}" ]; then
    log_info "按请求重新启动"
    exec "$0"
fi
log_info "容器退出，退出码 ${status}"
exit "${status}"
