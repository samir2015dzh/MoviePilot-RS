# P8 阶段验收：与 Python 版接口的差异

<!-- 自动生成：开始 -->
## 接口数

| 项目 | 接口 |
|---|---|
| Python 全部 | 354 |
| 已实现 | 325 |
| 所有者裁定不移植：GitHub 授权登录 | 9 |
| 所有者裁定不移植：账号密码登录取 Cookie | 2 |
| 所有者裁定不移植：版本列表 | 1 |
| 所有者裁定不移植：插件市场 | 17 |

## 核对内容

| 核对项 | 范围 | 测试 |
|---|---|---|
| 方法、路径、鉴权依赖、集合与分页、响应类型、路径参数、查询参数 | 全部 323 个登记的接口 | `readonly_http.rs` |
| 没有凭据与凭据无效时的响应 | 308 个与 306 个接口 | `parity_http.rs` |
| 改坏的参数与请求体的校验结果（位置、文案、类型、次序） | 209 个接口的 2500 条请求 | `parity_http.rs` |
| 200 响应：回放 Python 录制的契约 | 259 个 | 各模块的测试 |
| 200 响应：按 Python 的响应模型校验 | 45 个 | `readonly_http.rs` |
| 200 响应：下表单独列出 | 21 个 | 见下表 |
| 接口文档 | 只列已实现的接口，描述与 Python 相同 | `api_docs_http.rs` |

单独核对 200 响应的接口：

| 接口 | 测试 |
|---|---|
| `DELETE /api/v1/mcp` | `mcp_http.rs` |
| `DELETE /api/v1/transfer/queue` | `transfer_queue_http.rs` |
| `GET /api/v1/system/message` | `message_http.rs` |
| `GET /api/v1/system/progress/{process_type}` | `system_ops_http.rs` |
| `GET /health/live` | `readonly_http.rs` |
| `GET /health/ready` | `readonly_http.rs` |
| `POST /api/v1/auth/exchange` | `auth_http.rs` |
| `POST /api/v1/login/access-token` | `readonly_http.rs` |
| `POST /api/v1/login/initialization` | `auth_http.rs` |
| `POST /api/v1/mcp` | `mcp_http.rs` |
| `POST /api/v1/mfa/otp/disable` | `readonly_http.rs` |
| `POST /api/v1/mfa/otp/generate` | `readonly_http.rs` |
| `POST /api/v1/mfa/otp/verify` | `readonly_http.rs` |
| `POST /api/v1/mfa/passkey/authenticate/finish` | `auth_http.rs` |
| `POST /api/v1/mfa/passkey/authenticate/start` | `readonly_http.rs` |
| `POST /api/v1/mfa/passkey/delete` | `auth_http.rs` |
| `POST /api/v1/mfa/passkey/register/finish` | `auth_http.rs` |
| `POST /api/v1/mfa/passkey/register/start` | `readonly_http.rs` |
| `POST /api/v1/system/update/check` | `readonly_http.rs` |
| `POST /api/v1/system/update/download` | `readonly_http.rs` |
| `POST /api/v1/system/update/install` | `readonly_http.rs` |

## 没有实现的接口

### 所有者裁定不移植：GitHub 授权登录（9）

2026-12-22 裁定；仍可在配置里填写 `GITHUB_TOKEN`。

- `POST /api/v1/github/auth/manual`
- `POST /api/v1/github/auth/poll`
- `POST /api/v1/github/auth/start`
- `DELETE /api/v1/github/auth/token`
- `POST /api/v1/login/github-auth/manual`
- `POST /api/v1/login/github-auth/poll`
- `POST /api/v1/login/github-auth/start`
- `GET /api/v1/login/github-auth/status`
- `DELETE /api/v1/login/github-auth/token`

### 所有者裁定不移植：账号密码登录取 Cookie（2）

2026-12-24 裁定（#118）去掉内置浏览器；Cookie 靠 CookieCloud 同步或手动更新。

- `GET /api/v1/site/cookie/{site_id}`
- `POST /api/v1/site/cookie/{site_id}`

### 所有者裁定不移植：版本列表（1）

2026-12-22 裁定。

- `GET /api/v1/system/versions`

### 所有者裁定不移植：插件市场（17）

2026-12-22 裁定不要插件市场，所有者在用的插件编进程序。

