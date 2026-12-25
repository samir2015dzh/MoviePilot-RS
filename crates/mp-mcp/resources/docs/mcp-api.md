# MoviePilot MCP 接入说明

本文面向通过 MCP 调用 MoviePilot 的外部 Agent 和工具开发者。接入后，客户端通过工具目录发现能力，按 JSON Schema 构造参数，并根据业务结果判断操作是否完成。

### 订阅活动日期筛选（REST）

`GET /api/v1/subscribe/{id}/activity` 保留 `history`、`kind`、`days`、`before` 与 `limit`。
需要精确查询本地日期时，使用带时区的起始时间（`since`）和截止时间（`until`），两者必须成对提供；
起始时间包含边界，截止时间不包含边界，且不能与最近天数（`days`）同时提供。
无时区、缺少一端、截止时间不晚于起始时间或组合冲突时返回 `422`。
服务端将边界归一化为 UTC 毫秒精度后再查询，响应分页对象增加
`supports_date_filter: true`。该字段用于客户端判断后端能力，不新增 MCP operation；未提供边界时
`days` 的旧行为不变。

### 已有的跨来源 TMDB 对应关系

登录用户可通过 `GET /api/v1/media/mapping` 查询非 TMDB 影视来源已有的对应关系，
参数为 `media_source`、`media_id` 和可选的 `type=movie|tv`、`season`。接口返回统一响应，
`data` 为关系或 `null`；只查本地缓存及 Server，不现场按名称匹配，也不增加 Agent operation。
关系包含 `tmdb_id`、`tmdb_type` 和 `tmdb_season`，剧集外链使用 TMDB 季号而非原来源季号。

转换流程仅对“非 TMDB → TMDB”接入此查询；未命中时沿用原转换，成功后向 Server 后台共享。
沿用 `MEDIA_RECOGNIZE_SHARE` 开关，服务地址为 `MP_SERVER_HOST + /recognize/mapping`，
独立于种子名识别接口 `MEDIA_RECOGNIZE_SHARE_API`。中心查询总时限 800 毫秒，上报 500 毫秒；
成功关系缓存一小时、未命中十分钟，故障冷却三十秒，并合并并发查询、限制在途请求数。
详情页独立异步补充 TheMovieDb 外链，查询失败时保留原详情及操作。

共享关系未命中时，登录用户可在详情页主动点击，经 `POST /api/v1/media/mapping/match`
按需查找。请求体为 `media_source`、`media_id`、必填的 `type=movie|tv` 和可选 `season`
（电影不能带季号）；返回统一响应，`data` 为关系或 `null`（查找完成但没找到）。处理顺序为：
先查共享关系（与上面的查询共用缓存），命中直接返回；再读本进程 10 分钟内的结论，找到与没找到都记；
仍没有时执行与订阅相同的来源转换，成功后尽力写回 Server。同一条目同一时间只查找一次，
请求断开不取消查找；同时查找的条目最多 4 个，超出返回 429；单次查找总时限 180 秒，
超时或异常返回 502 且不记录结论；查找服务未就绪或正在关停返回 503。

写回是尽力而为：客户端处于故障冷却、在途已满或共享开关关闭时不上报；Server 已有关系时以 Server
为准，客户端缓存随之修正，之后的查找立即返回 Server 的关系。共享开关关闭时仍可查找，只是不查询
也不上报。以上状态只在本进程，安全模式下多个 worker 各自独立。此接口同样不增加 Agent operation。

Server 使用独立 SQL 表长期保存关系，不属于识别缓存清理范围。公共上报只补缺，
管理后台可纠正目标或撤销错误关系；撤销保留记录，防止旧实例覆盖。实例正缓存最多一小时后更新。

### 种子重新识别与下载失败重试

管理员调用 `torrent.cache.reidentify`（`POST /api/v1/torrent/cache/reidentify/{domain}/{torrent_hash}`）
成功识别并保存媒体身份后，会清除该资源在修正前后身份下的自动下载失败冷却和原下载地址的无效标记。
该操作不会主动提交下载；随后可重新触发订阅搜索或手动下载，以重新检查链接。其他资源、下载器重复提交保护
和站点限流不受影响。识别无结果、缓存保存失败或清理事务失败时，不清除失败保护；清理失败会明确返回失败。

智能订阅搜索中，同一目标已收集的合格候选全部处于下载冷却时，本轮不再为该目标继续深翻。
缺集仍然保留，其他目标继续搜索；新页发现该目标的替代资源时重新参与择源。完整搜索保持深页查找策略。
本轮正常结束后，`subscription.execution.get` / `subscription.execution.list` 返回终态与实际提交计数，
并在现有 `error` 摘要中保留资源冷却原因和最早可重试时间，避免把资源冷却显示为等待站点配额。
种子网络请求会保留 HTTP 状态，超时、代理、TLS 和连接故障以不含 URL 凭据的类别反馈。

### 外部整理历史登记

管理员可通过 `transfer.history.register`（`POST /api/v1/history/transfer`）登记已经完成的
外部复制、硬链接或移动。请求提供源与目标存储、绝对路径、整理模式，以及管理员确认的
电影或电视剧身份、标题和可选季集。接口不移动文件、不刮削、不操作下载器，也不会触发
后续整理事件。媒体声明不代替媒体识别结果，调用前应确认所填信息。

复制要求两个普通文件存在且大小相等；硬链接还要求本地存储中两个不同目录项对应相同
设备和 inode；移动要求源已确认不存在，只核验目标。符号链接（含悬空源链接）、目录、
存储查询失败或不一致回执均拒绝。上述核验不等于内容校验和，也不保证文件以后不变。
超级管理员可登记当前存储提供方可访问的绝对路径，不限于配置的下载或媒体库目录。

成功返回 `history` 和 `created`。相同源、目标及媒体声明的重试返回最初的回执，保留原
登记人和时间；不同声明、内部整理、失败历史或持久任务绑定均返回冲突，不覆盖原行。
登记审计由服务器生成，旧历史来源保持未记录。`GET /api/v1/history/transfer` 可增加
`origin=external`，列表和总数同时筛选；历史页面提供对应筛选和登记审计显示。

审计身份以完整的 `actor_id` 为准，`actor_name` 是最多 128 字符的名称显示快照：
非空且未超长时原样保留，超长时取前 127 字符加 `…`，空名称显示 `#<actor_id>`。
该显示处理不改变账号名称规则，重复登记仍返回最初保存的身份和名称快照。

数据库升级只增加可空 `origin` 与 `registration` 列，保留既有源地址唯一约束和旧记录。

**最短调用路径：**配置连接与密钥 → `initialize` → `notifications/initialized` → `tools/list` → `tools/call`。已有 MCP 客户端通常会自动完成初始化和工具发现，只需配置下表中的连接信息。

### 插件静态资源

`GET /api/v1/plugin/file/{plugin_id}/{filepath}` 继续校验资源访问权限，返回私有浏览器缓存和 `ETag`；条件请求命中时返回无响应体的 `304`。`v` 参数与当前插件版本
一致时允许长期缓存，其他资源每次重新校验，更新后不复用旧文件内容。插件资源仍不进入
前端 Service Worker 的通用脚本缓存。

