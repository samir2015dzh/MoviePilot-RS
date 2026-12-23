//! HTTP 接口层：axum 路由。
//!
//! - 健康探针 `/health/live`、`/health/ready`（与 Python 版一致）。
//! - `{API_V1_STR}/login`、`/mfa`、`/auth` 认证接口（#27），见 [`routes`]。
//! - 登录后外壳、用户页面与系统设置读取侧的只读接口（#28），见下文。
//! - 统一响应、错误格式与集合分页见 [`response`]；查询参数校验见 [`query`]；路由登记、鉴权与
//!   404/405/307 见 [`registry`]；可复用的鉴权提取器见 [`extract`]。
//! - 已实现接口清单在仓库 `docs/api-coverage.json`，由 `tests/readonly_http.rs` 与登记表对齐，
//!   `scripts/check_contracts.py` 校验清单都在 `contracts/openapi/routes.json` 里。
//!
//! # 认证接口（#27）
//!
//! | 路径（`{API_V1_STR}` 下） | Python | 说明 |
//! |---|---|---|
//! | `POST /login/access-token` | `login.py` | 表单（multipart 或 urlencoded）密码 + OTP 登录，原样返回 `Token` 并写资源令牌 Cookie |
//! | `GET/POST /login/initialization` | `login.py` | 首次初始化状态与创建首个超级管理员 |
//! | `/mfa/otp/{generate,verify,disable}` | `mfa.py` | OTP 绑定与关闭 |
//! | `/mfa/passkey/{register,authenticate}/{start,finish}`、`list`、`delete` | `mfa.py` | 通行密钥 |
//! | `GET /auth/providers`、`POST /auth/exchange` | `auth.py` | 登录方式发现；票据兑换（无插件，固定 401） |
//!
//! 业务接口用 [`extract`] 里的提取器声明鉴权（对应 `FastAPI` 的 `Depends(...)`）；依赖写入的响应头
//! 由 [`extract::response_header_layer`] 合并，[`router`] 已挂好。
//!
//! 与 Python 版的差异：
//! - 422 的 `message` 按 pydantic 英文文案生成，覆盖本模块用到的错误类型；JSON 语法错误的位置是
//!   按 serde 行列号换算的近似值。
//! - 初始化密码复杂度正则里的 `\d` 只认 ASCII 数字（Python 还认其他文字的十进制数字）。
//! - 反向代理头按 uvicorn 默认的 `proxy_headers` 语义处理（见 [`proxy`]），受信代理同样取自
//!   `FORWARDED_ALLOW_IPS`；`ip_network` 的掩码写法（`10.0.0.0/255.0.0.0`）与 IPv6 区域 ID 按字面量处理。
//!
//! # 只读接口（#28）
//!
//! 所有业务路由都经 [`registry::route`] 登记：方法、路径、鉴权（[`registry::Guard`]，对应
//! `FastAPI` 依赖）、查询参数声明（[`query::Param`]）与集合语义（[`response::CollectionMode`]）。
//! 登记表就是契约测试的输入：`tests/readonly_http.rs` 逐条比对 `routes.json` 与 `openapi.json`
//! （参数名、顺序、必填、类型与范围，鉴权依赖，集合与 SSE），再在临时库上逐个调用并按 openapi
//! 的 200 响应 Schema 校验正文。请求处理顺序与 `FastAPI` 一致：方法 → 鉴权 → 查询参数校验 → 处理函数。
//!
//! 鉴权一栏：令牌 = `verify_token`，用户 = 活跃用户，管理 = 管理权限用户，超管 = 超级管理员，
//! API 令牌 = `verify_apitoken`（`?token=` 或 `X-API-KEY`），资源令牌 = `verify_resource_token`。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /user/`、`/user/current`、`/user/{username}`、`/user/config/{key}` | 超管 / 用户 | 用户列表（库内分页，`X-Total-Count` 为总数）、当前用户、详情（本人或超管）、个人配置 |
//! | `GET /system/ping`、`/system/global`（`?token=moviepilot`）、`/system/global/user`、`/system/env` | 用户 / 公开 / 用户 / 超管 | 外壳全局设置；`env` 去掉密钥字段，`GITHUB_TOKEN` 置空 |
//! | `GET /system/setting/{key}`、`/system/setting/public/{key}` | 超管 / 用户 | 设置字段、派生属性或系统配置；公开项只投影存储的 `id`/`name`/`type` |
//! | `GET /system/settings`、`/settings/catalog`、`/settings/describe/{setting_key}` | 超管 | 设置合同（`contracts/api/static.json` 的 210 项定义、分组与别名）、脱敏与摘要、`revision` |
//! | `GET /system/module-catalog`、`/module-settings`、`/modulelist` | 令牌 / 超管 / 令牌 | 模块目录与开关，按配置推导是否运行 |
//! | `GET /system/update/status`、`POST /system/update/{check,download,install}`、`GET /system/message`（SSE） | 超管 / 资源令牌 | 站点资源包更新（#63，见 `mp-resource`）；系统消息流 |
//! | `GET /dashboard/{statistic,storage,downloader,schedule,cpu,memory}[2]`、`/dashboard/system`、`/dashboard/transfer`、`/dashboard/schedule[2]/{job_id}/progress` | 超管 / API 令牌（`*2`） | 本机 CPU、内存、本地目录用量取自 `/proc` 与 `statvfs`；定时服务取自 `mp-runtime` 调度器；本月新增与整理趋势取自整理历史（#45）；下载器速率、累计量与下载目录剩余空间取自下载器运行时（#52） |
//! | `GET /media/source` | 令牌 | 内置媒体来源（按模块开关过滤） |
//! | `/media/search`、`/media/{media_id}`、`/media/seasons`、`/media/groups/{tmdbid}`、`/media/group/seasons/{episode_group}` | 令牌 | 媒体、合集与人物搜索，媒体详情，季与剧集组（#77，见 [`routes::media`]），经 [`AppState::media_catalog`] |
//! | `GET /media/mapping`、`POST /media/mapping/match`、`POST /media/status` | 用户 | TMDB 共享关系的查询与按需查找、批量入库与订阅状态（#77），共享关系经 [`AppState::media_mapping`] |
//! | `/tmdb/cache*` 3 个接口 | 超管 | TMDB 识别缓存的查看、删除与清空（#89，见 [`routes::tmdb`]） |
//! | `/tmdb/` 下其余 8 个接口、`/douban/` 下 5 个接口 | 令牌 | 季、集、相似、推荐、合集、演员、人物与豆瓣详情（#89，见 [`routes::tmdb`]、[`routes::douban`]），经 [`AppState::media_catalog`] 的识别链 |
//! | `GET /media/recognize`、`/media/recognize2`、`/media/recognize_file`、`/media/recognize_file2` | 令牌 / API 令牌（`*2`） | 按标题或文件路径识别（#90，见 [`routes::media_recognize`]），只解析路径文本，不访问磁盘 |
//! | `POST /media/scrape/{storage}` | 管理 | 手动刮削（#90）：超级管理员之外只能刮削已配置的目录，停机经 [`AppState::scrape_control`] 中断 |
//! | `GET /system/ruletest` | 令牌 | 用标题试跑过滤规则组（#90，见 [`routes::rule_test`]） |
//! | `GET /media/category`、`/media/category/config`、`/media/classification/*` | 见下文 | 二级分类（#43） |
//! | `GET /storage/catalog`、`/storage/options`、`/storage/directories` | 用户 / 用户 / 管理 | 存储类型目录、实例选项与目录配置 |
//! | `POST /storage/instances`、`/storage/manage` | 超管 | 原子保存实例名称与顺序；本地存储的保存/重置配置、整理方式与容量 |
//! | `POST /storage/list`、`/storage/agent/list`、`/storage/mkdir`、`/storage/delete`、`/storage/download`、`/storage/image`、`/storage/rename` | 管理 / 用户 / 管理 | 本地存储的文件管理（见 [`routes::storage_files`]），经 [`AppState::storage`] 的 `mp-storage` 本地存储访问磁盘 |
//! | `GET /rule/custom`、`/rule/groups` | 用户 | 自定义规则与规则组（含语法解析、层级与引用关系） |
//! | `GET /transfer/name`、`/transfer/name/preview` | 令牌 | 按重命名模板推荐整理后的名称、预览分类与目标路径（#42，见 [`routes::transfer`]），识别经 [`AppState::recognizer`] |
//! | `GET /github/auth/status` | 超管 | 令牌脱敏状态，不联网 |
//! | `/history/download`、`/history/transfer`、`/history/empty/transfer` 等 10 个接口 | 见 [`routes::history`] | 下载与整理历史（#45），经 `mp-history` |
//! | `/download/` 等 8 个接口 | 见 [`routes::download`] | 下载任务管理（#52），经 [`AppState::downloader`] 的 `mp-download` 下载器运行时 |
//! | `POST /download/`、`POST /download/add` | 用户 | 手动添加下载（#56，见 [`routes::download_submit`]），经 [`AppState::download_submitter`] 的 `mp-download` 单个下载提交链 |
//! | `GET /transfer/ai-queue`、`POST /transfer/ai-queue/{history_id}/{claim,resolve}` | 管理 | 整理失败 AI 队列（#48，见 [`routes::transfer_ai_queue`]），经 `mp-transfer-followup` |
//! | `/mediaserver/` 下 8 个接口 | 令牌 | 媒体服务器的媒体库、最新入库、继续观看、单集编号与媒体存在性（#76，见 [`routes::mediaserver`]），经 [`AppState::mediaserver`] 与 [`AppState::existence`] 的 `mp-library` |
//! | `/search/` 下 6 个接口 | 令牌 / 资源令牌（`*/stream`，SSE） | 按标题、按媒体身份的站点资源搜索与上次搜索（#74，见 [`routes::search`]），经 [`AppState::search_service`] 的 `mp-search` |
//! | `/torrent/cache*` 5 个接口 | 超管 | 种子缓存的查看、删除、清理、刷新与重新识别（#69，见 [`routes::torrent`]），经 [`AppState::torrents_chain`] 的 `mp-rss` |
//! | `/cookiecloud/` 5 个操作（不带 `{API_V1_STR}` 前缀） | 本地服务已启用 | 浏览器扩展用的 `CookieCloud` 兼容服务（#66，见 [`routes::servcookie`]），响应不包装 |
//! | `/subscribe/` 下 13 个接口 | 用户 / API 令牌（`/subscribe/list`） | 订阅与订阅历史的查询、修改、状态、重置与删除（#72，见 [`routes::subscribe`]），经 `mp-subscribe` |
//! | `POST /subscribe/`、`POST /subscribe/seerr`、`GET\|POST /subscribe/check` | 用户 / `Authorization` 等于 `API_TOKEN` / 超级用户 | 新增订阅、Seerr 通知与元数据检查（#79，见 [`routes::subscribe_create`]），经 `mp-subscribe` |
//! | `GET\|POST /subscribe/refresh` | 超级用户 | 在后台刷新订阅站点并匹配（#81，见 [`routes::subscribe_create`]），经 [`AppState::subscribe_refresh`] 的 `mp-subscribe-refresh` |
//! | `GET /subscribe/files/{subscribe_id}` | 用户 | 订阅相关的下载与媒体库文件（#80，见 [`routes::subscribe_files`]），经 `mp-subscribe` |
//! | `/subscribe/execution/batches*` 3 个接口 | 用户 | 订阅搜索批次的进度与取消（#75，见 [`routes::subscribe_execution`]），经 `mp-subscribe-queue` |
//! | `POST /system/env`、`/system/setting/{key}`、`/system/settings`，`GET`、`POST /system/identifiers` | 超管 | 保存部署设置、系统配置与识别词（#85，见 [`config_write`]） |
//! | `GET /rule/builtin` | 用户 | 内置过滤规则 |
//! | `POST /rule/custom`、`/rule/groups`，`PUT`、`DELETE /rule/custom/{rule_id}`、`/rule/groups/{name:path}`，`PUT /rule/{custom,groups}/reorder` | 超管 | 过滤规则与规则组的新增、修改、改名、删除与排序（#85，见 [`rules_write`]） |
//! | `GET\|POST /subscribe/search`、`GET\|POST /subscribe/search/{subscribe_id}` | 用户 | 手动搜索订阅：写入搜索队列并在后台执行（#82，见 [`routes::subscribe_search`]），经 `mp-subscribe-search` |
//! | `/subscribe/{subscription_id}/{activity,logs}*` 4 个接口 | 用户 / 资源令牌（日志） | 单个订阅的业务活动与执行日志（#78，见 [`routes::subscribe_activity`]） |
//! | `GET /system/img/{proxy}`、`/system/cache/image`、`/system/notification-image` | 资源令牌 / 资源令牌 / 签名地址 | 图片代理、图片缓存与通知图片（#91，见 [`routes::image`]），经 [`AppState::images`] 的 `mp-image` |
//! | `GET`、`POST /message/`；`POST /message/web`；`GET /message/commands`、`POST /message/commands/run` | 接口令牌；用户；超管 | 渠道消息的接收、网页消息与命令（#88，见 [`routes::message`]），经 [`AppState::interaction`] 的 `mp-interaction` |
//! | `GET`、`POST /webhook/` | 接口令牌 | Emby 回调，发布 `WebhookMessage` 事件（#88，见 [`routes::webhook`]） |
//! | `GET`、`POST /system/database/backups`，`POST /system/database/backups/{name}/verify`，`DELETE /system/database/backups/{name}` | 超管 | 数据库备份的列出、创建、校验与删除（#94，见 [`routes::database`]），经 [`AppState::database`] 的 `mp-maintenance` |
//! | `GET /dashboard/processes`、`/dashboard/network[2]` | 超管 / API 令牌（`*2`） | 进程列表与网络流量（#92，见 [`procfs`]） |
//! | `GET /system/logging`、`/system/logging/download/{name}`、`/system/logs/read` | 超管的资源令牌 / 超管（末尾查询） | 日志的实时流、全文、归档与末尾查询（#92，见 [`routes::operations`]） |
//! | `GET /system/progress/{process_type}` | 资源令牌 | 处理进度的实时流（#92） |
//! | `GET /system/nettest`、`/system/nettest/targets`、`/system/doctor` | 令牌 / 令牌 / 超管 | 网络连通性测试与系统自检（#93，见 [`routes::diagnosis`]），由 `mp-diagnosis` 实现 |
//! | `GET /system/restart`、`/system/moduletest/{moduleid}` | 超管 / 令牌 | 请求重启与模块连接测试（#92），可替换依赖见 [`operations`] |
//! | `GET /message/{history,web}`，`GET`、`DELETE /message/notification` | 令牌 / 超管（清理） | 消息历史与通知中心（#87，见 [`routes::message`]），经 `mp-message` |
//! | `POST /notification/{config,manage}` | 超管 | 保存通知渠道与渠道管理动作（#87，见 [`routes::message`]） |
//! | `POST`、`PUT /user/`，`PUT /user/current`，`POST /user/avatar/{user_id}`、`/user/config/{key}`，`DELETE /user/{id,name}/*` | 超管 / 用户（本人资料、头像与个人配置） | 用户管理与自助资料（#86，见 [`routes::user`]），经 `mp-auth` |
//! | `POST /authorization/binding`；`GET`、`POST /authorization/`，`PUT /authorization/{member_id}` | 用户；网页登录的超管 | 渠道成员的关联码与审批（#86，见 [`routes::authorization`]），经 [`AppState::channel_authorization`] 的 `mp-authorization` |
//! | `GET`、`POST /mcp/keys`，`DELETE /mcp/keys/{key_id}`；`GET /mcp/keys/users/{user_id}`，`DELETE /mcp/keys/users/{user_id}/{key_id}` | 网页登录的用户；网页登录的超管 | 个人 MCP 密钥的创建、查看、吊销与审计（#95，见 [`routes::mcpkey`]） |
//! | `POST`、`DELETE /mcp`，`GET /mcp/tools`、`/mcp/tools/{tool_name}`、`/mcp/tools/{tool_name}/schema`，`POST /mcp/tools/call` | `API_TOKEN` 或个人 MCP 密钥 | 外部智能体的 MCP 服务（#95，见 [`routes::mcp`] 与 [`mcp`]），经 `mp-mcp` |
//! | `GET /openapi.json`；根路径下的 `/docs`、`/docs/oauth2-redirect`、`/redoc` | 公开，默认关闭 | 接口文档（#96，见 [`routes::api_docs`]），由 `API_DOCS_ENABLE` 控制 |
//! | `/plugin/` 下 22 个接口 | 超管；侧栏入口为令牌，联邦组件列表公开，资源文件为资源令牌 | 内置插件的列表、配置、页面、启停、日志等级、数据与资源（#98，见 [`routes::plugin`]），经 [`AppState::plugins`] 的 `mp-plugin` |
//! | `GET /plugin/{实例}/…` | 插件声明：API 密钥或令牌 | 插件自己登记的接口（同上），不在登记表里，由 [`registry::fallback`] 派发 |
//! | `GET /github/auth/status` | 超管 | 已配置的 GitHub 令牌（脱敏，见 [`routes::placeholder`]） |
//!
//! 写接口有 `/storage` 下的存储实例、存储管理与文件管理（#41）、分类策略的发布与回滚（#43）和 `/history` 的删除、
//! 清空、清理确认、恢复与登记（#45）、AI 队列的认领与回写（#48）、系统设置与过滤规则（#85）；系统配置
//! `Storages` 的修改在事务内加行锁读改写（见 [`store::update_system_config`]），分类策略见下文。
//!
//! 与 Python 版的差异（#28）：
//! - 系统配置每次请求直接读库，不读启动时的内存缓存（见 [`store`]）；分类策略例外，与 Python 一样读
//!   运行时的进程内快照（见下文）。
//! - 兼容分页按校验后的 `page`/`count` 切片（Python 对 `page=1.0` 这类值在 `int()` 处 500）。
//! - `HEAD` 一律 405（Starlette 对 GET 路由自动接受 HEAD）；405 的 `Allow` 按 Rust 登记顺序；
//!   307 重定向在请求没有 `Host` 头时用 `localhost`。
//! - 规则组语法错误的 `syntax_error` 文案与 pyparsing 不同，只保证 `syntax_valid` 一致。
//! - 存储用量只按 `st_dev` 去重，不实现 `BTRFS_FSID_DEDUP` 的 fsid 分组；远程存储不计入仪表盘用量。
//! - `modulelist` 与模块目录的 `active` 由配置推导（Python 取运行中实例），未移植的模块不会真的运行。
//! - 存储配置规范化只补 `id`，不做完整 `StorageConf` 校验与重复检查。
//! - 超出 i64/u64 的大整数按浮点处理，失去精确值。
//! - `/system/env` 的 `RUST_ACCEL*` 描述 Rust 版本身（可用、不强制），`AUTH_VERSION`/`INDEXER_VERSION`
//!   为空串（没有站点认证与索引器资源包）。
//! - CPU 占用按两次 `/proc/stat` 采样的差值取一位小数；进程运行时长从 [`AppState`] 创建时算起。
//! - `/storage`（#41）：只处理本地存储，远端存储按“不支持的存储类型”处理（浏览为空、操作失败）；
//!   下载不支持 `Range`；`Content-Type` 只按 Python 内置 `mimetypes` 表推断（不读系统 `mime.types`）；
//!   `/storage/manage` 与 Python 一样不发布配置变更事件；请求同时有查询参数与请求体错误时只报查询参数错误。
//! - 整理命名（#42）：命名不经插件事件（`TransferRename`）。模板引擎差异见 `mp-naming`。
//! - `GET /system/setting/{key}` 对非字段的 Python 内部属性（`model_extra`、`__fields_set__` 等）
//!   不返回 Python 对象内容，而是按系统配置键查询；路径类派生属性与 Python 一样 500。
//!
//! # 二级分类接口（#43）
//!
//! 见 [`routes::classification`]。策略状态由 [`AppState::classification`] 持有的
//! `mp_classify::runtime::ClassificationRuntime` 读写（进程内快照 + 系统配置 `MediaClassificationPolicy`），
//! 发布与回滚在事务内按顺序锁定 `MediaClassificationPolicy` 与 `Directories` 两行（`FOR UPDATE`），
//! 核对 `expected_revision` 并用锁定的目录配置复验稳定分类引用；`/transfer/name*` 的预览与识别链的
//! 完整识别结果都经同一个运行时收口分类。
//!
//! | 路径（`{API_V1_STR}` 下） | 鉴权 | 说明 |
//! |---|---|---|
//! | `GET /media/category/config`、`/media/category` | 用户 / 令牌 | 活动策略的旧版只读投影、按类型列出的启用分类名 |
//! | `GET /media/classification/policy`（`?template=`）、`/media/classification/fields` | 用户 | 活动策略（或内置模板）、字段目录（含退役字段与限制） |
//! | `PUT /media/classification/policy`、`POST /media/classification/validate` | 超管 | 按 revision 发布（冲突 409，校验失败 422）、只校验不发布 |
//! | `POST /media/classification/preview` | 用户 | 对给定媒体或事实按活动策略或草稿求值（含追踪） |
//! | `POST /media/classification/impact` | 超管 | 基于近期下载/整理历史估算草稿的影响（按需重新识别，并发 3） |
//! | `GET /media/classification/history`、`POST /media/classification/rollback/{revision}` | 超管 | 有界历史（10 个版本）与回滚为新 revision |
//!
//! 与 Python 版的差异（#43）：`mp-api` 自身组合的运行时（未经 [`AppState::set_classification`] 注入，
//! 只在测试中出现）不带事实补充 provider；分类引擎本身的差异见 `mp-classify`。
//!
//! # 整理队列（#50）
//!
//! 见 [`routes::transfer_queue`] 与 [`transfer_flow`]：`GET /transfer/queue/page`（令牌）返回作业视图的受限窗口，
//! `DELETE /transfer/queue`（管理用户）移除任务并登记一次性停止请求。整理工作流由启动流程以
//! [`transfer_flow::compose`] 组合后经 [`AppState::set_transfer_flow`] 注入；未注入时队列视为空。
//!
//! # 手动整理、目的路径、集数定位推荐与完整整理队列（#51）
//!
//! 见 [`routes::transfer_manual`] 与 [`routes::transfer_queue`]：`POST /transfer/manual`（后台提交、前台执行与
//! 预览）、`POST /transfer/manual/target-path`、`POST /transfer/episode-format/recommend`（管理用户）与完整的
//! `GET /transfer/queue`（令牌）。手动整理经已注入的整理工作流执行，未注入时返回 500「整理工作流未启用」；
//! 纯逻辑（集数定位推荐、`anitopy` 移植、回执与模型投影）在 `mp-transfer-manual`。
//!
//! # 图片代理（#91）
//!
//! 见 [`routes::image`] 与 [`image`]。地址检查、固定连接地址、大小上限与缓存的差异见 `mp-image`；接口层的差异是括号不
//! 配对的地址（如 `https://[`）按不允许访问处理，返回 200 与空正文（Python 为 500）。
//!
//! # 仪表盘、日志与运行控制（#92）
//!
//! 见 [`routes::operations`]、[`procfs`] 与 [`operations`]。重启控制、外部探测、`procfs` 位置与连接名额由
//! [`AppState::set_operations`] 注入，未注入时不支持重启；时钟与停止标志同订阅日志，取自 [`subscriptions`]。
//!
//! # 网络测试与系统自检（#93）
//!
//! 见 [`routes::diagnosis`] 与 `mp-diagnosis`。网络传输在 [`operations::OperationsRuntime::network_test`]；自检由
//! [`AppState::doctor`] 按当前服务组合一份，只读取已经装配的模块，不会为了检查而装配或访问外部服务。
//!
//! # 资源搜索（#74）
//!
//! 见 [`routes::search`] 与 [`search`]。站点请求经 [`AppState::site_access`]，识别经已注入的识别链；
//! 站点预算、搜索活动与插件资源还没有实现，由 [`search::SearchRuntime`] 的缺省值表示没有。两个 `stream`
//! 接口的响应体持有搜索本身，客户端断开时随响应体一起丢弃，在途站点请求随之取消；服务停止时在途搜索以
//! 已有结果收尾。
//!
//! 与 Python 版的差异（#74）：媒体搜索的完成事件在结果写入缓存之后发出（Python 先发事件，紧接着读
//! `/search/last` 可能读到旧结果）；其余见 `mp-search`。