- `GET /api/v1/plugin/history/{plugin_id}`
- `GET /api/v1/plugin/install/{plugin_id}`
- `POST /api/v1/plugin/instance/{instance_id}/purge`
- `DELETE /api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target`
- `PUT /api/v1/plugin/instances/{plugin_id}/{instance_id}/default_target`
- `GET /api/v1/plugin/rating`
- `GET /api/v1/plugin/rating/{plugin_id}`
- `POST /api/v1/plugin/rating/{plugin_id}`
- `GET /api/v1/plugin/readme/{plugin_id}`
- `GET /api/v1/plugin/releases/{plugin_id}`
- `GET /api/v1/plugin/source/{plugin_id}`
- `POST /api/v1/plugin/source/{plugin_id}`
- `POST /api/v1/plugin/source/{plugin_id}/install`
- `GET /api/v1/plugin/source/{plugin_id}/options`
- `GET /api/v1/plugin/statistic`
- `DELETE /api/v1/plugin/{plugin_id}`
- `POST /api/v1/system/setting/PLUGIN_MARKET/sync-wiki`
<!-- 自动生成：结束 -->

## 核对时发现并修掉的差异

都是请求校验，正常的请求不受影响。

| 接口 | 原来 | 现在与 Python 相同 |
|---|---|---|
| `POST /download/`、`POST /mediaserver/exists_remote`、`POST /mediaserver/notexists` | 媒体信息只查少数字段，类型写错时照常处理，个别返回 500 | 逐字段校验，返回 422 并指出位置 |
| `DELETE /history/transfer` | 外部整理的登记说明没有逐字段校验 | 同上 |
| `POST /site/priorities`、`/storage` 收列表的接口 | 请求体为 `null` 时提示类型不对 | 提示缺少请求体 |
| `/storage` 收文件项的接口 | 子项不是对象时的位置与文案不同 | 相同 |
| 收嵌套对象的配置与请求体 | 嵌套项不是对象时的错误类型不同 | `model_attributes_type` |
| `POST /transfer/ai-queue/{history_id}/resolve`（重新规划） | 路径与必填项的问题只报一种 | 一起报告 |
| `POST /user/avatar/{user_id}` | `multipart` 缺少 `boundary` 时的文案不同 | 相同 |

另外给 `POST /system/update/{check,download,install}` 补了响应模型测试，此前没有任何接口测试。这三个接口只在没有资源更新器时测过，
更新本身由 `mp-resource` 的测试覆盖。

## 有意与 Python 不同

本单：

- 接口文档只列已实现的接口，不再引用的模型与安全方案一并去掉；其余描述与 Python 相同。
- 项目名与接口前缀写进页面时转义。Python 原样拼接，项目名里的标记会当作脚本执行，属安全问题。
- 改项目名后文档标题立即更新，Python 要重启。

P8 其他工单，各条的理由与用例见 `contracts/README.md` 对应目录的说明与测试里的名单：