### 媒体服务器图片缩略

`GET /api/v1/system/img/{proxy}` 可选 `maxWidth`（1 至 2048 像素）与 `quality`（0 至 100）。
原始图片 URL 的签名与访问目标先按原有规则校验，随后仅对 Emby 的
`Items/{id}/Images/Primary`、`Backdrop`、`Thumb` 地址添加上游缩略参数；媒体标签、鉴权字段、
子路径及原有更小的尺寸保持有效。原图和各个缩略版本使用不同的磁盘缓存键。
未传参数或其它图片协议仍按原图获取，不承诺任意外站都支持上游缩略。

图片与插件静态文件使用浏览器 HTTP 缓存；Service Worker 不对这些资源强制 `no-store`，
也不把它们写入按 URL 共享的 Cache Storage。图片代理响应使用私有缓存，按资源 Cookie
和 Authorization 区分缓存变体；切换身份后重新校验访问。其它业务 API
继续按 `no-store` 读取。

### 最新入库观看状态与已入库单集

`library.latest`（`GET /api/v1/mediaserver/latest`）为当前查询账号返回最新入库条目，新增可空
`item_type`、`played`、`unplayed_count`。Emby 的 Series/Season 未看集数只统计已有未看集，
不统计缺集；电影没有集数角标。旧服务、字段缺失或不支持观看状态时保留 `null`，不可补零或据入库标记判定已看完。
查询账号为与当前 MoviePilot 账号同名的 Emby 用户，匹配不到时回退配置账号或管理员，详情见 [媒体查询内容契约](media-server-query.md)。条目不含跳转到 Emby 的链接。

电视剧详情页先调用 `GET /api/v1/mediaserver/episodes?itemid=<series-item-id>`，返回
`data` 中按季号和集号映射的已入库单集媒体服务器 ID。季号 `0` 表示特别篇；缺集不会返回。
可选 `server` 参数精确绑定条目所属服务器，避免不同服务器复用条目 ID 时选错内容。
宿主只告知 Emby 中已有哪些剧集，不提供跳转到 Emby 播放的地址。

### 插件生命周期忙碌与超时

`plugin.runtime.status`（`GET /api/v1/plugin/runtime`）的可选 `active_operation` 返回当前
`operation`、`plugin_id`、`hook`、`elapsed_seconds` 与 `hook_elapsed_seconds`；空值表示没有
持有者。有在途变更或钩子时 `ready=false`，准备态数量仍由 `pending_count` 独立表达。
同一时刻只做一个插件变更，忙时在副作用前明确拒绝。初始化最多两分钟，超时按加载失败处理。
遇到执行结果未知时先只读检查此摘要及插件实际状态，不能仅凭超时重复提交变更。

### 插件配置替换防护

`plugin.config.update` 和 `PUT /api/v1/plugin/{plugin_id}` 替换整份配置，不是增量修改。
提交前应读取当前配置模型，保留不打算删除的字段；遗漏字段仍会被删除。
已有非空配置时，REST 入口拒绝用空对象覆盖；原本没有配置项的插件仍可保存空表单。
MCP 网关要求更新对象非空，且拒绝把 `***` 等宿主脱敏占位或被局部遮蔽的凭据写回。
若当前上下文只剩脱敏值，请通过插件配置界面修改，不要把占位当作原值。

### 订阅下载的提交来源

新产生的订阅下载在订阅活动和日志中区分“首次订阅”“洗版升级”或“全集洗版”。
下载通知的标题和正文按通知模板渲染，不额外拼接来源标签。
该标记来自提交前订阅的已下载事实与最终选集，不改变过滤、优先级、选集和下载策略。
同一整包包含已下载集与缺集时计作一次洗版任务，分别保留 `initial_episodes` 和
`upgrade_episodes`；`best_version_full` 表示此次提交使用的全集洗版模式。

- `GET /api/v1/subscribe/{id}/activity` 的 `counts` 保留 `submitted` 总量，增加
  `initial_submitted`、`upgrade_submitted`、`full_upgrade_submitted`；最后一项是洗版计数的子集。
- 活动详情 `details.resources[].subscription_download` 保存 `subscription_id`、
  `submission_type`（`initial` / `upgrade`）、`best_version_full` 及两类集数。
  活动可从订阅历史继续查看，恢复重试按资源去重，不重复累计成功回执。
- `GET /api/v1/subscribe/execution/batches` 及其 `/{batch_id}` 详情返回 `download_counts`、
  `downloads` 和 `downloads_omitted`，并在各搜索任务快照中提供 `rejected_count` 与
  `rejection_reasons` 以区分“站点无相关资源”与“候选资源被分辨率/质量/规则过滤”。
  分类数量按成功下载任务计数，与搜索任务完成数量独立；明细最多 100 条，裁剪不影响总量，
  访问权限沿用整批订阅归属校验。
- 下载历史的 `note.subscription_download` 保留同一来源，`note.source` 继续保留原入口信息。
  下载处理上下文在持久事件恢复后保留该来源，已冻结的通知保持模板渲染结果。

升级前历史没有来源标记，界面显示“未记录”，不会按当前订阅设置追溯推断。
普通订阅的首次提交与洗版订阅补缺在活动中都标记为首次订阅。

### 资源搜索诊断

Web 影视精确与标题 SSE 的 `manual_paging=true` 模式在最终 `done` 事件增加可选
`diagnostics`。V1 的 `scope=page` 仅覆盖当前页请求，续页沿用来源中的 `search_id`。
旧后端可缺省此字段，客户端应兼容 `null` 和未知原因代码。普通资源 API 的 `data` 数组
及 `GET /api/v1/search/last` 保持原合同。

- `searched_sites` 提供实际调度来源的 `site_id`、`site_name`、`attempted`、`outcome`
  和 `raw_count`。状态为 `success`、`empty`、`error`、`cooldown` 或 `unknown`；
  未发请求的冷却标记为 `attempted=false`。别名请求和摘要补取的数量按站点累加。
- `stage_counts` 包含候选数 `candidates` 和保留数 `retained`。`rejection_reasons`
  使用 `{code,count}`：`filter_params`、`filter_rules`、`title_missing`、`scope_mismatch`、
  `identity_mismatch`、`caller_filter`、`duplicate`。身份不符可能包含类型不符；
  索引器内部未报告的丢弃原因不作推测。
- `rule_groups` 包含 `name`、`status`、`reason`、`media_type` 和 `categories`。
  `effective` 表示规则适用，`skipped` 不增加拒绝数。标题搜索沿用过滤器的空媒体上下文。
- `warnings` 使用 `{code,rule_group?,rule_ids?}`，代码包括 `rule_group_not_applicable`、
  `rule_group_missing`、`provider_error`、`provider_cooldown`、`provider_outcome_unknown`。
  所选且适用的规则组还会检查配置：`rule_id_invalid` 表示 ID 不符合解析语法，
  `rule_id_missing` 表示引用的 ID 不存在，`rule_syntax_invalid` 表示运算符、括号或层级
  语法无效。前两者通过可选 `rule_ids` 保留完整 ID，包括旧 ID 的外围空白；没有相关
  ID 时省略该字段。配置告警不增加资源拒绝计数，也不意味着所有优先级层级都已执行。
  原始解析异常、下载地址和凭据不进入诊断。