pub mod api_docs;
mod avatar;
pub mod catalog;
pub mod classification;
mod config_schema;
pub mod config_write;
mod diagnosis;
pub mod download_submit;
pub mod extract;
pub mod image;
pub mod interaction;
pub mod json;
mod live;
pub mod maintenance;
pub mod mcp;
pub mod media;
pub mod media_schema;
pub mod mediaserver;
pub mod messaging;
mod module_test;
pub mod operations;
pub mod procfs;
pub mod proxy;
mod pydatetime;
mod pyuuid;
pub mod query;
pub mod recognize;
pub mod registry;
pub mod response;
mod restart_notice;
pub mod routes;
pub mod rules_write;
pub mod scraping;
pub mod search;
mod search_stream;
mod site_notifier;
pub mod store;
pub mod subscribe_ports;
mod subscribe_refresh;
pub mod subscribe_search;
mod subscription_logs;
pub mod subscriptions;
pub mod sysinfo;
mod torrent_secrets;
mod torrents;
pub mod transfer_flow;
mod zip;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use mp_auth::service::AuthService;
use mp_runtime::scheduler::Scheduler;
use mp_storage::LocalStorage;
use serde_json::json;

use crate::recognize::MediaRecognizer;
use crate::response::ApiError;

/// 应用就绪状态，启动流程完成后置为就绪。
#[derive(Debug, Default)]
pub struct Health {
    ready: AtomicBool,
}