| 工单 | 主要差异 |
|---|---|
| #85 配置写入 | 密钥类设置的提示与日志不带值；`SECRET_KEY`、`RESOURCE_SECRET_KEY` 不能为空；类型不符时直接报失败 |
| #86 用户与授权 | 改密码、停用、升降权后旧令牌立即失效；关联码限次；头像按内容识别并限制大小 |
| #87 通知 | 没有本渠道接收人时不发送；保存渠道配置的响应不带凭据；重试只重发未确认的渠道 |
| #88 消息与命令 | 关联码只在私聊接受；重复投递的消息只处理一次；`/redo` 不会先删文件再跳过 |
| #89 TMDB 与豆瓣 | 编号按一个路径段编码；经代理超时后重试一次；超出 64 位的整数返回 422 |
| #90 识别与刮削 | 管理用户只能刮削已配置的目录；单个文件失败继续其余文件 |
| #91 图片代理 | 每一跳都检查并固定地址；拒绝 TIFF 等格式；不沿用旧缓存文件 |
| #92 日志与重启 | 日志目录不跟随符号链接；实时流定期重查权限并限制连接数；重启由外层拉起 |
| #93 网络测试与自检 | 不检查 Python 依赖与插件市场；`GITHUB_TOKEN` 不发给第三方；`--fix` 真正写入令牌 |
| #94 备份与清理 | 不跟随符号链接；跨进程加锁；`pg_dump` 版本低于服务端时先报错 |
| #98 内置插件 | 静态资源只提供编译进程序的文件，提示不带服务器路径；停用立即关闭定时服务、命令与自带接口；保存配置失败时原来的继续运行；停用的插件也能看和改配置 |
| #99 下载任务分类与标签 | 清理标签只删本插件写法的，拿不准时一个都不删；事件不覆盖已有分类，补全设置分类前再查一次；先加新标签再移除旧标签；类型或 TMDB 查不到时不设分类；暂时识别不了的不永久缓存 |
| #100 订阅规则自动填充 | 二级分类规则不覆盖添加订阅时自己填的，只填空字段、替换默认订阅设置带来的值；重复投递不再写也不再记历史；由种子信息写成的规则先验证能匹配这个种子，写不出来就不填；写错的正则、不存在的站点与规则组跳过 |
| #101 识别词同步两件 | 只换掉有记录证明是插件写的行，手写的识别词不删、不改、不挪，已有的不重复写；从 Python 版切换后分不清的行全部留下并提醒一次；网页、空内容与过大的内容当作失败，保持原样；几个订阅共用的行等最后一个撤下才删；`GITHUB_TOKEN` 只经 HTTPS 发给 GitHub；词表清单里的地址不能指向内网 |
| #102 下载器助手 | 自动删种默认关闭，条件逐条从正反两面验证，分不清的不删；丢失文件的任务要相隔 10 分钟的两轮都丢失才删，太多时一个都不删并提醒；按数据路径认任务，同名的、还有数据文件的不删；没有残留时不要求下载器删数据；删除前重新查询一次；只移除同前缀、同站点的旧标签 |
| #103 TMDB 剧集组刮削 | 只支持 Emby 与本地存储；按集号对应，不按次序，自动匹配还要集号连续、没有别的剧集组也对得上；TMDB 编号一致（没有编号时标题年份一致且唯一）、分集列表与剧集组都取全才写；空的标题与简介不写；条目原样带回，只改要改的几项；内容没变不写，同一张图不重传，锁定且已有图的不动；图片只从设置的域名下载，确认是图片才用；两个接口要超级管理员，手动刮削放到后台、同一部剧不重复执行 |
| #104 站点数据统计 | 同名的站点各用各的读数；同一站点同一天的多条读数只算最新一条；上传量相同的站点在通知里都列出；接口刷新没有登录成功时回失败与原因，不再说成功；“立即运行一次”启动定时服务里的刷新，正在刷新时不重复；接口密钥放在 `X-API-KEY` 头里也可以；无穷与非数当作没有读数 |
| #105 站点自动签到 | 站点自动更新已去掉（#118），Cookie 失效时只提示用 CookieCloud 同步或手动更新；跳转到别的主机不带 Cookie；从 2.6.1 切换后当天签过的不重复签；看到完成提示才算签到成功；U2 九点以后补签 |
| #118 去掉内置浏览器 | 站点开关「用 FlareSolverr 打开」只看有没有填 `FLARESOLVERR_URL`，不看 `BROWSER_EMULATION`；没有填时说明原因，FlareSolverr 失败时按打不开处理、原因写进日志，都不改用内置浏览器或普通请求；不能用账号密码登录取 Cookie，聊天里旧的写法只回说明 |
| #95 MCP | 数据库工具的只读与凭据保护由数据库事务保证；确认令牌用过就一直作废；`show_secrets` 的各种写法都要确认；受限的管理员密钥能正常使用；审计日志不写参数 |
| #114 凭据 | 数据库工具读写 15 张存有凭据的表都要 `show_secrets=true` 并确认（名单见 `crates/mp-mcp/src/database/sql.rs`，Python 只管 `systemconfig`）；`COPY` 一律不允许；下载事件处理完成后去掉记录里的站点 Cookie、下载地址与种子内容，以前完成的记录启动后分批补清，待投递与死信的不动；添加下载失败的日志写站点与种子名称，不写下载地址与磁力链接原文 |

## 照搬的 Python 行为

- 删除一条 TMDB 识别缓存不清接口响应的缓存。TMDB 刚补上资料时，马上重新识别仍可能得到旧结果，要再执行「清理缓存」。
- 下载器助手（#102）的自动做种会恢复所有已完成而停着的任务，包括用户手动停下的和达到分享率后停下的；不想恢复的要加排除标签。

## 没有核对结果的样例

没有。`GET /plugin/file/{plugin_id}/{filepath}` 依赖 Python 的插件运行时，#96 导出时没有结果；已由 #98 用真实的插件运行时导出，见
`contracts/plugin/scenarios.json` 的“静态资源”场景。

## 正式装配下的验收

`crates/moviepilot/src/acceptance/periphery.rs`：按 `main.rs` 的次序装配，全部经接口操作，外部服务是本机替身。

| 用例 | 内容 |
|---|---|
| `settings_and_channels_apply_at_once` | 接口文档开关保存后立即生效；新加的渠道立即收到订阅通知；消息历史与通知中心能查到，清空后不再列出，内容不含凭据 |
| `maintenance_runs_from_the_interface` | 手动备份、校验、删除；打开数据清理后手动执行，只删过期的消息；自检报告不含口令 |
| `deleted_recognition_cache_is_looked_up_again` | 改 TMDB 密钥后立即使用新密钥，识别缓存仍在；删掉其中一条再识别，会重新查询并得到新结果 |

订阅、下载、整理与刮削的完整流程见同目录的其他用例。没有验证：真实 TMDB、Telegram、企业微信、Emby、qBittorrent 与站点，浏览器里的页面。