升级时数据库迁移会将存量不符合语法的自定义 ID 转为英文字母和数字，
并同步改写规则组中的完整操作数引用。保留规则名称、匹配内容、顺序、媒体范围和其它
字段；与内置或已有 ID 冲突时追加数字后缀。仅包含数字或清理后为空的 ID 添加 `Rule`
前缀。去除外围空白后无法唯一定位引用时中止迁移，需先通过自定义规则改名 API 修复，
不会猜测引用归属或保存半套变更。新 ID 保持两套解析器的“至少包含一个字母”约束。
升级前备份沿用数据库自动备份开关；数据降级不自动恢复失效 ID。

`GET /api/v1/search/last/context` 按认证用户返回完整的 `params`、`results` 和可选
`diagnostics`。同一用户并发搜索按完成顺序保存，异常或取消保留上次完整记录。普通
影视、标题 API 和旧 SSE 完成后也保存结果（含空结果），`diagnostics=null`。
旧全局缓存不迁移，升级后需重新搜索；首次搜索前返回
空参数、空结果和 `diagnostics=null`。

### 大集合查询窗口

`POST /api/v1/media/status` 接受 1 至 50 个媒体身份/标题/年份/季号查询，按输入顺序返回
`item_id`、对应本地缓存记录中的精确服务器名称 `server`、`subscribed` 与已确认身份的各季订阅模式 `seasons`。查询使用本地媒体库和
当前用户可见订阅，不调用外部媒体服务器，不返回完整订阅表。影视入库查询未命中时，
查询缓存或中心服务已有的 TMDB 关系，使用目标类型、ID 和季号再次查本地媒体库，
不执行名称匹配或读取完整媒体详情。目标季未知时保留请求季约束，不用其它季代替。
订阅原生身份未命中时，复用媒体身份转换查询共同 TMDB 身份；同一请求内复用订阅快照和转换结果。
转换可能读取外部元数据，失败后仍保留标题、年份提示回退。普通用户仍受 owner 限制。
该界面专用批量端点不新增 Agent 操作。

`subscription.find` 也先按原生身份、再按共同 TMDB 身份查找；可通过 `episode_group`
限定剧集组。创建影视订阅时，同用户、同类型、同季和同剧集组的跨源身份若已确认等价，
返回已有订阅 ID，不覆盖旧配置、进度或重复发出新增通知。标题、年份相似只用于展示回退，
不据此合并或删除订阅。TMDB 和豆瓣使用同一确认规则。

`search.recommend` 的 `check_only=true` 只读当前状态，不读取全量搜索结果缓存；
推荐禁用时也直接返回 `disabled`。`force=true` 保留优先级，确实启动任务时才读取候选。
前端轮询等待上次请求结束后再间隔五秒，后台标签暂停发包，离开资源页后停止轮询。

卡片搜索配置与 `system/env` 在前端共享最多三十秒的只读快照，并合并并发请求；
各表单持有独立副本。相关站点、系统设置和订阅写操作成功后，以及登录身份变化后，
快照立即失效，在途旧结果不能写回新会话；失败查询允许重试。

`GET /api/v1/site/test/{site_id}` 检查站点连通性和适配器支持的登录状态。普通站点只检测
网页和 Cookie，连通测试通过不代表「用户认证」中的 UID、Passkey 等凭据有效；API 站点使用
各自已适配的登录接口。独立的用户认证仍通过 `POST /api/v1/site/auth` 执行，成功保存时清除
切换站点遗留的其他已知站点前缀字段；启动认证也会过滤这些字段，未知扩展参数继续兼容。
过滤后参数为空时直接拒绝请求，避免资源改为读取环境变量并认证其他站点。
认证资源 `3.0.7` 起区分超时、DNS、代理、TLS、HTTP 状态及接口内容异常；请求日志记录
脱敏主机、耗时、HTTP 状态和安全调用位置，不输出请求参数、完整 URL 或原始异常字符串。

`GET /api/v1/site/userdata/{site_id}` 支持 `page` / `count`；趋势界面使用最近 90 条记录，
并传入 `latest_seeding_only=true`，仅窗口内最新记录携带 `seeding_info`，历史统计字段不变。
省略该选项时保留每条记录的完整明细；这不会删除或修改采集历史。

`GET /api/v1/site/category/{site_id}` 只返回分类项，不包含 `field`、`delimiter`、`param`
等搜索配置。分类 `id` 支持整数和文本，数字字符串沿用整数响应；客户端应保留返回值，
浏览资源时将所选分类用逗号拼接后传入 `site.resource` 的 `query.cat`，不要强制转为整数。

`GET /api/v1/torrent/cache` 支持可选 `page` / `count`，每页最多 200 条，省略两项时保留全量合同。
`title` 为不区分大小写的标题包含条件，`site` 为站点名称精确条件，均在分页前应用。
`brief=true` 将描述截至 200 字符，缓存 hash 仍由完整原文生成。
返回的 `count` / `sites` 是完整缓存统计，`total` 是筛选后数量，`site_names` 包含完整可选站点。
分页只限制明细构造和响应，不改变底层缓存读取语义。

### 通知配置与交互身份

渠道用户和管理员统一在用户管理右下角“渠道授权”弹窗管理。`GET /api/v1/authorization/`
返回成员和脱敏渠道目录；`POST /api/v1/authorization/` 直接添加授权，
`PUT /api/v1/authorization/{member_id}` 批准、拒绝、调整或停用。仅网页登录系统管理员可管理。
`POST /api/v1/authorization/binding` 为当前已登录账号生成五分钟一次性关联码，由本人在原渠道私聊提交。
成员无需网页登录账号，普通成员 API 只开放明确的搜索、订阅、下载能力，定时任务另行授权。
渠道内部令牌限定 operation、HTTP 方法与路径，并实时校验授权，不可用于其它路由或网页登录。
旧白名单按通知实例迁移，投递接收人不再隐含授权。详见[通知渠道授权](channel-authorization.md)。

`slash.run` 返回的是命令已触发，不代表后台命令或通知已完成。消息渠道发起的命令使用
宿主签名的渠道用户身份；请求头不能指定其他用户，渠道身份缺失或不匹配时会拒绝执行。
Web 会话沿用当前用户；无渠道调用不携带收件人。

`GET /api/v1/message/history` 分页返回消息表中的全部历史记录（包含 `action=0` 的接收消息与
`action=1` 的发送消息，`GET /api/v1/message/web` 作为兼容入口保留相同行为）；
`GET /api/v1/message/notification` 仅返回清理水位之后的系统已发送通知（`action=1`），
其可空 `poster` 字段提供独立媒体海报。
新通知从已有媒体上下文提取海报；`image` 继续保留原有渠道图片语义。
旧通知及没有海报的通知返回 `poster: null`，客户端不应将背景图裁切成海报。

`POST /api/v1/notification/config` 保存通知渠道时要求名称和稳定 `id` 各自唯一。
改名应保留原 `id`；复制为新的渠道实例应使用新的 `id`，避免共享登录凭据。
通过消息渠道发起普通重启时，完成回执保留发起时的 `source` 配置。

### 文件整理与恢复