impl Health {
    /// 标记应用已可以接收流量。
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// 应用是否已可以接收流量。
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// 站点事件接收方。
#[derive(Clone)]
pub struct SiteEventSink(pub Arc<dyn Fn(&mp_site::SiteEvent) + Send + Sync>);

impl std::fmt::Debug for SiteEventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SiteEventSink")
    }
}

/// 注入的端口（`Debug` 只写名称）。
struct PortSlot<T: ?Sized>(Arc<RwLock<Option<Arc<T>>>>);

impl<T: ?Sized> PortSlot<T> {
    fn empty() -> Self {
        Self(Arc::new(RwLock::new(None)))
    }

    /// 注入；已注入时不变。
    fn set(&self, port: Arc<T>) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(port);
    }

    /// 注入或替换已注入的端口。
    fn replace(&self, port: Arc<T>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(port);
    }

    fn get(&self) -> Option<Arc<T>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl<T: ?Sized> Clone for PortSlot<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: ?Sized> std::fmt::Debug for PortSlot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PortSlot")
    }
}

/// 路由共享状态。认证服务在数据库就绪后才注入；之前访问业务接口返回 503。
#[derive(Debug, Clone)]
pub struct AppState {
    health: Arc<Health>,
    auth: Arc<OnceLock<Arc<AuthService>>>,
    scheduler: Arc<OnceLock<Scheduler>>,
    storage: Arc<OnceLock<Arc<LocalStorage>>>,
    recognizer: Arc<OnceLock<Arc<dyn MediaRecognizer>>>,
    classification: Arc<tokio::sync::OnceCell<Arc<classification::Classification>>>,
    history: Arc<OnceLock<HistoryRuntime>>,
    transfer_ai_queue: Arc<OnceLock<Arc<mp_transfer_followup::TransferAiQueueService>>>,
    transfer_flow: Arc<OnceLock<Arc<mp_transfer_flow::TransferFlow>>>,
    downloader: Arc<tokio::sync::OnceCell<mp_download::DownloaderRuntime>>,
    download_submitter:
        Arc<tokio::sync::RwLock<Option<Arc<mp_download::submission::DownloadSubmitter>>>>,
    mediaserver: Arc<tokio::sync::OnceCell<mp_library::MediaServerRuntime>>,
    images: Arc<OnceLock<Arc<mp_image::ImageProxy>>>,
    /// 数据库备份与数据清理（#94）
    database: Arc<OnceLock<Arc<maintenance::DatabaseMaintenance>>>,
    event_bus: Arc<OnceLock<mp_runtime::event::EventBus>>,
    site_catalog: Arc<OnceLock<Arc<dyn mp_site::SiteIndexerCatalog>>>,
    site_events: Arc<OnceLock<SiteEventSink>>,
    sites: Arc<OnceLock<Arc<dyn mp_resource::service::SitesApi>>>,
    site_resources: Arc<OnceLock<mp_resource::SiteResources>>,
    site_access: Arc<OnceLock<Arc<mp_site_access::SiteAccess>>>,
    /// 专站爬虫；全进程一份，爬虫内的令牌与结果缓存才能跨请求复用
    site_adapters: mp_site_access::AdapterRegistry,
    /// 浏览器渲染（工单 #70 注入，未注入时不可用）
    site_browser: PortSlot<dyn mp_site_access::SiteBrowser>,
    /// 浏览器登录取 Cookie（同上）
    site_login: PortSlot<dyn mp_site_access::SiteLogin>,
    /// RSS 地址恢复与种子缓存的共用状态
    rss: mp_rss::RssRuntime,
    /// 订阅接口的时钟、身份投影与执行状态
    subscriptions: Arc<OnceLock<subscriptions::SubscriptionRuntime>>,
    /// 媒体搜索、详情与季信息的来源查询
    media_catalog: PortSlot<dyn media::MediaCatalog>,
    /// TMDB 共享关系
    media_mapping: PortSlot<dyn mp_recognize::MediaMappingPort>,
    /// TMDB 关系的按需查找
    media_mapping_lookup: PortSlot<mp_recognize::mapping::lookup::MediaMappingLookup>,
    /// 刮削的目录占用与停机状态
    scrape_control: mp_scrape::ScrapeControl,
    /// 资源搜索的可替换依赖与跨请求状态
    search: Arc<OnceLock<search::SearchRuntime>>,
    /// 消息服务与各业务的通知端口（#87）
    messenger: Arc<OnceLock<messaging::Messenger>>,
    /// 渠道消息的接收、对话与命令（#88）
    interaction: Arc<OnceLock<interaction::Interaction>>,
    /// 仪表盘、日志与运行控制的可替换依赖（#92）
    operations: Arc<OnceLock<operations::OperationsRuntime>>,
    /// 系统自检；同一时刻只进行一次，整个进程共用一个（#93）
    doctor: Arc<OnceLock<mp_diagnosis::doctor::Doctor>>,
    /// 渠道授权服务；关联码的限次状态保存在里面，整个进程共用一个
    channel_authorization: Arc<OnceLock<Arc<mp_authorization::ChannelAuthorization>>>,
    /// 内置插件（#98）
    plugins: Arc<OnceLock<mp_plugin::PluginRuntime>>,
    /// MCP 的确认令牌与资料引用（#95）
    mcp: Arc<mp_mcp::Server>,
    api_prefix: Arc<str>,
    proxies: Arc<proxy::TrustedHosts>,
}

