# shellcheck shell=bash
# 运行用户与文件权限。只处理配置目录和站点资源目录，不碰下载目录与媒体库。

# 在容器里有自己挂载点的目录（可能是挂到配置目录下面的媒体库），一个一行；可用 MOUNTINFO 指定测试文件。
mount_points() {
    local path
    while read -r _ _ _ _ path _; do
        printf '%b\n' "${path//\\/\\0}"
    done < "${MOUNTINFO:-/proc/self/mountinfo}"
}

# 按 PUID、PGID 调整 moviepilot 用户（nginx 的工作进程也用它）。
apply_user_ids() {
    groupmod -o -g "${PGID}" moviepilot && usermod -o -u "${PUID}" moviepilot > /dev/null
}

# 把一个目录下所有者不对的条目改成运行用户，不进入单独挂载的子目录，也不进入额外给出的目录；符号链接只改自身。
# 用法：chown_tree <目录> [跳过的目录…]
chown_tree() {
    local root="$1" path
    shift
    local -a prune=()
    for path in "$@"; do
        prune+=(-path "$(find_literal "${path}")" -prune -o)
    done
    while IFS= read -r path; do
        [[ "${path}" == "${root%/}"/* ]] || continue
        log_info "不修改单独挂载的目录：${path}"
        prune+=(-path "$(find_literal "${path}")" -prune -o)
    done < <(mount_points)
    find "${root}" "${prune[@]}" \( ! -uid "${PUID}" -o ! -gid "${PGID}" \) \
        -exec chown -h "${PUID}:${PGID}" {} +
}

# find -path 把 *?[\ 当通配符，逐个转义。
find_literal() {
    local text="${1//\\/\\\\}"
    text="${text//\*/\\*}"
    text="${text//\?/\\?}"
    printf '%s' "${text//\[/\\[}"
}

# 以运行用户执行命令，保留环境变量。
as_user() {
    if [ "${START_NOGOSU:-false}" = "true" ]; then
        "$@"
    else
        setpriv --reuid="${PUID}" --regid="${PGID}" --clear-groups "$@"
    fi
}

# 核对运行用户能不能写配置目录；写不了时说明原因并返回失败。
require_writable_config() {
    # shellcheck disable=SC2016
    if as_user bash -c 'probe="$(mktemp "$1/.moviepilot-write.XXXXXX")" && rm -f "${probe}"' _ "${CONFIG_DIR}" 2> /dev/null; then
        return 0
    fi
    log_error "配置目录 ${CONFIG_DIR} 不能写入（运行用户 ${PUID}:${PGID}），无法启动"
    log_error "请检查：挂载是否带了只读选项 :ro；磁盘是否已满；PUID、PGID 是否是这个目录的所有者"
    return 1
}

# 配置目录与站点资源目录归运行用户。改不了（只读、网络盘限制）时不在这里失败，由 require_writable_config 判断。
fix_permissions() {
    local skip=("${CLOAKBROWSER_CACHE_DIR}")
    if is_truthy "${MOVIEPILOT_FORCE_CHOWN}"; then
        log_info "MOVIEPILOT_FORCE_CHOWN 已启用，连同浏览器缓存一起修正所有者"
        skip=()
    fi
    chown_tree "${CONFIG_DIR}" "${skip[@]}" 2> /dev/null ||
        log_warn "配置目录里有文件不能修改所有者"
    # 资源包更新在上级目录里准备好新目录再整个换掉，所以上级目录也要可写。
    chown_tree "${SITE_RESOURCE_PARENT}"
}