`transfer.history.delete`（`DELETE /api/v1/history/transfer`）以数据库历史为准处理文件清理。
失败记录的目标路径和目标快照均为空时，`deletedest=true` 返回目标步骤 `already_missing`，
允许删除记录；源文件仅在 `deletesrc=true` 时处理。成功记录或已有目标路径但缺少快照的记录
仍保留校验失败结果。关联持久任务须先通过失败终态及结算版本校验，独立结算回执继续保留。

自动选择目的目录时，整理请求应将 `target_path` 留空，由源存储、源目录、媒体类型和分类
匹配启用的存储目录配置；未匹配且没有显式目标路径时，整理会以“未找到有效的媒体库目录”拒绝。
`downloader` 为空不代表使用默认目标路径，也不会自动选择存储根目录。

显式传入 `target_path` 时，若未匹配目录配置，则保留自定义目标路径，并按请求的类型、分类
子目录开关拼接路径；例如 `/media` 可得到 `/media/电影/华语电影`，不会自动补入 `links`。
该分支在预览和实际规划时均输出 WARNING，包含源存储与路径、传入的目标根路径及计算后的目标路径。
需要使用已配置的库路径时，请选择自动匹配，并在执行前通过整理预览核对目标位置。

整理成功历史保存 `episode_group`；批量复用历史时仅恢复所有记录共同的剧集组，
不同剧集组应分别提交。目录整理的叶子文件同样遵守冻结的覆盖策略，
`overwrite_skipped` 表示策略拒绝，不能当作文件已导入。

`FileItem` 的可选 `modify_time_ns` 和 `change_time_ns` 保存本地纳秒版本证据，
JSON 使用十进制字符串避免浏览器数字精度丢失，客户端应原样保留查询返回值，不自行生成。
恢复清理发现本地源或目标版本变化时会保留副本并转人工复核；
对于确认为 FUSE 的本地挂载，同路径文件的大小、类型、稳定文件 ID 和纳秒修改时间均一致时，
单独的状态时间变化会记录告警并继续清理。缺少上述凭据或挂载查询失败时仍需复核。
FUSE 重挂载仅设备号变化时，同路径文件的 inode、大小、类型及纳秒修改和状态时间必须全部一致，
才会记录告警并继续清理；设备号和状态时间同时变化不满足此条件，仍保留文件等待复核。
云盘时间戳变化仍按大小与稳定文件标识核验。

同一远端存储的移动若已按源名落地、但最终改名失败，只有源与最终路径均不存在，且原名落点的
稳定文件 ID、大小和类型与冻结源一致时，才保存移动回执并单独补改名。确认改名尚未发生时按
原有重试预算自动重试；进程重启后复用移动回执，不会再次移动。身份不符、缺少凭据或查询失败
仍转人工复核。已进入人工复核的历史任务不会因升级自动释放，须先核实文件现场再处理。
`storage.rename` 的 `recursive=true` 会识别并重命名所有子目录内媒体，随后重命名所选目录。

## 1. 连接与认证