impl AppState {
    /// 新建状态；`api_prefix` 为 `API_V1_STR`（如 `/api/v1`）。受信代理取自环境变量
    /// `FORWARDED_ALLOW_IPS`（见 [`proxy`]）。
    #[must_use]
    pub fn new(health: Arc<Health>, api_prefix: &str) -> Self {
        sysinfo::init();
        Self {
            health,
            auth: Arc::new(OnceLock::new()),
            scheduler: Arc::new(OnceLock::new()),
            storage: Arc::new(OnceLock::new()),
            recognizer: Arc::new(OnceLock::new()),
            classification: Arc::new(tokio::sync::OnceCell::new()),
            history: Arc::new(OnceLock::new()),
            transfer_ai_queue: Arc::new(OnceLock::new()),
            transfer_flow: Arc::new(OnceLock::new()),
            downloader: Arc::new(tokio::sync::OnceCell::new()),
            download_submitter: Arc::default(),
            mediaserver: Arc::new(tokio::sync::OnceCell::new()),
            images: Arc::new(OnceLock::new()),
            database: Arc::new(OnceLock::new()),
            event_bus: Arc::new(OnceLock::new()),
            site_catalog: Arc::new(OnceLock::new()),
            site_events: Arc::new(OnceLock::new()),
            sites: Arc::new(OnceLock::new()),
            site_resources: Arc::new(OnceLock::new()),
            site_access: Arc::new(OnceLock::new()),
            site_adapters: mp_site_access::AdapterRegistry::default(),
            site_browser: PortSlot::empty(),
            site_login: PortSlot::empty(),
            rss: mp_rss::RssRuntime::default(),
            subscriptions: Arc::new(OnceLock::new()),
            media_catalog: PortSlot::empty(),
            media_mapping: PortSlot::empty(),
            media_mapping_lookup: PortSlot::empty(),
            scrape_control: mp_scrape::ScrapeControl::default(),
            search: Arc::new(OnceLock::new()),
            messenger: Arc::default(),
            interaction: Arc::default(),
            operations: Arc::default(),
            doctor: Arc::default(),
            channel_authorization: Arc::new(OnceLock::new()),
            plugins: Arc::default(),
            mcp: Arc::default(),
            api_prefix: Arc::from(api_prefix.trim_end_matches('/')),
            proxies: Arc::new(proxy::TrustedHosts::from_env()),
        }
    }

