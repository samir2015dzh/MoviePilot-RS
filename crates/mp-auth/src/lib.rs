//! 认证与授权（工单 #27）：Python 版 `app/application/security/`、`app/adapters/web/security/`
//! 以及 `app/api/dependencies/{auth,mcpkey}.py` 中与框架无关部分的移植。HTTP 接口与提取器在
//! `mp-api`（`extract`、`routes::{login,mfa,auth}`）。
//!
//! # 模块与 Python 对应
//!
//! | 模块 | Python | 内容 |
//! |---|---|---|
//! | [`token`] | `security/token.py` + `PyJWT` | HS256 签发与校验、认证令牌与资源令牌、`TokenPayload` |
//! | [`password`] | `security/token.py`（bcrypt） | `$2b$` cost 12 哈希；超过 72 字节的旧哈希按截断校验 |
//! | [`otp`] | `security/otp.py` + `pyotp` | TOTP 密钥、绑定 URI、验证码校验、URI 解析 |
//! | [`throttle`] | `security/throttle.py` | 按 (客户端地址, 小写用户名) 的指数退避登录限流 |
//! | [`permissions`] | `schemas/user.py`、`has_web_permission` | 网页权限归一化、登录响应权限投影 |
//! | [`webauthn`] | `security/passkey.py` + `py_webauthn` | 通行密钥选项、注册与认证校验、一次性挑战缓存 |
//! | [`mcpkey`] | `security/mcpkey.py`、`dependencies/mcpkey.py` | 个人 MCP 密钥格式、摘要、权限收敛、限流、来源校验 |
//! | [`mcpkeys`] | `McpKeyAuthService`、`McpApiKeyOper` | 个人 MCP 密钥的创建、列出与吊销（工单 #95） |
//! | [`store`] | 各 Repository | `user`、`passkey`、`mcpapikey` 表的查询（sqlx，SQL 均为静态字符串） |
//! | [`users`] | `UserService`、`SqlAlchemyUserRepository`、`UserConfigOper` 的写操作 | 新增、修改、删除用户与写个人配置（工单 #86） |
//! | [`service`] | `AuthService`、`UserChain.user_authenticate`、`login.py` 初始化、`access.py` | 组合以上能力，供接口层调用 |
//! | [`lax`]、[`b64`] | pydantic 宽松校验、CPython `base64` | 对拍需要的细节 |
//!
//! 算法层全部与 Python 版对拍（`contracts/auth/*.json`，由 `scripts/export_auth_contract.py` 导出）：
//! 相同声明在同一时刻签发的 JWT 逐字节一致，bcrypt、TOTP、WebAuthn 校验结果与错误类别一致。
//!
//! # 与 Python 版的有意差异
//!
//! - **辅助认证与插件**：不支持站点辅助认证（`auxiliary`）和插件登录方式；`/auth/providers` 只有内建
//!   通行密钥，`/auth/exchange` 一律返回 401“认证票据无效或已过期”。
//! - **站点认证等级**：Python 取自闭源站点资源包（`SitesHelper().auth_level`）。这里通过
//!   [`service::AuthService::with_auth_level`] 注入，默认 1（与 `Token.level` 的默认值相同）。
//! - **改密码后令牌立即失效**（工单 #86）：Python 只核对账号是否启用、用户名与超级管理员身份，改密码不影响已签发的
//!   令牌。这里的令牌多带一个凭据指纹（[`token::credential_fingerprint`]），每次校验都与账号当前的密码哈希比对，本人
//!   改密码后也要重新登录。没有指纹的令牌一律拒绝，Python 版签发的令牌因此不能继续使用，迁移后重新登录一次即可；
//!   本版签发的令牌 Python 版仍接受。个人 MCP 密钥不受改密码影响（同 Python）。
//! - **渠道授权令牌**：带 `agent_authorization_id` 的令牌统一 401“渠道授权服务不可用”。Python 版已不再签发，只为升级前
//!   的旧令牌保留了校验。
//! - **令牌载荷类型错误**：声明类型不符合 `TokenPayload` 时 Python 把 pydantic 完整错误文本作为 401
//!   的提示，这里统一为“token校验不通过”。多于三段的令牌直接拒绝（PyJWT 的宽松 base64 可能把多出的
//!   `.` 忽略掉）。
//! - **整数范围**：令牌声明、表单与 JSON 里的整数只支持 `i64`，数据库主键与签名计数按 `int4`；
//!   超出范围的签名计数视为认证失败（Python 会在写库时报错，同样是认证失败）。
//! - **权限投影**：`permissions` 中无法转换为布尔的值被丢弃（Python 版整个登录请求 500）。
//! - **进程内状态**：登录限流、通行密钥挑战、个人 MCP 密钥限流都在进程内（与 Python 单进程部署一致），
//!   重启即清空。
//! - **WebAuthn**：证明格式只支持 `none`/`packed`/`fido-u2f`；ES512 与 P-521 不支持；RSA-PSS 盐长
//!   按 RFC 8230；详见 [`webauthn`]。
//! - **时间列**：`passkey.created_at`/`last_used_at` 以文本读写，本地时间取自 `TZ` 与
//!   `/etc/localtime`（与 Python `datetime.now()` 相同）。
//!
//! 接口层的差异（422 文案、密码复杂度正则中的 `\d` 等）见 `mp-api` 的文档。

pub mod b64;
pub mod lax;
pub mod mcpkey;
pub mod mcpkeys;
pub mod otp;
pub mod password;
pub mod permissions;
pub mod service;
pub mod store;
pub mod throttle;
pub mod token;
pub mod users;
pub mod webauthn;