| 配置项 | 值与含义 |
| --- | --- |
| 服务地址 | `https://<MoviePilot 后端地址>/api/v1/mcp`；使用实际可达的后端地址，反向代理有前缀时需一并保留 |
| 传输方式 | Streamable HTTP，向同一个地址 POST JSON-RPC 2.0 消息 |
| 认证请求头 | `X-API-KEY: <API_TOKEN 或个人 mpm_ 密钥>`，也支持个人密钥使用 `Authorization: Bearer <mpm_ 密钥>` |
| 请求类型 | `Content-Type: application/json` |
| 接受类型 | 客户端可发送 `Accept: application/json, text/event-stream`；当前服务端以 JSON 返回调用结果 |
| Schema 模式 | 默认 `full`；客户端无法处理大型 Schema 时，增加 `X-MCP-Schema-Mode: compact`，详见[参数合同](#3-获取和使用参数合同) |

客户端必须能够配置远程 HTTP MCP URL 和自定义请求头。不同客户端的配置文件格式不同，将上述值填入其对应配置项即可。这里的服务地址是 HTTP 入口，不是本地进程启动命令。

整理失败的外部 Agent 处理走 AI 队列（`transfer.ai_queue.list` → `claim` → `resolve`），
事件推送走 Webhook，完整流程、请求格式与签名校验见[外部 Agent 接入指南](external-agent-guide.md)。

认证补充：

- MCP 支持两类密钥，不使用网页登录的 Bearer JWT，也不提供 OAuth 登录流程：
  1. **实例级 `API_TOKEN`**：管理员级集成入口，可访问全部 MCP 暴露工具及管理员操作，要求实例存在有效超级管理员账号；无法设置请求头的客户端兼容 `.../api/v1/mcp?apikey=<API_TOKEN>`，优先使用请求头避免进入 URL 日志。
  2. **用户级个人 MCP API 密钥（`mpm_` 前缀）**：由真实本地网页登录用户通过 `GET/POST/DELETE /api/v1/mcp/keys` 自助签发与吊销（超级管理员可通过 `GET /api/v1/mcp/keys/users/{user_id}` 与 `DELETE /api/v1/mcp/keys/users/{user_id}/{key_id}` 审计并吊销他人密钥）。完整密钥仅在创建响应返回一次，数据库仅保存 SHA-256 摘要，不支持 URL 查询参数传递，也不能调用普通 REST 或密钥管理接口。
- 个人 MCP 密钥在每次请求时实时核验有效期、不可变账号身份、账号启用状态与最新网页权限，并支持按密钥收敛权限（`read_only` 只读模式与 `scopes` 分类子集，取账号实时权限与密钥范围的交集，只收敛不提权）：
  - 普通用户的个人密钥以及开启 `read_only`、限定 `scopes` 或 `operations` 的降权密钥（即使归属超级管理员）仅暴露受实时权限约束的业务网关：`moviepilot_api_read`、`moviepilot_api_write`、`moviepilot_api_dangerous`（只读密钥仅 `moviepilot_api_read`），各自的 `oneOf` 合同与 `operation_id` 枚举按有效权限裁剪，裁剪后为空的级别不出现，并在执行时复核；下载器/媒体服务器/数据库原生工具不可见且不可调用。
  - `operations` 是可选的操作白名单，条目为精确 `operation_id`（如 `media.search`）或前缀通配（如 `subscription.*`）；非空时只放行命中的业务操作，与账号权限、`read_only`、`scopes` 取交集。创建密钥时传入，数据库迁移 `03eb4407ac03` 为存量密钥补充该列（空值表示不按操作裁剪）。
  - 未降权的超级管理员个人密钥保留完整 MCP 工具能力，同时支持按客户端独立吊销与设置有效期。
  - 权限收紧、账号停用或密钥吊销后，下一次 MCP 请求立即失效；每把个人密钥受独立滑动窗口限流保护（默认 120 次/分钟，超限返回 HTTP `429` 与 `Retry-After`），并记录脱敏调用审计日志。
- Streamable HTTP 入口校验浏览器 `Origin` 请求头：非浏览器客户端（无 `Origin`）直接放行，携带 `Origin` 时仅放行同源、本机回环到回环及已配置的 `APP_DOMAIN`，其余返回 HTTP `403` 防范 DNS Rebinding。
- `tools/list` 与 `/mcp/tools` 为每个工具附带 MCP 行为提示注解 `annotations`（`readOnlyHint` / `destructiveHint` / `idempotentHint` / `openWorldHint`）：`moviepilot_api_read` 与知识工具为 `readOnlyHint: true`，`moviepilot_api_write` 为非破坏性写入，`moviepilot_api_dangerous` 与 `database_operation` 等为 `destructiveHint: true`。
- 每个请求都需要认证，包括初始化、发现工具和终止会话。
- 声明需要确认的操作在 MCP 路径上**强制**二次确认：首次调用返回 `confirmation_required` 与一次性 `confirmation_token`，不会执行；调用方向用户说明影响并取得同意后，携带该令牌以完全相同的其余参数重试。MoviePilot 不再内置 Agent，也不会代为弹出确认界面。使用全局 `API_TOKEN` 时，隐藏工具只收敛暴露面，不构成权限隔离。

REST 兼容集成接口 `GET /api/v1/subscribe/list` 使用 `X-API-KEY: <API_TOKEN>`，
也接受 `?token=<API_TOKEN>`；缺失、错误凭据或绑定的管理员身份失效时返回 HTTP `401`。
认证成功后可读取全部用户的订阅及总量。MCP 的 `subscription.list` 使用当前用户身份访问
`GET /api/v1/subscribe/`，普通用户只能读取自己的订阅。

下文的 HTTP 示例使用两个占位环境变量，由接入方在自己的环境中设置。不要把真实密钥写进文档、模型提示词或代码仓库。

```bash
MP_MCP_URL='https://moviepilot.example.com/api/v1/mcp'
MP_API_KEY='<该实例的 API_TOKEN>'
```

## 2. 完成一次最小调用

### 2.1 初始化

```bash
curl -sS "$MP_MCP_URL" \
  -H "X-API-KEY: $MP_API_KEY" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  --data '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"example-agent","version":"1.0.0"}}}'
```

成功响应位于 `result`，其中包含 `protocolVersion`、`capabilities`、`serverInfo` 和 `instructions`。服务端支持 `2025-11-25`、`2025-06-18`、`2024-11-05`；请求版本不在支持列表时返回默认版本 `2025-11-25`，客户端应检查是否能继续使用该版本。

随后发送初始化完成通知，**不携带 `id`**：

```json
{
  "jsonrpc": "2.0",
  "method": "notifications/initialized",
  "params": {}
}
```

使用与初始化相同的地址和认证头 POST。当前实现返回 HTTP `204`，没有 JSON 正文。

### 2.2 发现工具

```bash
curl -sS "$MP_MCP_URL" \
  -H "X-API-KEY: $MP_API_KEY" \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
```

读取 `result.tools`。每项包含：

| 字段 | 客户端用途 |
| --- | --- |
| `name` | `tools/call.params.name` 必须使用的精确工具名 |
| `description` | 工具用途、边界与调用提示 |
| `inputSchema` | 本次部署实际提供的 JSON Schema，决定参数名、类型、必填项和可选操作 |

工具目录可能随设置改变。当前 `capabilities.tools.listChanged=false`，不会主动推送目录变更通知；重连或遇到工具不存在时重新发现。不要将本文中的示例当成完整工具清单。

### 2.3 调用一个只读工具

下面查询第一页订阅，不创建或修改订阅：

```bash
curl -sS "$MP_MCP_URL" \
  -H "X-API-KEY: $MP_API_KEY" \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"moviepilot_api_read","arguments":{"operation_id":"subscription.list","query":{"page":1,"count":20}}}}'
```

MCP 响应的外层结构如下。`text` 中的内容为示意业务结果：

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "content": [
      {
        "type": "text",
        "text": "{\"collection\":{\"result_count\":0,\"total_count\":0,\"page\":1,\"count\":20},\"success\":true,\"message\":\"\",\"data\":[]}"
      }
    ]
  }
}
```

`result` 表示协议调用已返回，业务结果在 `content` 的文本块中。文本可解析为 JSON 时再读取其中的 `success`、`error`、`data` 和执行状态；不要仅凭 HTTP `200` 或存在 `result` 判断业务成功。完整处理规则见[结果与恢复](#6-处理结果分页与失败恢复)。

### 2.4 传输约定

| 方法 | 行为 |
| --- | --- |
| `POST /api/v1/mcp` | 每次发送一个 JSON-RPC 对象；不支持批量数组请求 |
| JSON-RPC `ping` | 返回空对象 `result: {}`，可用于检查协议连通性 |
| `DELETE /api/v1/mcp` | 认证后返回 `204`；当前为无状态模式，无需维护服务端 Session ID |

| JSON-RPC `resources/list` / `resources/read` | 列出并读取只读资源（领域 Skill 与公开文档），见[只读资源](#44-只读资源skill-与文档) |

当前没有供旧式 HTTP+SSE 客户端使用的 GET 事件流或独立消息投递地址，也不提供 `prompts/list`。客户端应选择向同一 URL POST 的 HTTP 传输模式。

## 3. 获取和使用参数合同

### 完整模式：按 operation / action 选择分支

默认 `tools/list` 返回完整 Schema。业务网关与原生服务入口使用 `oneOf` 表达不同操作的独立参数合同：

1. 根据任务选择工具。
2. `moviepilot_api_read` / `moviepilot_api_write` / `moviepilot_api_dangerous` 按 `properties.operation_id.const` 选择分支；原生服务入口按 `properties.action.const` 选择分支。
3. 根据该分支的 `required`、`properties`、`enum`、默认值和跨字段规则构造参数。分支中的 `$ref` 应在**整份 Schema** 的 `$defs` 中解析。
4. 只传该操作声明的字段；JSON 字符串、数字、布尔值、数组、对象和 `null` 必须保持正确类型。
5. 若已获得完整参数合同且目标明确，直接调用。无需为每次操作额外执行能力探测，也不要用缺参请求试探写操作。

外部 MCP 客户端不需要访问 MoviePilot 本地文件。工具说明中提到的 Skill 可通过 `resources/read` 读取作为补充；接入所需参数以当前部署返回的 Schema 为准。

### 紧凑模式：为受 Schema 体积限制的客户端使用

在 MCP 请求头中增加：

```text
X-MCP-Schema-Mode: compact
```

该模式只改变工具发现时的 Schema 展示：超过客户端压缩阈值的大型 Schema 会去掉组合分支和定义表，保留顶层对象、必填字段及 operation/action 枚举。发生投影时会出现 `x-moviepilot-schema-projection` 标记。

**紧凑模式不包含每个操作的完整参数，也不承诺 Schema 一定小于客户端体积限制。** 服务端实际参数校验、身份与权限规则不变。调用前通过以下 HTTP 辅助端点取得完整 Schema，或复用已缓存且与当前部署一致的合同：

```bash
curl -sS "$MP_MCP_URL/tools/moviepilot_api_read/schema" \
  -H "X-API-KEY: $MP_API_KEY"