    /// 替换受信代理列表。
    #[must_use]
    pub fn with_trusted_proxies(mut self, proxies: proxy::TrustedHosts) -> Self {
        self.proxies = Arc::new(proxies);
        self
    }

    /// 受信代理列表。
    #[must_use]
    pub fn trusted_proxies(&self) -> &proxy::TrustedHosts {
        &self.proxies
    }

    /// 注入认证服务（只生效一次）。
    pub fn set_auth(&self, service: Arc<AuthService>) {
        let _ = self.auth.set(service);
    }

    /// 认证服务；尚未注入时为 503（Python “认证服务尚未初始化”）。
    pub fn auth(&self) -> Result<Arc<AuthService>, ApiError> {
        self.auth.get().cloned().ok_or_else(ApiError::not_ready)
    }

    /// 注入渠道授权服务（只生效一次）；没有注入时按认证服务的数据库与系统时钟创建。
    pub fn set_channel_authorization(&self, service: mp_authorization::ChannelAuthorization) {
        let _ = self.channel_authorization.set(Arc::new(service));
    }

    /// 渠道授权服务，消息接收（#88）与接口共用；认证服务尚未注入时为 503。
    pub fn channel_authorization(
        &self,
    ) -> Result<Arc<mp_authorization::ChannelAuthorization>, ApiError> {
        let auth = self.auth()?;
        let service = self.channel_authorization.get_or_init(|| {
            Arc::new(mp_authorization::ChannelAuthorization::new(
                auth.pool().clone(),
                Arc::new(mp_runtime::clock::SystemClock),
            ))
        });
        Ok(Arc::clone(service))
    }

    /// 注入定时服务（只生效一次）；仪表盘的后台服务列表与进度从这里读取。
    pub fn set_scheduler(&self, scheduler: Scheduler) {
        let _ = self.scheduler.set(scheduler);
    }

    /// 定时服务（尚未注入时为 `None`）。
    #[must_use]
    pub fn scheduler(&self) -> Option<&Scheduler> {
        self.scheduler.get()
    }

    /// 注入本地存储（只生效一次）；正式服务注入经文件系统隔离进程访问磁盘的实例。
    pub fn set_storage(&self, storage: Arc<LocalStorage>) {
        let _ = self.storage.set(storage);
    }

