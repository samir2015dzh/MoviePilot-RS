# shellcheck shell=bash
# CloakBrowser 内核的缓存目录与首次下载。内核不进镜像。

browser_python() {
    CLOAKBROWSER_CACHE_DIR="$1" as_user "${SITEBRIDGE_PYTHON}" "${@:2}"
}

is_browser_ready() {
    [ -d "$1" ] && browser_python "$1" -c '
import os
from cloakbrowser import binary_info

info = binary_info()
path = info.get("binary_path")
raise SystemExit(0 if info.get("installed") and path and os.access(path, os.X_OK) else 1)
' > /dev/null 2>&1
}

# 选定缓存目录并导出 CLOAKBROWSER_CACHE_DIR。顺序同 Python 版：显式设置、配置目录下已有的、旧位置已有或已挂载的、
# 配置目录下新建。
resolve_browser_cache() {
    local current="${CONFIG_DIR%/}/.browser/cloakbrowser"
    local legacy="${HOME%/}/.cloakbrowser"
    if [ -n "${CLOAKBROWSER_CACHE_DIR:-}" ]; then
        if [[ "${CLOAKBROWSER_CACHE_DIR}" != /* ]]; then
            log_error "CLOAKBROWSER_CACHE_DIR 必须是绝对路径"
            return 1
        fi
        CLOAKBROWSER_CACHE_DIR="$(realpath -ms "${CLOAKBROWSER_CACHE_DIR}")"
        case "${CLOAKBROWSER_CACHE_DIR}" in
            / | "${CONFIG_DIR%/}" | "${HOME%/}")
                log_error "CLOAKBROWSER_CACHE_DIR 必须是单独的目录，不能是 ${CLOAKBROWSER_CACHE_DIR}"
                return 1
                ;;
        esac
    elif ! is_browser_ready "${current}" &&
        { is_browser_ready "${legacy}" || mount_points | grep -qxF -- "${legacy}"; }; then
        CLOAKBROWSER_CACHE_DIR="${legacy}"
    else
        CLOAKBROWSER_CACHE_DIR="${current}"
    fi
    export CLOAKBROWSER_CACHE_DIR
    log_info "浏览器内核目录：${CLOAKBROWSER_CACHE_DIR}"
}

# 建好缓存目录并归运行用户；目录里的内容只有 MOVIEPILOT_FORCE_CHOWN 时才处理。
prepare_browser_cache() {
    local path="${CLOAKBROWSER_CACHE_DIR}"
    if ! mkdir -p "${path}" || ! chown "${PUID}:${PGID}" "${path}"; then
        log_warn "不能准备浏览器内核目录 ${path}，用到浏览器的站点功能不可用"
        return 0
    fi
    [ "${path%/*}" != "${CONFIG_DIR%/}/.browser" ] || chown "${PUID}:${PGID}" "${path%/*}"
}

# 内核不在时下载。在后台执行，不耽误主程序启动；失败时留到第一次用到浏览器时再试。
download_browser() {
    is_truthy "${MOVIEPILOT_BROWSER_DOWNLOAD}" || return 0
    is_browser_ready "${CLOAKBROWSER_CACHE_DIR}" && return 0
    log_info "开始下载浏览器内核，完成前用到浏览器的站点功能会等待"
    local proxy="${HTTPS_PROXY:-${https_proxy:-${PROXY_HOST}}}"
    if [[ "${proxy}" =~ ^https?:// ]]; then
        export HTTPS_PROXY="${proxy}"
    fi
    if browser_python "${CLOAKBROWSER_CACHE_DIR}" -m cloakbrowser install > /dev/null; then
        log_info "浏览器内核已就绪"
    else
        log_warn "浏览器内核下载失败，第一次用到浏览器时会重试"
    fi
}
