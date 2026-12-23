# shellcheck shell=bash
# 生成 nginx 配置。

https_server() {
    cat <<CONF
server {
        include /etc/nginx/mime.types;
        default_type application/octet-stream;

        listen ${SSL_NGINX_PORT} ssl;
        listen [::]:${SSL_NGINX_PORT} ssl;
        server_name ${SSL_DOMAIN:-moviepilot};

        ssl_certificate "${CONFIG_DIR}/certs/latest/fullchain.pem";
        ssl_certificate_key "${CONFIG_DIR}/certs/latest/privkey.pem";

        ssl_protocols TLSv1.2 TLSv1.3;
        ssl_ciphers 'ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384';
        ssl_prefer_server_ciphers on;
        ssl_session_cache shared:SSL:10m;
        ssl_session_timeout 10m;

        include common.conf;
    }
CONF
}

# 用法：render_nginx_config <模板> <输出>。只替换这四处，模板里 nginx 自己的 $变量 不动。
# shellcheck disable=SC2016
render_nginx_config() {
    local text https="# HTTPS 未启用"
    [ "${ENABLE_SSL}" != "true" ] || https="$(https_server)"
    text="$(< "$1")" || return 1
    text="${text//'${NGINX_PORT}'/"${NGINX_PORT}"}"
    text="${text//'${PORT}'/"${PORT}"}"
    text="${text//'${NGINX_CLIENT_MAX_BODY_SIZE}'/"${NGINX_CLIENT_MAX_BODY_SIZE}"}"
    text="${text//'${HTTPS_SERVER_CONF}'/"${https}"}"
    # 内核关闭了 IPv6 时，监听 [::] 会让 nginx 起不来（Python 版镜像有这个问题）。
    if [ ! -e "${IPV6_TABLE:-/proc/net/if_inet6}" ]; then
        text="$(grep -vE '^[[:space:]]*listen \[::\]:' <<< "${text}")"
    fi
    printf '%s\n' "${text}" > "$2"
}