    /// 本地存储。尚未注入时按当前配置建立一个直接访问磁盘（不经隔离进程）的实例，
    /// 进度写入定时服务的进度存储（没有定时服务时用独立存储）。
    pub fn storage(&self, service: &Arc<AuthService>) -> Arc<LocalStorage> {
        self.storage
            .get_or_init(|| {
                let fs = mp_fsworker::FsProxy::new(
                    std::path::PathBuf::new(),
                    Vec::new(),
                    Arc::new(|| mp_fsworker::FsProxySettings {
                        enabled: false,
                        ..mp_fsworker::FsProxySettings::default()
                    }),
                );
                let handle = Arc::clone(service.settings_handle());
                let settings = Arc::new(move || {
                    mp_storage::LocalSettings::from_settings(
                        &handle
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    )
                });
                let progress = self
                    .scheduler()
                    .map_or_else(mp_runtime::progress::ProgressStore::new, |s| {
                        s.progress_store().clone()
                    });
                Arc::new(LocalStorage::new(
                    Arc::new(fs),
                    settings,
                    progress,
                    mp_storage::TransferStops::new(),
                ))
            })
            .clone()
    }

    /// 注入媒体识别服务（只生效一次）；正式服务注入按启动时系统配置装配的识别链。
    pub fn set_recognizer(&self, recognizer: Arc<dyn MediaRecognizer>) {
        let _ = self.recognizer.set(recognizer);
    }

    /// 媒体识别服务。尚未注入时按当前部署配置装配识别链（识别选项只取部署配置里的媒体扩展名，
    /// 不读自定义识别词等系统配置）。
    pub fn recognizer(&self, service: &Arc<AuthService>) -> Arc<dyn MediaRecognizer> {
        self.recognizer
            .get_or_init(|| {
                let settings = service.settings();
                let options = recognize::ParseConfig::default().parse_options(&settings);
                Arc::new(recognize::ChainRecognizer::from_settings(
                    &settings, options,
                ))
            })
            .clone()
    }

    /// 全部刮削共用的目录占用与停机状态；停机时调用 [`mp_scrape::ScrapeControl::stop`]。
    #[must_use]
    pub fn scrape_control(&self) -> &mp_scrape::ScrapeControl {
        &self.scrape_control
    }

    /// 注入分类运行时（只生效一次）；正式服务注入启动时组合、带跨来源补充的实例。
    pub fn set_classification(&self, classification: Arc<classification::Classification>) {
        let _ = self.classification.set(classification);
    }

    /// 分类运行时。尚未注入时按配置目录组合（缺少策略配置时迁移 `category.yaml` 或发布内置默认策略），
    /// 组合失败为 500。
    pub async fn classification(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<Arc<classification::Classification>, ApiError> {
        self.classification
            .get_or_try_init(|| async {
                let config_dir = service.settings().config_path();
                classification::Classification::compose(service.pool().clone(), &config_dir)
                    .await
                    .map(Arc::new)
                    .map_err(|error| ApiError::internal(&error))
            })
            .await
            .cloned()
    }

    /// 注入整理历史运行环境（只生效一次）；测试与契约回放注入固定时钟和独立的失败计数缓存。
    pub fn set_history(&self, history: HistoryRuntime) {
        let _ = self.history.set(history);
    }

    /// 整理历史运行环境：尚未注入时为系统时钟、系统时区与进程共享的失败计数缓存。
    #[must_use]
    pub fn history(&self) -> HistoryRuntime {
        self.history.get_or_init(HistoryRuntime::default).clone()
    }

    /// 注入整理失败 AI 队列服务（只生效一次）；契约回放注入固定时钟、确定性令牌与桩执行端口。
    pub fn set_transfer_ai_queue(
        &self,
        service: Arc<mp_transfer_followup::TransferAiQueueService>,
    ) {
        let _ = self.transfer_ai_queue.set(service);
    }

    /// 已注入的 AI 队列服务；未注入时由路由按认证服务的连接池与配置现场装配。
    #[must_use]
    pub fn transfer_ai_queue(&self) -> Option<Arc<mp_transfer_followup::TransferAiQueueService>> {
        self.transfer_ai_queue.get().cloned()
    }

    /// 注入整理工作流（只生效一次）；正式服务在启动时以 [`transfer_flow::compose`] 组合并启动队列。
    pub fn set_transfer_flow(&self, flow: Arc<mp_transfer_flow::TransferFlow>) {
        let _ = self.transfer_flow.set(flow);
    }

    /// 整理工作流（尚未注入时为 `None`：整理队列视为空）。
    #[must_use]
    pub fn transfer_flow(&self) -> Option<&Arc<mp_transfer_flow::TransferFlow>> {
        self.transfer_flow.get()
    }

    /// 注入事件总线（只生效一次）；删除整理记录时据此投递 `DownloadFileDeleted`。
    pub fn set_event_bus(&self, bus: mp_runtime::event::EventBus) {
        let _ = self.event_bus.set(bus);
    }

    /// 事件总线（尚未注入时为 `None`：不投递事件）。
    #[must_use]
    pub fn event_bus(&self) -> Option<&mp_runtime::event::EventBus> {
        self.event_bus.get()
    }

    /// 注入站点索引定义来源（只生效一次）；闭源资源包接通（工单 #61、#63）前不注入，新增站点时按
    /// “站点不受支持”处理。
    pub fn set_site_catalog(&self, catalog: Arc<dyn mp_site::SiteIndexerCatalog>) {
        let _ = self.site_catalog.set(catalog);
    }

    /// 站点索引定义来源（未注入时为一律不可用的实现）。
    #[must_use]
    pub fn site_catalog(&self) -> Arc<dyn mp_site::SiteIndexerCatalog> {
        self.site_catalog
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(mp_site::UnavailableCatalog))
    }

    /// 注入站点资源服务（只生效一次）：同时作为闭源资源包接口与新增站点的索引定义来源。
    pub fn set_site_resources(&self, resources: mp_resource::SiteResources) {
        self.set_sites_api(Arc::new(resources.clone()));
        self.set_site_catalog(Arc::new(mp_resource::service::ResourceCatalog(
            resources.clone(),
        )));
        let _ = self.site_resources.set(resources);
    }

    /// 站点资源服务（资源包更新用；未注入时更新接口提示不支持）。
    #[must_use]
    pub fn site_resources(&self) -> Option<&mp_resource::SiteResources> {
        self.site_resources.get()
    }

    /// 只注入闭源资源包接口（契约测试用替身）。
    pub fn set_sites_api(&self, sites: Arc<dyn mp_resource::service::SitesApi>) {
        let _ = self.sites.set(sites);
    }

    /// 闭源资源包接口；未注入时为 503（站点资源不可用）。
    pub fn sites_api(&self) -> Result<Arc<dyn mp_resource::service::SitesApi>, ApiError> {
        self.sites.get().cloned().ok_or_else(|| {
            ApiError::new(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "站点资源服务尚未启动",
            )
        })
    }

    /// 注入索引器模块与站点访问（只生效一次；契约测试换成替身 HTTP）。
    pub fn set_site_access(&self, access: Arc<mp_site_access::SiteAccess>) {
        let _ = self.site_access.set(access);
    }

