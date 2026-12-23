# shellcheck shell=bash
# 容器入口的公共函数：日志与部署配置的读取。
#
# 优先级与 Python 版相同：容器环境变量（空字符串也算设置过）、${CONFIG_DIR}/app.env、内置默认值。变量的值只当作文本：
# 不经 eval，不写进日志。

log_info() { printf '[INFO] %s\n' "$*"; }
log_warn() { printf '[WARN] %s\n' "$*" >&2; }
log_error() { printf '[ERROR] %s\n' "$*" >&2; }

is_truthy() {
    case "${1,,}" in
        true | 1 | yes) return 0 ;;
        *) return 1 ;;
    esac
}

# 入口需要的变量与默认值；其余变量由主程序自己读 app.env。
declare -gA CONTROL_DEFAULTS=(
    [PROXY_HOST]=""
    [MOVIEPILOT_FORCE_CHOWN]="false"
    [MOVIEPILOT_BROWSER_DOWNLOAD]="true"
    [ENABLE_SSL]="false"
    [AUTO_ISSUE_CERT]="false"
    [SSL_DOMAIN]=""
    [SSL_EMAIL]=""
    [DNS_PROVIDER]=""
    [SSL_NGINX_PORT]="443"
    [NGINX_PORT]="3000"
    [PORT]="3001"
    [NGINX_CLIENT_MAX_BODY_SIZE]="50m"
)

trim() {
    local text="$1"
    text="${text#"${text%%[![:space:]]*}"}"
    printf '%s' "${text%"${text##*[![:space:]]}"}"
}

# 解析 app.env 里等号右边的文本，结果放进 PARSED_VALUE。规则同 Python 版：整个值由单引号包裹时原样取出（\' 还原为 '），
# 否则去掉「空白 + #」开始的行尾注释。返回 1 表示值没有用单引号包裹。
parse_env_value() {
    local value
    value="$(trim "$1")"
    if [[ ! ("${value:0:1}" == "'" && "${value: -1}" == "'") ]]; then
        if [[ "${value}" =~ ^(.*)[[:space:]]+# ]]; then
            value="$(trim "${BASH_REMATCH[1]}")"
        elif [[ "${value:0:1}" == "#" ]]; then
            value=""
        fi
    fi
    if [[ ${#value} -ge 2 && "${value:0:1}" == "'" && "${value: -1}" == "'" ]]; then
        value="${value:1:${#value}-2}"
        PARSED_VALUE="${value//"\\'"/"'"}"
        return 0
    fi
    PARSED_VALUE="${value}"
    [ -z "${value}" ]
}

# 读取配置并设置同名的 shell 变量（不导出，主程序仍以自己的规则读取）。
load_config() {
    local env_file="${CONFIG_DIR}/app.env"
    local line name number=0
    declare -A from_file=()

    if [ -f "${env_file}" ]; then
        while IFS= read -r line || [ -n "${line}" ]; do
            number=$((number + 1))
            [ "${number}" -ne 1 ] || line="${line#$'\xEF\xBB\xBF'}"
            line="${line%$'\r'}"
            [[ "${line}" =~ ^[[:space:]]*(#|$) ]] && continue
            # 不回显内容：写错的行里可能有密钥。
            if [[ ! "${line}" =~ ^[[:space:]]*([A-Za-z_][A-Za-z0-9_]*)[[:space:]]*=(.*)$ ]]; then
                log_warn "跳过 app.env 第 ${number} 行：格式不正确"
                continue
            fi
            name="${BASH_REMATCH[1]}"
            [[ -n "${CONTROL_DEFAULTS[${name}]+x}" || "${name}" == ACME_ENV_* ]] || continue
            parse_env_value "${BASH_REMATCH[2]}" ||
                log_warn "app.env 第 ${number} 行的 ${name} 没有用单引号包裹，按字面值使用"
            from_file["${name}"]="${PARSED_VALUE}"
        done < "${env_file}"
    fi

    for name in "${!CONTROL_DEFAULTS[@]}"; do
        [ -z "${!name+x}" ] || continue
        if [[ -n "${from_file[${name}]+x}" ]]; then
            declare -g "${name}=${from_file[${name}]}"
        else
            declare -g "${name}=${CONTROL_DEFAULTS[${name}]}"
        fi
    done
    # 域名服务商的凭据只来自 app.env 或环境变量，没有默认值。
    for name in "${!from_file[@]}"; do
        [[ "${name}" == ACME_ENV_* && -z "${!name+x}" ]] || continue
        declare -g "${name}=${from_file[${name}]}"
    done
}

require_match() {
    local name="$1" pattern="$2" hint="$3"
    [[ "${!name}" =~ ${pattern} ]] && return 0
    log_error "${name} 的值不正确：${hint}"
    return 1
}

require_port() {
    require_match "$1" '^[0-9]{1,5}$' "应为 1 到 65535 的端口号" || return 1
    [ "$((10#${!1}))" -ge 1 ] && [ "$((10#${!1}))" -le 65535 ] && return 0
    log_error "$1 的值不正确：应为 1 到 65535 的端口号"
    return 1
}

# 这些值会写进 nginx 配置或用来切换用户，先核对形状。
validate_config() {
    require_match PUID '^[0-9]{1,10}$' "应为数字" &&
        require_match PGID '^[0-9]{1,10}$' "应为数字" &&
        require_match UMASK '^[0-7]{1,4}$' "应为八进制数字，例如 022" &&
        require_port NGINX_PORT &&
        require_port PORT &&
        require_port SSL_NGINX_PORT &&
        require_match NGINX_CLIENT_MAX_BODY_SIZE '^[0-9]+[kKmMgG]?$' "应为大小，例如 50m" &&
        require_match SSL_DOMAIN '^[A-Za-z0-9.*_-]*$' "应为域名" &&
        require_match CONFIG_DIR '^/[^"$\]*$' "应为绝对路径，且不能含双引号、反斜杠和美元符号" ||
        return 1
    if [ "${ENABLE_SSL}" != "true" ] && is_truthy "${ENABLE_SSL}"; then
        log_warn "ENABLE_SSL 只认小写的 true（与 Python 版相同），本次不启用 HTTPS"
    fi
}
