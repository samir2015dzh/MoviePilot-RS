# shellcheck shell=bash
# HTTPS 证书：自动签发（acme.sh，DNS 验证）或手动放置。流程同 Python 版，凭据只在签发用的子 shell 里导出。

run_acme() {
    LE_WORKING_DIR="${ACME_HOME}" LE_CONFIG_HOME="${ACME_HOME}/data" LE_CERT_HOME="${CERT_DIR}" \
        "${ACME_HOME}/acme.sh" --home "${ACME_HOME}" "$@"
}

install_acme() {
    [ ! -f "${ACME_HOME}/acme.sh" ] || return 0
    local -a options=(--install-online)
    if [ -n "${SSL_EMAIL}" ]; then
        options+=(--accountemail "${SSL_EMAIL}")
    else
        log_warn "没有设置 SSL_EMAIL，收不到证书过期提醒"
    fi
    log_info "下载并安装 acme.sh"
    # 先下载完整再执行，下载中断时不会执行半截脚本。
    local script
    script="$(curl -fsSL --retry 3 https://get.acme.sh)" || return 1
    printf '%s\n' "${script}" |
        LE_WORKING_DIR="${ACME_HOME}" LE_CONFIG_HOME="${ACME_HOME}/data" LE_CERT_HOME="${CERT_DIR}" \
            sh -s -- "${options[@]}" || return 1
    [ -f "${ACME_HOME}/acme.sh" ]
}

# 把 ACME_ENV_XXX 以 XXX 为名导出给 acme.sh；只在子 shell 里调用。
export_acme_credentials() {
    local name key
    while IFS= read -r name; do
        key="${name#ACME_ENV_}"
        if [[ "${key}" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
            export "${key}=${!name}"
        else
            log_warn "跳过不能用作变量名的 ${name}"
        fi
    done < <(compgen -A variable ACME_ENV_)
}

issue_cert() {
    local target="${CERT_DIR}/${SSL_DOMAIN}"
    if [ -z "${DNS_PROVIDER}" ]; then
        log_error "自动签发证书需要设置 DNS_PROVIDER"
        return 1
    fi
    log_info "签发证书：${SSL_DOMAIN}（DNS 验证：${DNS_PROVIDER}）"
    (
        export_acme_credentials
        run_acme --issue --dns "${DNS_PROVIDER}" --domain "${SSL_DOMAIN}" --force
    ) || {
        log_error "证书签发失败"
        return 1
    }
    run_acme --install-cert --domain "${SSL_DOMAIN}" \
        --key-file "${target}/privkey.pem" --fullchain-file "${target}/fullchain.pem" \
        --reloadcmd "nginx -s reload 2>/dev/null || true" || {
        log_error "证书安装失败"
        return 1
    }
}

# nginx 固定读 certs/latest；手动放在这里的同名目录改名保留。
link_latest_cert() {
    local latest="${CERT_DIR}/latest"
    if [ -e "${latest}" ] && [ ! -L "${latest}" ]; then
        mv "${latest}" "${latest}.manual-$(date +%Y%m%d%H%M%S)" || return 1
        log_warn "原有的 ${latest} 已改名保留，改用自动签发的证书"
    fi
    ln -sfn "${CERT_DIR}/${SSL_DOMAIN}" "${latest}"
}

# 每天 3 点检查续期；配置不成时只警告，已有证书照常使用。
schedule_renewal() {
    if ! printf '0 3 * * * root LE_WORKING_DIR=%q LE_CONFIG_HOME=%q LE_CERT_HOME=%q %q --cron --home %q\n' \
        "${ACME_HOME}" "${ACME_HOME}/data" "${CERT_DIR}" "${ACME_HOME}/acme.sh" "${ACME_HOME}" \
        > /etc/cron.d/acme || ! chmod 644 /etc/cron.d/acme; then
        log_warn "不能写入续期任务，证书到期前需要手动更新"
        return 0
    fi
    # 入口重新执行时 cron 可能已经在运行。
    if ! { [ -s /run/crond.pid ] && kill -0 "$(< /run/crond.pid)" 2> /dev/null; } && ! cron; then
        log_warn "cron 启动失败，证书到期前需要手动更新"
    fi
}

prepare_cert() {
    [ "${ENABLE_SSL}" = "true" ] || return 0
    CERT_DIR="${CONFIG_DIR%/}/certs"
    ACME_HOME="${CONFIG_DIR%/}/acme.sh"
    if [ "${AUTO_ISSUE_CERT}" = "true" ]; then
        if [ -z "${SSL_DOMAIN}" ]; then
            log_error "已启用自动签发证书，但没有设置 SSL_DOMAIN"
            return 1
        fi
        mkdir -p "${CERT_DIR}/${SSL_DOMAIN}" || return 1
        install_acme || {
            log_error "acme.sh 安装失败"
            return 1
        }
        if [ ! -f "${CERT_DIR}/${SSL_DOMAIN}/fullchain.pem" ] || [ ! -f "${CERT_DIR}/${SSL_DOMAIN}/privkey.pem" ]; then
            issue_cert || return 1
        fi
        link_latest_cert || return 1
        schedule_renewal
    elif [ ! -f "${CERT_DIR}/latest/fullchain.pem" ] || [ ! -f "${CERT_DIR}/latest/privkey.pem" ]; then
        log_error "已启用 HTTPS，但没有证书：请把 fullchain.pem 和 privkey.pem 放进 ${CERT_DIR}/latest"
        return 1
    fi
}