    /// 站点数据刷新：事件发往事件总线，通知经消息服务发送。
    pub fn site_data(&self, service: &Arc<AuthService>) -> mp_site_access::SiteData {
        mp_site_access::SiteData::new(
            self.site_access(service),
            Arc::new(site_notifier::BusNotifier {
                bus: self.event_bus().cloned(),
                messenger: self.messenger().cloned(),
            }),
        )
    }

    /// 索引器模块与站点访问；未注入时按当前数据库、部署配置与资源包接口组合。
    pub fn site_access(&self, service: &Arc<AuthService>) -> Arc<mp_site_access::SiteAccess> {
        if let Some(access) = self.site_access.get() {
            return Arc::clone(access);
        }
        let settings = Arc::clone(service.settings_handle());
        Arc::new(mp_site_access::SiteAccess::new(
            mp_site_access::AccessDeps {
                sites: self.sites.get().cloned(),
                pool: service.pool().clone(),
                http: Arc::new(mp_site_access::HttpSite),
                browser: self.site_browser(),
                adapters: self.site_adapters.clone(),
                limiter: mp_site::throttle::shared_limiter(),
                sleeper: Arc::new(mp_torrent::helper::TokioSleeper),
                tz: jiff::tz::TimeZone::system(),
                settings: Arc::new(move || {
                    mp_site_access::AccessSettings::from_settings(
                        &settings
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                        catalog::app_version(),
                    )
                }),
            },
        ))
    }

    /// 注入浏览器仿真（只生效一次）：站点连接测试、RSS 链接获取等渲染页面，以及登录取 Cookie 都用它。
    pub fn set_browser_emulation(&self, browser: mp_site_access::EmulatedBrowser) {
        self.set_site_login(Arc::new(browser.clone()));
        self.site_browser.set(Arc::new(browser));
    }

    /// 只注入登录端口（契约测试用替身）。
    pub fn set_site_login(&self, login: Arc<dyn mp_site_access::SiteLogin>) {
        self.site_login.set(login);
    }

    /// 浏览器渲染端口；未注入时一律返回不可用。
    #[must_use]
    pub fn site_browser(&self) -> Arc<dyn mp_site_access::SiteBrowser> {
        self.site_browser
            .get()
            .unwrap_or_else(|| Arc::new(mp_site_access::UnavailableBrowser))
    }

    /// 用账号登录一个站点并保存 Cookie 与 UA，成功时为 `true`。放在独立任务里，调用方中途取消时也做完；登录页不在站点自己的
    /// 主机上时不填写账号；失败原因只进日志。
    ///
    /// # Errors
    ///
    /// 数据库错误；错误文字里没有账号。
    pub async fn login_site(
        &self,
        site: mp_site::SiteRecord,
        credentials: mp_sitebridge::browser::BrowserCredentials,
    ) -> Result<bool, String> {
        let update = routes::site::save_login(self, site, credentials, true).await;
        update
            .map(|update| update.success)
            .map_err(|error| error.message)
    }

    /// 浏览器登录端口；未注入时一律返回不可用。
    #[must_use]
    pub fn site_login(&self) -> Arc<dyn mp_site_access::SiteLogin> {
        self.site_login
            .get()
            .unwrap_or_else(|| Arc::new(mp_site_access::UnavailableLogin))
    }

    /// 站点 RSS 恢复与种子缓存的全进程共用状态。
    #[must_use]
    pub fn rss(&self) -> &mp_rss::RssRuntime {
        &self.rss
    }

    /// 种子刷新与缓存服务，按当前部署配置组合。
    pub fn torrents_chain(&self, service: &Arc<AuthService>) -> mp_rss::TorrentsChain {
        torrents::compose(self, service)
    }

    /// 另外接收站点写操作提交后的事件（只生效一次；契约测试用来核对事件）。
    pub fn set_site_event_sink(&self, sink: SiteEventSink) {
        let _ = self.site_events.set(sink);
    }

    /// 站点写操作提交后的事件交给接收方（已注入时）。
    pub(crate) fn record_site_event(&self, event: &mp_site::SiteEvent) {
        if let Some(sink) = self.site_events.get() {
            (sink.0)(event);
        }
    }

    /// 注入下载器运行时（只生效一次）；正式服务在启动时按系统配置 `Downloaders` 装配并初始化。
    pub fn set_downloader(&self, runtime: mp_download::DownloaderRuntime) {
        let _ = self.downloader.set(runtime);
    }