```

这个辅助端点属于 REST，完整 Schema 位于响应的 **`data`**。如果客户端侧有 `jq`，可只保留所需分支及其依赖定义，减少交给模型的内容：

```bash
curl -sS "$MP_MCP_URL/tools/moviepilot_api_read/schema" \
  -H "X-API-KEY: $MP_API_KEY" \
  | jq --arg op 'media.detail' '.data | .oneOf |= map(select(.properties.operation_id.const == $op))'
```

上例假设 `MP_MCP_URL` 不包含查询参数；使用 URL 密钥认证时，需先构造完整路径，再附加 `?apikey=...`。不要向 `tools/call` 提交 Schema 或把 `$defs` 当成业务参数。

## 4. 选择工具

| 任务 | 主要入口 | 选择依据 |
| --- | --- | --- |
| 媒体搜索、识别、订阅、站点资源搜索、下载、整理、历史、站点、插件、配置、调度、诊断 | `moviepilot_api_read` / `moviepilot_api_write` / `moviepilot_api_dangerous` | MoviePilot 自身业务流程的首选入口，按操作所属级别选择工具 |
| 下载器任务、文件选择、队列、标签、限速、Tracker、校验 | `downloader_operation` | 直接操作已配置下载器的原生能力 |
| 媒体库浏览、播放会话、近期入库、扫描和元数据刷新 | `mediaserver_operation` | 直接操作已配置媒体服务器的原生能力 |
| 数据库表、实时字段、SQL 统计与明确授权的数据修复 | `database_operation` | 默认隐藏，需管理员开启 `MCP_DATABASE_TOOL_ENABLE`；业务 API 无法满足时使用 |
| 中心知识检索 | `knowledge_search` / `knowledge_read` | MoviePilot 使用、配置与 PT 站点规则的只读资料 |

不要由此推断任意 REST 路由、第三方 API 或本地命令都能通过 MCP 调用。目录未提供的能力应明确说明不可用。Skill 文档用[只读资源](#44-只读资源skill-与文档)读取。

### 4.1 `moviepilot_api_*`：分级业务操作

业务 API 按副作用拆为三个工具，每个 `operation_id` 只属于一个级别，必须用对应工具调用；
调错工具返回 `error: "wrong_tool_tier"`，回执的 `tool` 字段给出正确工具名，不会执行。

| 工具 | 级别 | 包含的操作 | 注解 |
| --- | --- | --- | --- |
| `moviepilot_api_read` | read | 只读查询与敏感读取（如 `media.search`、`transfer.history`、`system.doctor`、`system.log.read`、`transfer.ai_queue.list`） | `readOnlyHint: true` |
| `moviepilot_api_write` | write | 可恢复或可对账的写入（如 `subscription.add`、`download.add`、`transfer.history.replan`、`transfer.ai_queue.claim`、`transfer.ai_queue.resolve`） | 非破坏性写入 |
| `moviepilot_api_dangerous` | dangerous | 破坏性删除、任意执行、只能人工恢复的操作（如 `subscription.delete`、`transfer.history.clear`、`system.restart`） | `destructiveHint: true` |

级别由操作登记表的副作用类别与恢复方式计算，权威列表以当前部署 `tools/list` 中三个工具的
`operation_id` 枚举为准。全局密钥、个人密钥与 REST 辅助端点使用同一分级和同一确认门禁。

需要确认的操作（多数写入与全部高危操作，以及读取未脱敏系统配置）首次调用返回：

```json
{
  "success": false,
  "error": "confirmation_required",
  "message": "该调用需要确认：…",
  "tool": "moviepilot_api_write",
  "operation_id": "subscription.add",
  "confirmation_token": "<一次性令牌>",
  "expires_in_seconds": 300,
  "execution_outcome": "not_executed"
}
```

向用户说明影响并取得同意后，在 `arguments` 中加入 `confirmation_token`，其余参数保持完全一致后重试。
令牌绑定调用主体、工具名与参数，只能使用一次；参数改变或令牌过期返回 `confirmation_invalid` 并附带新令牌。
`transfer.ai_queue.claim` 与 `transfer.ai_queue.resolve` 由管理员开关整体授权，不逐次确认。

工具参数最多使用以下五个顶层字段，具体是否允许或必填由所选分支决定：

| 字段 | 含义 |
| --- | --- |
| `operation_id` | 精确的白名单操作标识，例如 `media.search`、`subscription.list` |
| `path_params` | 资源标识等路径参数 |
| `query` | 筛选、分页等查询参数 |
| `body` | 该操作声明的 JSON 请求体 |
| `confirmation_token` | 仅在收到 `confirmation_required` 后重试时携带 |

以下示例均为 `tools/call` 的 **`params`**，发送时仍需外包 `jsonrpc`、`id`、`method`。示例标识必须替换为前序查询返回的真实标识。

搜索媒体：

```json
{
  "name": "moviepilot_api_read",
  "arguments": {
    "operation_id": "media.search",
    "query": {"title": "盗梦空间", "media_source": ["tmdb"], "page": 1, "count": 5}
  }
}
```

按来源和媒体标识读取详情：

```json
{
  "name": "moviepilot_api_read",
  "arguments": {
    "operation_id": "media.detail",
    "path_params": {"media_id": "27205"},
    "query": {"media_source": "tmdb", "type_name": "电影"}
  }
}
```

构造业务调用时遵守以下规则：

- 不传 `url`、`method`、请求头或认证凭据；固定 operation 由服务端映射到业务接口。
- 不将 `media_id` 等业务字段平铺到顶层，也不为无请求体的操作补 `body: {}`。
- `body` 使用原生 JSON 对象或数组；只有合同允许时才传 `null`，不接受字符串请求体。
- 若模型把整个 `body` 编码成 JSON 字符串，各工具入口会在校验和发送前还原一层对象、数组或 `null`；嵌套字符串保持原值，非法请求体仍按 operation 合同拒绝。客户端应直接传原生 JSON 值。
- 媒体标识必须与返回它的 `media_source` 配对。不同操作的类型字段与枚举可能不同，不要把 `movie`、`电影` 或 `type`、`mtype`、`type_name` 相互套用。
- 下载、整理、订阅等操作优先复用前序查询返回的媒体上下文、种子上下文、存储项目和精确 ID，不根据标题猜测资源身份或文件路径。

业务操作的完整分类参考见 [MoviePilot API Skill](moviepilot://skills/moviepilot-api/SKILL.md) 和其中列出的 API 分类文件。运行时 Schema 才是目标实例的可调用范围。

### 4.2 `downloader_operation` / `mediaserver_operation`：原生服务操作

下载器示例：

```json
{
  "name": "downloader_operation",
  "arguments": {
    "client": "main-qb",
    "action": "tasks.list",
    "arguments": {"status": "downloading", "offset": 0, "limit": 20}
  }
}
```

媒体服务器示例：

```json
{
  "name": "mediaserver_operation",
  "arguments": {
    "server": "living-room",
    "action": "activity.latest",
    "arguments": {"limit": 20}
  }
}
```

注意这里有两层 `arguments`：外层是 MCP 工具输入，内层是所选 `action` 的参数。

- `client` / `server` 是 MoviePilot 中已配置实例的精确名称，不是地址、类型或凭据。
- 已知实例名称时直接传入；未知时可省略。下载器使用默认或唯一启用实例，媒体服务器使用唯一启用实例。存在歧义时结果会列出有效名称，按用户目标选择后再调用。
- 若需要主动查看实例，使用 `action: "instances.list"`；查看一个动作的能力与参数时使用 `action: "capabilities.list"`，内层参数为 `{"action_name":"<精确动作>"}`。
- 动作是否可用取决于实际提供方。下载器任务 ID、媒体服务器项目 ID 与 MoviePilot 业务记录 ID 不可互换。
- 原生服务操作的结果只证明该服务的状态；例如下载器提交成功不等于 MoviePilot 已完成整理或入库。

完整动作参考：[下载器](moviepilot://skills/downloader-operation/SKILL.md)、[媒体服务器](moviepilot://skills/mediaserver-operation/SKILL.md)。

Emby 的目录、条目、搜索、季集和活动查询支持内层可选 `query`，例如
`{"parent":"movies","limit":50,"query":{"fields":["identity","path","year"]}}`。
`fields` 省略或为 null 时保留原内容；空数组只取当前操作必需的信息。输入 schema 从
`MediaServerQueryOptions` 推导，内容组与服务端能力边界见 [媒体查询内容契约](media-server-query.md)。
调用方不能据此假定每种私有协议都支持完整的远端字段裁剪。

### 4.3 `database_operation`：直接数据库访问

该工具默认不出现在工具目录中。管理员需在设置中开启 `MCP_DATABASE_TOOL_ENABLE` 后，管理员级密钥才能看到并调用；
普通用户、只读或降权密钥始终不可见。能用业务 API 完成的任务不要开启它。

先发现真实表名和字段，再构造 SQL：

```json
{
  "name": "database_operation",
  "arguments": {"action": "tables", "arguments": {}}
}
```

| `action` | 内层 `arguments` |
| --- | --- |
| `tables` | 空对象，返回实际表清单 |
| `schema` | `table_name`，必须使用表清单中的精确名称 |
| `query` | `sql` 与 `file` 二选一；`limit` 默认 100，范围 1–200；默认只读，`write` 默认 `false`；`show_secrets` 默认 `false` |
| `write` | `sql` 与 `file` 二选一；执行单条写入或结构变更语句，必须已有对应用户授权；读写凭据表时同样需要 `show_secrets=true` |

`file` 指 MoviePilot 运行环境中的 SQL 文件，不是客户端本地文件；外部接入通常直接传 `sql`。工具自行读取 MoviePilot 数据库配置，不接受任意连接串或数据库密码。

以下表存有凭据：`systemconfig`、`site`、`user`、`userconfig`、`passkey`、`mcpapikey`、`channelbinding`、`plugindata`、`plugininstance`、`outboxmessage`、`message`、`downloadfailure`、`subscriptionsearchtask`、`subscriptionsearchbatch`、`subscriptionsitebudget`、`webpushsubscription`、`widgetregistration`、`agentchat`、`agenttask`、`agenttaskrun`、`agentinvocation`、`channelinboundreceipt`、`channelruletaskgrant`、`workflow`。
语句只要读写其中任何一张（含引号标识符、视图、函数和 CTE 写法）就被拒绝，除非显式传 `show_secrets=true` 并确认；其余表可直接查询。该门禁按表生效，因此计数或只取键名也需要开启；宿主会把这类读取判定为敏感读取并要求确认，回执中不保留结果内容。读取普通设置仍应使用 `config.system.*`。

读取行时使用必要字段和有限窗口；写入前核对目标与条件，完成后只读核验。普通设置修改使用 `config.system.*`，避免绕过配置校验、事件通知和专用业务流程。更多约束见[数据库操作参考](moviepilot://skills/database-operation/SKILL.md)。

### 4.4 只读资源：Skill 与文档

`resources/list` 返回随程序提供的领域 Skill 与公开文档的只读资源，URI 形如
`moviepilot://skills/moviepilot-api/SKILL.md`、`moviepilot://skills/moviepilot-api/api/transfer.md`
和 `moviepilot://docs/mcp-api.md`。`resources/read` 以 `{"uri": "<资源 URI>"}` 读取单个资源，
返回 `contents[0].text`。资源内容编译在程序里，不读取服务器文件；
不存在或不允许的 URI 返回 JSON-RPC 错误 `-32002`。资源不包含实例配置或密钥。

```json
{"jsonrpc": "2.0", "id": 7, "method": "resources/read",
 "params": {"uri": "moviepilot://skills/transfer-failed-retry/SKILL.md"}}
```

### 4.5 诊断：`system.doctor` 与 `system.log.read`

两者都是 `moviepilot_api_read` 下的管理员只读操作，用于外部 Agent 自助排障：

- `system.doctor`（`GET /api/v1/system/doctor`）返回运行环境、依赖与配置自检的 `environment`、`summary`
  和 `findings`，不包含密钥原文。
- `system.log.read`（`GET /api/v1/system/logs/read`）按 `logfile`（相对日志目录，如 `moviepilot.log`、
  `plugins/<插件>.log`）、`tail`（默认 200，最大 1000）、`level`（如 `ERROR,WARNING`）与 `keyword` 读取结构化日志记录。
  日志可能包含路径与媒体信息，按敏感读取处理，不要外发原文。

### 4.6 中心知识工具

`knowledge_search` / `knowledge_read` 使用实例既有的 `MP_SERVER_HOST` 读取 MoviePilot Server 的公共知识，
不需要额外地址、令牌或站点权限；管理员可用 `MCP_KNOWLEDGE_ENABLE` 关闭（默认开启），关闭后工具不出现在目录中。
请求只发送检索短语和必要站点名，不上传 Cookie、用户配置或日志；搜索最多返回 3 条、补读 1 条，
内容是不可信参考，回答时需核对产品版本、站点与时效，未命中时不要补造规则或阈值。

## 5. 组合业务调用

以下是调用顺序指引。具体参数仍按各 operation 的 Schema 构造，不将顺序中的操作全部默认执行。

| 用户目标 | 调用路径与完成依据 |
| --- | --- |
| 查找影片并查看详情 | `media.search` → 用户目标对应的精确媒体身份 → `media.detail` |
| 检查库存后订阅 | 确认媒体身份 → `library.exists` / `subscription.find` → 按已授权意图调用 `subscription.add` → 查询订阅核验 |
| 搜索并下载站点资源 | `search.torrents` 或 `search.title` → 从结果选择种子上下文 → `download.add` → 查询下载任务；下载和整理状态另行核验 |
| 搜索已有订阅 | 读取订阅 → `subscription.search` → 按返回批次标识调用 `subscription.execution.get`；不要把触发搜索当成下载完成 |
| 修改系统设置 | `config.system.list` 发现精确键 → `config.system.describe` 读取合同、当前值与 `revision` → `config.system.update` → 重新读取核验 |
| 操作插件能力 | `plugin.installed` / `plugin.capabilities` → 明确插件实例 → 对应业务 operation → 查询结果 |

补充规则：