    /// 下载器运行时。尚未注入时按当前系统配置 `Downloaders`、`TORRENT_TAG` 与识别选项装配一次；
    /// 读取配置失败为 500。
    pub async fn downloader(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<mp_download::DownloaderRuntime, ApiError> {
        self.downloader
            .get_or_try_init(|| async {
                let downloaders = routes::system::system_config(service, "Downloaders").await?;
                let handle = Arc::clone(service.settings_handle());
                let torrent_tag = Arc::new(move || {
                    handle
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .torrent_tag
                        .clone()
                });
                let options = self.recognizer(service).parse_options();
                Ok::<_, ApiError>(
                    mp_download::DownloaderRuntime::assemble(
                        downloaders,
                        torrent_tag,
                        options,
                        mp_downloader::qbittorrent::ClientDeps::default(),
                    )
                    .await,
                )
            })
            .await
            .cloned()
    }

    /// 注入媒体服务器运行时（只生效一次）；正式服务在启动时按系统配置 `MediaServers` 装配并随配置重载。
    pub fn set_mediaserver(&self, runtime: mp_library::MediaServerRuntime) {
        let _ = self.mediaserver.set(runtime);
    }

    /// 媒体服务器运行时。尚未注入时按当前系统配置装配一次；读取配置失败为 500。
    pub async fn mediaserver(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<mp_library::MediaServerRuntime, ApiError> {
        self.mediaserver
            .get_or_try_init(|| async {
                mediaserver::assemble(service).await.map_err(ApiError::from)
            })
            .await
            .cloned()
    }

    /// 注入图片代理（只生效一次；契约测试换成替身解析与传输）。
    pub fn set_images(&self, images: Arc<mp_image::ImageProxy>) {
        let _ = self.images.set(images);
    }

    /// 图片代理，全进程共用一个；尚未注入时按当前缓存目录创建。
    pub fn images(&self, service: &AuthService) -> Arc<mp_image::ImageProxy> {
        let images = self.images.get_or_init(|| {
            let cache = service.settings().cache_path();
            Arc::new(mp_image::ImageProxy::new(&cache))
        });
        Arc::clone(images)
    }

    /// 数据库备份与数据清理服务，接口、定时任务与自检（#93）共用一个；尚未创建时按当前配置创建。启动时就要调用
    /// 一次，连接参数才与应用自己的连接一致。
    pub fn database(&self, service: &AuthService) -> Arc<maintenance::DatabaseMaintenance> {
        let database = self
            .database
            .get_or_init(|| Arc::new(maintenance::DatabaseMaintenance::new(service)));
        Arc::clone(database)
    }

    /// 媒体存在性来源（媒体服务器、条目缓存与本地媒体库），缺集计算与存在性接口共用；目录、命名与分类配置取
    /// 当前值，每次查询新建一份。
    pub async fn existence(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<mp_library::LibraryExistence, ApiError> {
        mediaserver::existence(self, service).await
    }

    /// 注入或替换单个下载提交服务；正式服务在启动时以 [`download_submit::compose`] 组合并接入事件总线，识别选项
    /// 等配置变更后重新组合，契约回放注入固定时钟与记录消息的端口。进行中的提交仍用旧的。
    pub async fn set_download_submitter(
        &self,
        submitter: Arc<mp_download::submission::DownloadSubmitter>,
    ) {
        *self.download_submitter.write().await = Some(submitter);
    }

    /// 单个下载提交服务。尚未注入时按默认部件组合一次（系统时钟、日志消息、不经事件总线）。
    pub async fn download_submitter(
        &self,
        service: &Arc<AuthService>,
    ) -> Result<Arc<mp_download::submission::DownloadSubmitter>, ApiError> {
        if let Some(submitter) = self.download_submitter.read().await.as_ref() {
            return Ok(Arc::clone(submitter));
        }
        let mut slot = self.download_submitter.write().await;
        if let Some(submitter) = slot.as_ref() {
            return Ok(Arc::clone(submitter));
        }
        let options = download_submit::ComposeOptions::default();
        let submitter = Arc::new(download_submit::compose(self, service, options).await?);
        *slot = Some(Arc::clone(&submitter));
        Ok(submitter)
    }

    /// 注入仪表盘、日志与运行控制的依赖（只生效一次）；正式服务注入重启控制。
    pub fn set_operations(&self, runtime: operations::OperationsRuntime) {
        let _ = self.operations.set(runtime);
    }

    /// 仪表盘、日志与运行控制的依赖；未注入时不支持重启，其余取默认值。
    #[must_use]
    pub fn operations(&self) -> operations::OperationsRuntime {
        self.operations
            .get_or_init(operations::OperationsRuntime::default)
            .clone()
    }

    /// 注入内置插件（只生效一次）。
    pub fn set_plugins(&self, plugins: mp_plugin::PluginRuntime) {
        let _ = self.plugins.set(plugins);
    }

    /// 内置插件；未注入时为 503。
    pub fn plugins(&self) -> Result<&mp_plugin::PluginRuntime, ApiError> {
        self.plugins
            .get()
            .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "插件服务尚未初始化"))
    }

    /// MCP 服务，全进程共用一份。
    #[must_use]
    pub fn mcp(&self) -> &mp_mcp::Server {
        &self.mcp
    }

    /// 注入系统自检（只生效一次；测试换掉时限与目录）。
    pub fn set_doctor(&self, doctor: mp_diagnosis::doctor::Doctor) {
        let _ = self.doctor.set(doctor);
    }

    /// 系统自检；尚未注入时按当前服务组合。
    #[must_use]
    pub fn doctor(&self, service: &Arc<AuthService>) -> &mp_diagnosis::doctor::Doctor {
        self.doctor
            .get_or_init(|| mp_diagnosis::doctor::Doctor::new(self.doctor_ports(service)))
    }

    /// `API_V1_STR`（去掉末尾斜杠）。
    #[must_use]
    pub fn api_prefix(&self) -> &str {
        &self.api_prefix
    }

    /// 就绪状态。
    #[must_use]
    pub fn health(&self) -> &Arc<Health> {
        &self.health
    }
}

/// 整理历史的时钟与失败重试计数缓存。
#[derive(Debug, Clone)]
pub struct HistoryRuntime {
    /// 时刻来源与宿主本地时区。
    pub clock: mp_history::HistoryClock,
    /// 失败重试计数缓存（默认为进程共享缓存，整理链与历史接口共用）。
    pub retry_cache: &'static mp_history::FailedRetryCache,
}

impl Default for HistoryRuntime {
    fn default() -> Self {
        Self {
            clock: mp_history::HistoryClock::system(),
            retry_cache: mp_history::FailedRetryCache::global(),
        }
    }
}

impl FromRef<AppState> for Arc<Health> {
    fn from_ref(state: &AppState) -> Self {
        state.health.clone()
    }
}

/// 构建应用路由：健康探针 + [`routes::all`] 登记的业务接口，未匹配路径走 [`registry::fallback`]。
pub fn router(state: AppState) -> Router {
    let prefix = state.api_prefix.to_string();
    let mut app = Router::new()
        .route("/health/live", get(liveness))
        .route("/health/ready", get(readiness));
    // axum 要求形状相同的路径用同一组参数名（如 `/subscribe/history/{mtype}` 与 `…/{history_id}`），
    // 统一按首个登记的写法挂载；处理函数按位置取路径参数，不受名称影响。
    let mut mounted: Vec<String> = Vec::new();
    for registry::Route {
        spec,
        handler,
        also_at,
    } in routes::all()
    {
        // `FastAPI` 的 `{name:path}` 可以跨 `/`，对应 axum 的 `{*name}`。
        let declared = spec.full_path(&prefix);
        let declared = match declared.strip_suffix(":path}") {
            Some(path) => match path.rsplit_once('{') {
                Some((base, name)) => format!("{base}{{*{name}}}"),
                None => declared,
            },
            None => declared,
        };
        let path = mounted
            .iter()
            .find(|path| registry::same_shape(path, &declared))
            .cloned()
            .unwrap_or_else(|| declared.clone());
        if path == declared {
            mounted.push(declared);
        }
        let layer = axum::middleware::from_fn_with_state(
            (state.clone(), Arc::new(spec)),
            registry::guard_layer,
        );
        let handler = handler.route_layer(layer);
        for path in also_at {
            app = app.route(&format!("{prefix}{path}"), handler.clone());
        }
        app = app.route(&path, handler);
    }
    let app = app
        .fallback(registry::fallback)
        .method_not_allowed_fallback(registry::method_not_allowed)
        .layer(axum::middleware::from_fn(extract::response_header_layer))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            routes::mcp::error_layer,
        ))
        .with_state(state);
    // MCP 用不带这个扩展的同一份路由器执行业务接口，不能再进入 `/mcp`。
    let inner = mcp::InProcessRouter(app.clone());
    app.layer(axum::Extension(inner))
}

/// 与 Python 版 `liveness` 一致：不访问外部依赖，固定返回 alive。
async fn liveness() -> impl IntoResponse {
    Json(json!({ "status": "alive" }))
}

/// 与 Python 版 `readiness` 一致：就绪时 200 与 ready，否则 503 与 `not_ready`。
async fn readiness(State(health): State<Arc<Health>>) -> impl IntoResponse {
    if health.is_ready() {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready" })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn call(app: Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn liveness_is_always_alive() {
        let (status, body) = call(
            router(AppState::new(Arc::default(), "/api/v1")),
            "/health/live",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "alive" }));
    }

    #[tokio::test]
    async fn readiness_follows_health_state() {
        let health = Arc::new(Health::default());
        let state = AppState::new(health.clone(), "/api/v1");
        let (status, body) = call(router(state.clone()), "/health/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "status": "not_ready" }));

        health.mark_ready();
        let (status, body) = call(router(state), "/health/ready").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "ready" }));
    }

    #[test]
    fn health_routes_match_contract() {
        let openapi: serde_json::Value =
            serde_json::from_str(include_str!("../../../contracts/openapi/openapi.json")).unwrap();
        for path in ["/health/live", "/health/ready"] {
            assert!(
                openapi["paths"][path]["get"].is_object(),
                "契约里缺少 {path}"
            );
        }
    }
}