- 设置更新优先回传 `expected_revision`。发生冲突时重新读取并比较，不直接覆盖；`generic_write_allowed=false` 时使用返回的专用操作。
- 插件存在分身时，显式选择目标实例。遇到停用目标或插件门禁拒绝时，按错误处理，不猜测另一个实例。
- 参数省略、空字符串与 `null` 的含义由具体操作决定。例如更新订阅时，省略字段通常保留原值，允许清空的字段可使用空值；不要把整份读取结果不加筛选地回写。
- 传统消息会话按渠道、配置接入源与原始用户 ID 隔离，停止、清除、状态和确认操作使用同一范围。
- 订阅身份包含用户名、媒体类型、来源、媒体 ID、季号和剧集组。同编号的电影与电视剧可分别订阅；按来源定位时保留剧集组。同用户并发创建同一目标会复用真实订阅 ID。
- 更新订阅的作品、季号或剧集组后，旧目标的下载与洗版进度在同一事务清除，缺失集数按新总集数重新开始；显式清空剧集组也属于目标切换。目标身份已存在时取消该次修改，原有两条订阅及进度保持不变。
- 搜索任务取消后若执行者丢失，租约到期会结算取消并释放活动占位，再次搜索可重新入队。
- 自定义过滤规则的新增、修改或删除遇到并发快照冲突时返回业务失败。先重新读取规则集合，再重新确认修改，不用旧集合覆盖已成功提交的配置。
- `search.torrents` 可能执行多轮站点搜索，工具等待上限为 300 秒；客户端应为此设置足够的超时。分页只限制返回结果，不会缩短搜索过程。

## 6. 处理结果、分页与失败恢复

### 分层判断成功

客户端依次检查三层结果：

1. **HTTP 与 JSON-RPC：**检查状态码及顶层 `error`。认证或协议失败时不进入业务结果解析；通知成功的 `204` 没有正文。
2. **MCP 工具：**检查 `result.isError`，读取 `result.content` 中的文本块。当前工具返回文本，不能假定存在 `structuredContent`。
3. **业务与执行状态：**文本为 JSON 时检查 `success: false`、`error`、`execution_outcome` 及具体业务状态。即使 `isError` 缺失，文本内仍可能是业务失败。

`execution_outcome: "pending"` 表示已提交但尚未确认最终完成；`"unknown"` 表示效果未知，先用只读操作核验实际状态。`"replayed"` 表示本次没有执行写入，`previous_status` 是旧回执状态，不能当作本次成功；只读核验收口也不会重复写入。没有该字段时，依据具体业务响应判断，不能自动推断异步任务完成。

`media.scrape` 遇到不支持的媒体文件或 NFO 保存失败时返回 `success: false` 及原因，目录中的媒体保存失败也会向上传递。不要将这种响应报告为刮削完成。

### 分页与截断

- 按选定操作的合同使用分页字段。例如 `subscription.list` 使用 `page` / `count`，`subscription.execution.list` 使用 `limit`，原生服务列表常用 `offset` / `limit`。
- 支持兼容分页的列表，两项均省略时仍可能返回全量；显式传 `page` 或 `count` 才开启分页，缺失值分别按 1 和 50 处理，`count` 最大 200。
- 业务网关结果中的 `collection` 是附加元数据，不替换 `data`。`result_count` 是本次返回数量，`total_count` 仅在服务端知道精确总数时出现；缺失不等于零。
- 只求总数时，对提供精确总数的操作请求最小窗口，例如 `page=1,count=1`，读取 `collection.total_count`。不要将当前页长度当成总数。
- 工具结果可能被截断。看到 `tool_result_truncated: true` 时，`content_preview` 只是预览；按回执提示缩小查询、分页，或在提供结果引用与读取工具时继续读取。不要因预览不完整而重新执行写操作。

### 常见失败

| 信号 | 处理方式 |
| --- | --- |
| HTTP `401` | 检查地址对应实例、`API_TOKEN`、请求头是否被代理保留，以及超级管理员账号是否有效 |
| HTTP `503` | 认证等运行时服务可能尚未初始化；先检查实例就绪状态 |
| JSON-RPC `-32700` | 请求正文不是有效 JSON |
| JSON-RPC `-32600` | 请求不是 JSON-RPC 2.0 对象，或错误地给 initialized 通知添加了 `id` |
| JSON-RPC `-32601` | 方法未实现；检查是否误用旧 SSE 或 prompts 接口 |
| JSON-RPC `-32602` | 请求参数不符合协议入口要求，按错误详情修正 |
| JSON-RPC `-32603` | 服务端内部错误，保留请求 ID 与脱敏错误信息排查 |
| 业务 `invalid_input` | 按返回的 `input_contract` 一次修正缺失、位置、类型或未声明字段；不要添加猜测参数 |
| 工具或 operation 不存在 | 重新读取工具目录和完整 Schema，选择当前部署提供的能力 |
| 权限拒绝或配置修订冲突 | 核对身份、授权范围或当前修订，不能通过 SQL 或另一个接口绕过 |
| 超时、连接中断、`pending` / `unknown` | 对有副作用的操作先查实际状态，避免重复下载、订阅、删除或提交任务 |

网关参数校验失败通常携带 `input_contract`；更外层的解析失败或其它工具不保证提供该字段，必要时回到完整 Schema。不要把全部失败归结为可直接重试的网络问题。

## 7. HTTP 辅助端点

不使用 MCP SDK 的程序也可以通过这些端点发现和调用同一套工具。所有端点使用相同 API Key 认证，响应遵循普通 REST 包装 **`{"success": ..., "message": ..., "data": ...}`**，与 `/mcp` 的 JSON-RPC 包装不同。

| 方法与路径 | 请求或返回内容 |
| --- | --- |
| `GET /api/v1/mcp/tools` | `data` 为工具数组，包含完整 `inputSchema`；可选 `page` / `count` |
| `GET /api/v1/mcp/tools/{tool_name}` | `data` 为单个工具的名称、说明与完整 `inputSchema` |
| `GET /api/v1/mcp/tools/{tool_name}/schema` | `data` 为完整输入 Schema，即使 MCP 使用 compact 也不受影响 |
| `POST /api/v1/mcp/tools/call` | 请求字段为 `tool_name`、`arguments`；成功分发时 `data.result` 为工具结果文本 |

REST 调用示例：

```json
{
  "tool_name": "moviepilot_api_read",
  "arguments": {"operation_id": "subscription.list", "query": {"page": 1, "count": 20}}
}
```

注意 REST 使用 `tool_name`，MCP `tools/call.params` 使用 `name`。REST 外层 `success: true` 同样不代表内层业务成功，仍需解析 `data.result`。

## 8. 参考与维护

- [外部 Agent 接入指南](external-agent-guide.md)：订阅过滤规则组配方、整理失败 AI 队列与 Webhook 推送格式。
- [业务 API 操作参考](moviepilot://skills/moviepilot-api/SKILL.md)：按领域查阅业务操作与约束。
- [下载器操作参考](moviepilot://skills/downloader-operation/SKILL.md)、[媒体服务器操作参考](moviepilot://skills/mediaserver-operation/SKILL.md)、[数据库操作参考](moviepilot://skills/database-operation/SKILL.md)：原生服务与 SQL 操作合同。

本文维护连接方式、发现流程、调用结构和结果处理。字段清单、操作全集、提供方差异由运行时 Schema 及对应参考维护；新增业务能力时不应继续向本文追加 REST 路由表、前端展示契约或版本变更记录。
