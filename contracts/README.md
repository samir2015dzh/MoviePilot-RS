# 契约基准（工单 #22，Rust 重写 P0）

Rust 版的验收基准：接口、识别与过滤结果、数据库结构都要和现有 Python 后端一致。
这里的文件全部由 Python 仓（`samir2015dzh/MoviePilot`，分支 v3）导出，**不要手改**：`config/` 由本仓
`scripts/export_config_contract.py`、`log/` 与 `http/` 由本仓 `scripts/export_log_http_contract.py`、`auth/` 由本仓
`scripts/export_auth_contract.py`、`events/`、`scheduler/`、`outbox/` 与 `fsworker/` 由本仓
`scripts/export_runtime_contract.py`、`api/` 由本仓 `scripts/export_api_contract.py`、`sort/` 由本仓
`scripts/export_sort_contract.py`、`tmdb/` 与 `fanart/` 由本仓 `scripts/export_media_contract.py`、`qbittorrent/` 由本仓
`scripts/export_qbittorrent_contract.py`、`notify/` 由本仓 `scripts/export_notify_contract.py`、`emby/` 由本仓
`scripts/export_emby_contract.py`、`douban/` 由本仓 `scripts/export_douban_contract.py`、`zhconv/` 由本仓
`scripts/export_zhconv_contract.py`、`recognition/` 由本仓 `scripts/export_recognition_contract.py`、`storage/` 由本仓
`scripts/export_storage_contract.py`、`naming/` 由本仓 `scripts/export_naming_contract.py`、`classification/` 由本仓
`scripts/export_classification_contract.py`、`scraping/` 由本仓 `scripts/export_scraping_contract.py`、`history/` 由本仓
`scripts/export_history_contract.py`、`transfer/` 由本仓 `scripts/export_transfer_planning_contract.py`、`transfer_execution/` 由本仓 `scripts/export_transfer_execution_contract.py`、`monitor/` 由本仓 `scripts/export_monitor_contract.py`、`transfer_followup/` 由本仓 `scripts/export_transfer_followup_contract.py`、`transfer_workflow/` 由本仓 `scripts/export_transfer_workflow_contract.py`、`transfer_scrape/` 由本仓 `scripts/export_transfer_scrape_contract.py`、`transfer_api/` 由本仓 `scripts/export_transfer_api_contract.py`、`torrent/` 由本仓 `scripts/export_torrent_contract.py`、`download_records/` 由本仓 `scripts/export_download_records_contract.py`、`download_tasks/` 由本仓 `scripts/export_download_tasks_contract.py`、`download_submit/` 由本仓 `scripts/export_download_submit_contract.py`、`download_add/` 由本仓 `scripts/export_download_add_contract.py`、`download_pending/` 由本仓 `scripts/export_download_pending_contract.py`、`download_batch/` 由本仓 `scripts/export_download_batch_contract.py`、`download_transfer/` 由本仓 `scripts/export_download_transfer_contract.py`、`site/` 由本仓 `scripts/export_site_contract.py`、`indexer_spider/` 由本仓 `scripts/export_indexer_spider_contract.py`、`sitebridge/` 由本仓 `scripts/export_sitebridge_contract.py`、`site_resource/` 由本仓 `scripts/export_site_resource_contract.py`、`site_access/` 由本仓 `scripts/export_site_access_contract.py`、`site_api/` 由本仓 `scripts/export_site_api_contract.py`、`cookiecloud/` 由本仓 `scripts/export_cookiecloud_contract.py`、`lxml/` 由本仓 `scripts/export_lxml_contract.py`、`site_userdata/` 由本仓 `scripts/export_site_userdata_contract.py`、`site_data/` 由本仓 `scripts/export_site_data_contract.py`、`flaresolverr/` 由本仓 `scripts/export_flaresolverr_contract.py`、`rss/` 由本仓 `scripts/export_rss_contract.py`、`mediaserver/` 由本仓 `scripts/export_mediaserver_contract.py`、`subscribe/` 由本仓 `scripts/export_subscribe_contract.py`、`subscribe_create/` 由本仓 `scripts/export_subscribe_create_contract.py`、`subscribe_execution/` 由本仓 `scripts/export_subscribe_execution_contract.py`、`subscribe_completion/` 由本仓 `scripts/export_subscribe_completion_contract.py`、`subscribe_activity/` 由本仓 `scripts/export_subscribe_activity_contract.py`、`search/` 由本仓 `scripts/export_search_contract.py`、`image/` 由本仓 `scripts/export_image_contract.py`、`maintenance/` 由本仓 `scripts/export_maintenance_contract.py`、`diagnosis/` 由本仓 `scripts/export_diagnosis_contract.py`、`precheck/` 由本仓 `scripts/export_precheck_contract.py`、`api_docs/` 由本仓 `scripts/export_api_docs_contract.py`、`system_ops/` 由本仓 `scripts/export_system_ops_contract.py`、`search_api/` 由本仓 `scripts/export_search_api_contract.py` 在 Python 仓环境中运行生成，
其余由 Python 仓的 `scripts/rewrite/` 生成。
Python 侧行为有意变化时重新导出并在 PR 里说明差异。同一目录内的 JSON 必须来自同一提交（`scripts/check_contracts.py` 校验）。

| 目录 | 内容 | 生成脚本 | 来源提交 |
|---|---|---|---|
| `openapi/openapi.json` | 完整 OpenAPI（297 个路径；`include_in_schema=False` 的 6 个操作带 `x-moviepilot-hidden-from-schema`） | `openapi_snapshot.py` | c67684a |
| `openapi/routes.json` | 354 个操作的路由清单：响应类型（sse/binary/stream/html/empty/text/json）、统一信封、认证方式、分页头 | `openapi_snapshot.py` | c67684a |
| `corpus/recognition/` | 标题与路径（81）、制作组（194）、测试调用录制（478）、识别词（88）；每条含夹具期望与 Python 回退、生产两个后端的实际结果 | `recognition_corpus.py` | c67684a |
| `corpus/filter/` | 规则解析（89）、规则矩阵（204）、规则组优先级（23）、附加过滤（19 + 20） | `filter_corpus.py` | c67684a |
| `schema/baseline.sql` | 官方版 v3.3.7–v3.3.9 的规范化结构（PostgreSQL 16），作为 sqlx `0001_baseline` | 正式库的结构转储（工单 #120，见下） | 官方 v3.3.9 |
| `schema/baseline.revision` | 基线对应的 Alembic revision（`f3a7c1d9e2b4`） | 同上 | 官方 v3.3.9 |
| `config/fields.json` | `Settings` 字段全集（174 个）：名称、顺序、类型、默认值、`ge`/`le`、`SettingPolicy`、说明；派生属性与方法清单 | 本仓 `export_config_contract.py` | 4a7a361 |
| `config/load_cases.json` | 58 个加载场景：来源优先级、类型转换与回写、secrets 目录、python-dotenv 语法、`DB_TYPE` 检查、`update_setting(s)`；记录字段值（相对默认场景的差异）、受保护字段、`app.env` 结果与权限、新建目录 | 同上 | 4a7a361 |
| `config/units.json` | `generic_type_converter`（87）、pydantic 宽松校验（95）、`dotenv_values`（20）、`set_key`/`unset_key`（14）、`str`/`repr`/`json.dumps`（29）、派生属性（26 组） | 同上 | 4a7a361 |
| `log/cases.json` | 9 个日志场景（默认等级、`DEBUG`、`LOG_LEVEL`、消息形态与脱敏、插件路由、插件实例等级覆盖、订阅作用域日志、作用域 DEBUG 限额、自定义格式）：固定时钟（`Asia/Shanghai`）下文件与控制台输出的原始字节；全局/插件等级解析、等级名、作用域常量与默认格式 | 本仓 `export_log_http_contract.py` | 4a7a361 |
| `log/rotation.json` | 7 个按大小滚动场景（小阈值的 `RotatingFileHandler` + 文件格式）：目录内每个文件的内容 | 同上 | 4a7a361 |
| `http/units.json` | `cookie_parse`（10）、代理转换（11）、默认请求头（6）、重试方法与 HTTP/2 熔断冷却、连接池参数、关联 ID 头、XML 声明编码（8）、HTML 解码（16）、XML 解码（10） | 同上 | 4a7a361 |
| `auth/tokens.json`、`passwords.json`、`otp.json`、`throttle.json` | JWT 签发（9，冻结时钟下逐字节）与校验（40）；bcrypt 哈希（8）与校验（56，含超长密码截断）；TOTP 验证码、校验、绑定 URI、URI 解析；登录限流序列（29）与容量 | 本仓 `export_auth_contract.py` | 4a7a361 |
| `auth/passkey.json` | 依赖方推导（10）、注册/认证选项（4）、注册校验（34）、认证校验（21，含签名计数）、凭证 ID 标准化（11）；断言由脚本内固定私钥的模拟认证器生成 | 同上 | 4a7a361 |
| `auth/mcpkey.json`、`web.json` | 个人 MCP 密钥格式、归属、权限收敛、限流与来源校验；资源 Cookie、登录响应权限投影、网页权限判断、`Authorization` 切分 | 同上 | 4a7a361 |
| `events/events.json` | `EventType`（29）与 `ChainEventType`（17）的成员、取值与中文名称；46 个事件契约（载荷模型名、分发模式、可见范围、交付保证、错误策略、顺序、快照模式、敏感字段）；持久事件主题与必需 Outbox 主题；47 个载荷模型的顶层字段与必填字段；`normalize_event_type` 与快照元数据样例 | 本仓 `export_runtime_contract.py` | 4a7a361 |
| `scheduler/triggers.json` | `APScheduler` 3.11 cron（13 条 crontab，各按 `ZoneInfo` 与 pytz 计算，含纽约、伦敦夏令时切换；6 条关键字参数）、非法表达式错误文本（10）、interval（3）、date（3）的触发时间与 `str()`；`TimerUtils` 规范化（19）、下次执行（4）、时间差（17）；`str(timedelta)`（12）；pytz `localize`；仪表盘 `ScheduleInfo`/`ScheduleProgress` 默认值 | 同上 | 4a7a361 |
| `outbox/store.json` | 在一次性 PostgreSQL 库上用真实 `SQLAlchemy` 适配器执行 40 步操作（暂存、重复键、认领、续租、完成、退避、死信、逐处理器展开与凭证失效、副作用投递）：每步结果、4 次中间快照与最终表行原文；时钟固定 | 同上 | 4a7a361 |
| `outbox/units.json` | webhook 签名（3）与请求体/请求头（6）、`utc_now_text`（4）、出站意图、逐处理器展开意图（2，真实 `_stage_event_handlers`）、退避与死信（attempt 0–19）、`last_error` 截断、`json.dumps` 默认与紧凑排序格式（25）、常量 | 同上 | 4a7a361 |
| `fsworker/protocol.json` | 在临时目录树（21 项：文件、非 UTF-8 文件名、符号链接、循环链接）上运行真实 `fsworker.py`：101 段输入（含错误 JSON、类型错误、代理项、空字符、超长整数、深层嵌套、BOM）与 102 行规范化输出、执行后的根目录 | 同上 | 4a7a361 |
| `api/static.json` | 只读接口用到的 Python 静态数据：版本号；设置合同（210 项定义、`value_schema`、分组、分组与键别名）；敏感键判断与脱敏/摘要/`revision` 样例；pydantic 与 `repr` 浮点格式；模块目录（启用方式、选择器、可否开关）；内置媒体来源；存储目录与旧版存储 ID；默认分类策略；规则语法与规则组用途默认值；系统配置键与公开键 | 本仓 `export_api_contract.py` | 4a7a361 |
| `sort/cases.json` | 资源排序与种子纯规则：`TorrentHelper.sort_torrents` 与 `sort_group_torrents`（7 组）、`TorrentInfo.get_free_string`（19 组）、`TorrentInfo.pub_minutes`（11 组，固定时钟）、`TorrentHelper.match_season_episodes`（13 组） | 本仓 `export_sort_contract.py` | 4a7a361 |
| `zhconv/cases.json` | 简繁转换：`app.foundation.text.convert(text, "zh-hans")`（经 `moviepilot_rust.zhconv_fast` 调用 `zhconv` 0.4.1）对 132 条固定样例的结果，含繁体片名、港台用词、日文汉字、MediaWiki `-{…}-` 转换语法、标点与空串；`mp-media` 的 `ZhconvConverter` 逐条对拍 | 本仓 `export_zhconv_contract.py` | 4a7a361 |
| `tmdb/scenarios.json` | 92 个 TMDB 场景：真实 `TmdbApi` 与 `themoviedb` 模块经本地 MITM 代理回放素材，记录每个请求（CONNECT 目标、路径、查询、请求头、命中的路由/响应，含被断开的连接）与每次调用的结果或异常；覆盖各端点、缓存（键、TTL、空结果短缓存、业务失败不缓存）、限流、连接重试、错误消息与匹配计划的每个分支（年份/季年份/别名/多类型/IMDb/TVDB/软年份） | 本仓 `export_media_contract.py` | 4a7a361 |
| `tmdb/units.json` | 搜索名称准备（9）、名称比较（12）、图片语言（6）、IMDb 标识规整（8）、年份范围（4）、匹配计划（6）、模块匹配计划（5）、非 JSON 响应消息（7）、JSON 校验消息（8）、Python 实际发生的繁简转换调用表（13）、常量 | 同上 | 4a7a361 |
| `fanart/scenarios.json` | 16 个 Fanart 场景：电影/剧集（tmdb/tvdb 标识回退）、语言偏好与点赞排序、4K 背景开关、季图、缓存键随 API Key 变化、错误状态与非 JSON 缓存为空、停用、连接失败 | 同上 | 4a7a361 |
| `douban/scenarios.json` | 49 个豆瓣场景（155 次调用、148 个请求，含 5 个被断开的连接）：真实 `DoubanApi` 与 `DoubanModule` 经本地 MITM 代理回放素材，固定 `_ts`（加载日 20261209、调用日 20261210）与轮换的 User-Agent；记录每个请求（CONNECT 目标、路径、查询、请求头、表单体、命中的路由/响应）、每次调用的结果或异常、重试等待秒数；覆盖签名与查询参数顺序、缓存键（含 `_ts`）与清空、响应判定（非 200/业务码/非对象）、无效 JSON 抛出、连接失败、`match_doubaninfo` 的每个分支（IMDb 优先与回退、类型/季/年份、未知类型、畸形条目、限流吞掉与抛出、解码错误重试）、`douban_info`（类型顺序、演职员合并、IP 限流、缓存内原地修改）、搜索与人物来源准入、演职员/推荐/人物投影、补图、`test`、`recognize_media`（来源门槛、名称候选、类型回写） | 本仓 `export_douban_contract.py` | 4a7a361 |
| `douban/units.json` | 签名（7）、GET/POST 参数准备（5 + 3）、响应判定（20）、详情分类（7）、详情类型顺序（5）、搜索计划（14）、搜索名称（8）、IMDb 结果规整（12）、搜索结果匹配（21）、搜索媒体过滤（10）、人物搜索投影（4）、演职员投影（6）、推荐（8）、演职员合并（4）、剧照（8）、识别计划（13）、`json.loads` 错误消息（53，含非 UTF-8 正文）、Python 实际发生的繁简转换调用表（9）、常量（路径表、UA 池、应用标识的 SHA-256、缓存与限流参数） | 同上 | 4a7a361 |
| `recognition/scenarios.json` | 33 个识别链场景（76 次调用、276 个请求，含 2 个被断开的连接）：真实 `ChainBase`/`MediaChain` 识别链、`TheMovieDbModule`、`DoubanModule`、`MoviePilotServerHelper` 共享识别经本地 MITM 代理回放素材（TMDB、豆瓣、模拟的共享服务 `mp-server.example`/`share.example`）；记录每个请求（含共享请求的 `X-MoviePilot-User-Uid` 与请求体）、每次调用的 `MediaInfo.to_dict()` 与调用后的元数据状态、模块异常（调度器隔离）、插件事件、共享命中计数与结束时的 TMDB 识别缓存；覆盖 TMDB/豆瓣来源、指定 tmdbid/doubanid、剧集组、负缓存、`MediaChain` 回退与插件辅助、路径识别、识别词、缓存命中、共享查询命中/未命中后上报/失败/停用/自定义地址、上报去重与退避 | 本仓 `export_recognition_contract.py` | 4a7a361 |
| `storage/local.json` | 24 个本地存储场景（123 步，`fsworker` 代理与直接访问两种模式各录一遍）：真实 `LocalStorage` 在临时目录树（含非 UTF-8 文件名、符号链接、悬空链接、不同权限位的文件）上的列目录、取项、建目录、删除、改名、下载、上传、复制（临时文件、陈旧临时文件清理、取消、超长文件名与 `ENAMETOOLONG` 回退）、移动（含跨设备回退）、硬链接、软链接、写时复制与快照；每步的结果或异常与执行后的目录树；随机标识、时钟、文件名上限与写时复制实现由脚本注入 | 本仓 `export_storage_contract.py` | 4a7a361 |
| `storage/units.json` | 整理方式与常量、临时文件命名（18）、存储 URI（24）、存储实例配置的规范化/保存/重置与校验错误（27）、存储快照与载荷（5 + 14）、子项名安全检查（12）、自然排序、关键字过滤（20）、整理进度文本、快照比对算法（16）、`mimetypes` 内置表与样例、文件下载响应头（5） | 同上 | 4a7a361 |
| `storage/api.json` | `/api/v1/storage` 7 个场景（112 个请求）：存储选项与实例保存、统一管理入口（保存/重置配置、整理方式、容量）、文件浏览（超级用户、管理用户、Agent）、建目录/删除/改名（含递归改名）、下载与图片；记录状态码、关键响应头、响应体、执行后的 `Storages` 与目录树 | 同上 | 4a7a361 |
| `naming/context.json` | 29 个命名上下文用例（8 个模板）：`TransHandler.get_naming_dict`/`build_rename_context` 的变量字典（原始对象写成类型标记）、按变量渲染的结果与 Python `MetaInfo` 快照；覆盖电影、剧集（含集信息缺失或为空）、动漫、特别季、多集、分段/CD、蓝光原盘、缺字段、非法字符、来源 ID、路径元数据、非法分类路径与额外参数 | 本仓 `export_naming_contract.py` | 4a7a361 |
| `naming/render.json` | 84 个 jinja2 模板在 5 个上下文下的渲染结果或异常（类型与文案）；`get_rename_path` 17 例（含 `TransferRenameBuild`/`TransferRename` 事件的载荷与插件改写）、`ensure_path_within_root` 11 例 | 同上 | 4a7a361 |
| `naming/directory.json` | `DirectoryHelper` 目录规则：11 个整理目录、分类解析 26 + 13 例、媒体类型 11、`get_media_root_path` 14、媒体库/下载路径 276 + 120、目录分类 143、整理目标路径 48、`get_dir` 22、按保存路径/任务路径匹配 15 + 9 与各类目录列表 | 同上 | 4a7a361 |
| `naming/target.json` | 28 个整理目标用例（文件/目录、蓝光目录、特典、字幕/音轨、格式规范化，记录目标路径、跳过原因与解析后的季集）、字幕改名 350 例、光盘目录名 10 例 | 同上 | 4a7a361 |
| `naming/api.json` | `GET /transfer/name`、`/transfer/name/preview` 6 个场景与递归改名 `POST /storage/rename` 4 个场景（共 34 个请求）：识别链换成按名称查表的桩，记录状态码、响应体、桩的调用顺序与参数，改名场景另记录执行后的目录树 | 同上 | 4a7a361 |
| `classification/vocabulary.json` | 分类词表与字段目录：TMDB 类型键（22 + 3 个组合键）与别名（70）、国家/地区代码别名（61）与选项（249）、值类型与运算符、内置来源与来源字段支持、12 个标准字段、限制值、内置默认策略 | 本仓 `export_classification_contract.py` | 4a7a361 |
| `classification/domain.json` | 结构校验 46 例（策略、事实、状态包、发布/回滚/校验/预览/影响请求的 pydantic 规范化结果或 `errors()`）、领域校验 12 例（字段、分类、规则、兜底、别名、重叠警告）、求值 64 例（运算符、扩展字段、旧版兼容字段与内置默认策略，各带/不带追踪）、事实构造 8 例 | 同上 | 4a7a361 |
| `classification/legacy.json` | 旧版 `category.yaml` 迁移 17 例（官方默认、空文件、语法错误、未知键、类型/国家/年份/时长、非法名称、兜底元数据、标量类型；记录迁移策略、扩展字段、诊断与只读快照）、旧算法解析 11 例、扩展事实 2 例、移除来源的兜底清理 4 例、旧格式投影 3 例 | 同上 | 4a7a361 |
| `classification/execution.json` | 分类收口 22 例（TMDB/豆瓣、补充与离线、人工/订阅覆盖、降级保护、身份不完整、无效策略兼容回退）与事实补充 8 例（多 provider 顺序、响应拒绝、仅主来源模式、超时、缓存命中、TMDB 主来源跳过）；provider 是脚本替身，记录调用、结果与告警 | 同上 | 4a7a361 |
| `classification/chain.json` | 6 个识别链场景（15 次调用）：在 `recognition/` 同一套 mock 代理与识别链上注入真实分类执行服务（TMDB 补充 provider + 进程内缓存），记录请求、识别结果中的 `classification` 快照、事实补充结果、收口结果与告警 | 同上 | 4a7a361 |
| `classification/api.json` | `/api/v1/media/classification/*` 与 `/media/category*` 12 个场景（78 个请求）：全新安装、发布冲突/校验失败/历史/回滚、请求体错误、目录引用阻止发布、预览、影响分析（样本与近期下载/整理历史）、损坏的状态包、旧配置迁移失败与恢复；记录状态码、`x-classification-current-revision` 头、响应体、重新识别调用与执行后的策略状态 | 同上 | 4a7a361 |
| `scraping/nfo.json` | NFO 原文：TMDB 电影/剧集/季/单集文档 22 例（转义、CDATA、评分与标识形态、`]]>` 报错）、TMDB 刮削器分派 12 例（季/集/剧集组查询与客户端语言，替身客户端记录调用）、豆瓣 7 例、`MediaScraperHelper` 8 例 | 本仓 `export_scraping_contract.py` | 4a7a361 |
| `scraping/images.json` | 图片清单与补图：TMDB `get_metadata_img` 22 例（主图回填、季海报、单集截图、剧集组、原语言图片）、季海报命名 8、TMDB 图片择优 12、`_process_tmdb_images` 8、TMDB/豆瓣 `obtain_images` 13、豆瓣 5 与通用刮削器 5 | 同上 | 4a7a361 |
| `scraping/layout.json` | `ScrapingChain` 纯规则：图片后缀与文件名规范化（18 + 18）、图片类型 140、季图片过滤 112、同类图片词干 12、保存目标 41（替身存储记录父目录查询）、别名 11、`ScrapingConfig` 13 与 `ScrapingOption` 12、`_should_scrape` 12、同类图片存在性 16 与常量 | 同上 | 4a7a361 |
| `scraping/artwork.json` | `normalize_artwork` 27 例：JPEG、PNG（调色板/灰度/截断/CRC 错误）、WebP（无损/有损/透明，转 PNG 记录模式、尺寸与像素摘要）、GIF/BMP/TIFF、SVG 变体（声明、注释、命名空间、DTD/实体、畸形）、文本与空数据 | 同上 | 4a7a361 |
| `scraping/batch.json` | `ScrapeBatchMixin` 批次聚合 7 例：登记、记录目标、完成、关闭与直接发送在各步发出的 `MetadataScrape` 事件载荷与未发出的批次 | 同上 | 4a7a361 |
| `scraping/chain.json` | 31 个刮削链场景（35 次调用、101 个请求）：在临时目录树上运行真实 `ScrapingChain.scrape_metadata` / `scrape_metadata_event`（识别链同 `recognition/`，TMDB/豆瓣/Fanart 刮削模块经真实调度器，图片经 `_ScrapingHttpAdapter` 从本地 MITM 代理流式下载，本地存储直接访问）；记录请求、调用结果、模块异常、TMDB 识别缓存与执行后的目录树（NFO 原文、文件摘要、PNG 像素摘要）；覆盖电影文件/目录、原盘、开关矩阵、覆盖与仅缺失、路径识别与识别失败、Fanart、4K 背景与别名开关、下载失败与不支持的格式、SVG 与 WebP、同图多目标、剧集根/季/集、特别篇、豆瓣刮削源、剧集组与刮削事件 | 同上 | 4a7a361 |
| `history/repository.json` | 整理/下载历史仓储 7 个场景、154 步：真实 ORM 类方法、oper、`TransactionalTransferExecutionRepository` 与 `TransactionalTransferAiQueueRepository` 在一次性库上逐步执行；整理历史查询（源/目标/哈希/媒体标识/任务号/日期/统计/月度统计）与写入（按任务号 upsert、按源替换、结算绑定、清理状态、非持久删除与截断），下载历史与下载文件，待整理任务准入、租约认领/心跳/释放/过期接管与投影失败，结算回执、执行步骤与终态删除，失败与损坏记录丢弃，AI 复核队列入队/认领/重放/结算；每步记录返回值或错误类别，每个场景记录执行后的表快照；另有反馈分类 26 例、清理 5 例 | 本仓 `export_history_contract.py` | 4a7a361 |
| `history/api.json` | `/api/v1/history/*` 与 `/dashboard/statistic`、`/dashboard/transfer` 6 个场景（115 个请求）：下载历史分页与删除，整理历史列表（标题分词与通配、状态、分页、权限），删除（含删源/删目标文件）与清空、清理确认，丢弃损坏记录，识别修正后的重新规划（接纳与各拒绝分支，#46），手动登记整理历史；记录响应、`x-total-count`、执行后的表快照与临时根目录下的文件树 | 同上 | 4a7a361 |
| `transfer/models.json` | 整理规划模型 98 例：`TransferPlanningInput`、`TransferPlanItem`、`TransferProviderReference`、`TransferProviderInvocationSnapshot`、`TransferPlanCheckpoint` 的 `from_payload` 校验（错误类型与文案）、`to_payload` 投影、规范 JSON 与指纹，检查点分类快照（v1 兼容、v2/v3 严格）；另有 `effective_classification_snapshot` 7 例 | 本仓 `export_transfer_planning_contract.py` | 4a7a361 |
| `transfer/admission.json` | 持久准入 97 步：真实 `TransactionalTransferAdmissionRepository` 在一次性库上执行准入、幂等与冲突、旧类型别名、显式重做替换、认领、续租、释放、检查点推进、规划失败、注销、批量恢复与投影损坏记录，中间穿插改表 SQL 与表快照；记录每步结果、最终表行与令牌抽取次数 | 同上 | 4a7a361 |
| `transfer/recovery.json` | 失败任务恢复 63 步：真实 `TransactionalTransferExecutionRepository` 的执行快照投影、`ai_takeover_rejection`、人工身份授权（`TransferExecutionCommand.grant_manual_identity_authorization`）的登记与拒绝、未记账异常隔离与复核凭据；表快照含步骤表 | 同上 | 4a7a361 |
| `transfer/planning.json` | 宿主规划 25 例：在临时目录树上运行真实 `TransferChain` 规划输入冻结、`FileManagerModule.plan_transfer` 与 `TransHandler.plan_transfer`（目录解析、显式目标路径、未设置整理方式、目标是文件、源不存在、业务拒绝、特典跳过、目录叶子枚举、空目录、预览、有效分类）；记录文件项、规划输入、检查点投影与指纹 | 同上 | 4a7a361 |
| `transfer/replay.json` | 启动回放 12 条登记：真实 `TransferChain.__replay_pending`（批量认领、执行快照、源文件探测与注销、planned/accepted/旧入口三种回放、队列拒绝与旧入口未入队的释放、投影损坏、他人租约）；记录送入队列的任务、旧入口参数、本进程持有的租约、最终表行与令牌抽取次数 | 同上 | 4a7a361 |
| `transfer_execution/units.json` | 整理执行单元：步骤意图规范 JSON 与操作标识 3 例、执行检查点指纹 3 例、覆盖暂存/备份路径 24 例、结算命令构造 9 例（冻结整理结果比对、覆盖裁决、失败原因）、6 个标题 × 4 种媒体经 `restore_planned_task` 恢复后的整理历史写入事实 24 例 | 本仓 `export_transfer_execution_contract.py` | 4a7a361 |
| `transfer_execution/repository.json` | `TransactionalTransferExecutionRepository` 7 组 61 步：步骤准备/开始/完成/失败续跑/延期/耗尽、执行检查点、用户重试、人工复核标记/判定/放弃、异常隔离与租约 fencing；每步记录返回值或异常类名与消息，每组记录执行前后的表行 | 同上 | 4a7a361 |
| `transfer_execution/scenarios.json` | 21 个整理场景（29 轮）：真实 `TransHandler.execute_transfer_plan` 与持久步骤 runner 在临时目录树上执行冻结计划（复制/移动/硬链接/软链接，覆盖 never/always/size/latest，剧集附加文件，规划拒绝与跳过，失败重试与预算耗尽，结算中断重放，缺元数据隔离，租约丢失），经 `TransactionalChainDurableEventWriter` 原子结算；记录每轮结果、执行前后的表行与文件树 | 同上 | 4a7a361 |
| `transfer_execution/api.json` | 人工复核接口与 `POST /transfer/manual/history` 5 组（59 个请求）：分页/单个查询、判定（applied/not_applied、证据、冲突、复核凭据步骤）、放弃、请求体校验与权限、手动整理历史检测（日志 ID、文件项、目录递归、移动目标、去重、媒体身份校验）；记录状态码、响应体与请求前后的表行 | 同上 | 4a7a361 |
| `transfer_workflow/units.json` | 整理工作流单元：集数定位模板 `FormatParser` 7 组（15 个文件的 `match` 与 `split_episode`，含集数范围、分段、偏移与无效模板）、回收站/隐藏路径与整理屏蔽词 10 条、文件名主干与字幕主干 10 个 | 本仓 `export_transfer_workflow_contract.py` | 4a7a361 |
| `transfer_workflow/jobs.json` | 整理作业视图 `JobManager` 36 步：登记与跨作业去重、识别后迁入媒体作业、运行/完成/失败、执行标记、失活清理（固定单调时钟）、关联作业整体移除、按源文件移除（含只移除终态）、种子完成判定；每步记录返回值、`/transfer/queue/page` 投影窗口、任务总数与未完成数 | 同上 | 4a7a361 |
| `transfer_workflow/workflow.json` | `TransferChain.do_transfer`（后台模式）19 个场景、入队 27 个任务：在临时目录树与一次性库上覆盖存储身份绑定、媒体身份校验与显式身份识别、候选收集（蓝光原盘、字幕/音轨、隐藏与回收站目录、屏蔽词、最小文件大小、集数定位模板）、手动整理跳过成功记录、自动发现跳过已有持久任务、逐文件元数据（附加文件继承）、下载历史关联与提交回执；`put_to_queue` 为记录器，记录入队任务的规划输入投影与请求参数，另有执行后的表行 | 同上 | 4a7a361 |
| `transfer_scrape/transfer_scrape.json` | 整理批次的刮削事件与成功通知等待 35 个场景（成功通知入队 42 次、批次释放 39 次、`MetadataScrape` 事件 31 个）：真实 `TransferChain` 在一次性库与临时目录树上执行 `do_transfer` 与队列 worker，逐步记录三类动作的先后、是否走静默窗口与完整事件载荷；覆盖单文件与目录、前台与后台、手动、多季与合集、部分失败与末个失败、历史已存在、字幕、原盘、复制与移动、目录与请求的刮削开关、预览、取消、租约丢失、重启回放与没有批次的任务 | 本仓 `export_transfer_scrape_contract.py` | 5e9c74d |
| `transfer_api/anitopy.json` | 集数定位推荐使用的 `anitopy.parse` 1250 个文件名：50 个手写文件名（真实动漫/剧集命名与边界输入）与按固定种子（51）拼接的 1200 个文件名，记录解析结果字典、`None`、异常（`<error>`，20 个）与死循环（`<hang>`，1 个，超时 1 秒） | 本仓 `export_transfer_api_contract.py` | 4a7a361 |
| `transfer_api/recommend.json` | `EpisodeFormatRuleHelper.recommend` 183 组样本（133 组推荐成功）：23 组手写（字幕组、方括号、季集、中文集数、`#`/`EP` 前缀、特别篇与附属文件、放宽体积、可变后缀、单文件、无集数、混杂标题、版本号、集数范围，以及自定义规则的顺序、体积限制、无效规则与回退）与按固定种子（5151）生成的 160 组；规则表先经 `TransferChain._get_episode_format_rules` 校验排序，结果按 `EpisodeFormatRecommendData` 转储 | 同上 | 4a7a361 |
| `transfer_api/api.json` | `POST /transfer/manual`、`/transfer/manual/target-path`、`/transfer/episode-format/recommend` 与 `GET /transfer/queue` 7 组场景 77 个请求（入队 20 个任务）：目的路径匹配（多文件一致与不一致、目标存储、整理记录还原）、请求校验与权限、后台提交（单文件附带旁挂文件、多选逐个整理、整理记录与多选整理记录还原、失败记录重新整理与旧目标清理、已整理跳过、源文件不存在）、预览（显式身份、指定目标路径与整理方式、剧集集数定位与偏移、多选合并去重、识别失败）、集数定位推荐（目录、文件与多选、规则表、空目录与不存在的目录）与完整整理队列（媒体、元数据与无元数据作业，兼容分页）；记录状态码、响应体、入队任务的规划输入投影与请求参数、显式身份识别调用，以及每组执行后的整理记录表与目录树 | 同上 | 4a7a361 |
| `download_records/repository.json` | 待确认与失败记录仓储 2 个场景、32 步：真实 `TransactionalDownloadPendingRepository` 与 `TransactionalDownloadFailureRepository` 在一次性库上逐步执行；待确认记录的全表/按目标键/按订阅/按唯一键查询（含脏 JSON 列的快照投影）、upsert、核对时间、按键与按目标删除，失败冷却的有效查询、记录（重试计数、首次失败时间保留、媒体身份成对）、按指纹删除与过期清理；每步记录返回值，每个场景记录执行后的表快照 | 本仓 `export_download_records_contract.py` | 4a7a361 |
| `download_records/rules.json` | 下载链与待确认、失败台账相关的纯规则 170 例：订阅 ID 解析（14）、待确认目标键（10）与唯一键（4）、季集对应关系序列化（8）、剧集阻塞范围（7）、电影与剧集阻塞（5）、核对扫描目标（6）、限流冷却（18）、资源键（12）、已有任务拒绝原因（11）、冷却时长（12）、失败与退避指纹（19）、已有任务指纹（20）、失败台账写入值（9）、重复提交退避（4）、未确认提交的待确认写入值与脱敏快照（7）、快照恢复媒体/元数据/种子（4）；时钟固定 | 同上 | 4a7a361 |
| `download_records/outbox.json` | 下载成功结算 5 个场景：真实 `TransactionalChainDurableEventWriter.download_added` 在一次性库上写下载历史、文件明细与 `download.added`、`download.added.notification`、`download.added.module` 三条 Outbox 意图并立即投递插件事件（成功、未确认、抛错）与意图键冲突整体回滚；记录结果、发布的事件与三张表快照 | 同上 | 4a7a361 |
| `download_tasks/api.json` | `/api/v1/download/*` 8 个接口与 `GET /dashboard/downloader` 在 qBittorrent 4.x、5.0、5.2 三个模拟 WebUI 画像上各 6 组场景（共 213 个请求，模拟服务收到 252 个请求）：任务列表（按下载器、普通用户只看自己的、分页）、可用下载器与下载路径、启停与删除、高级修改（标签与动作、限速、Tracker、分类、保存路径校验、请求体校验）、识别归类的错误分支、预览（自动识别、手动身份与剧集组、手动目标与分类、单文件任务）与执行（改根目录名并迁移保存路径、预览结果变化后拒绝），下载器仪表盘统计；记录状态码、响应体、识别调用、每组的下载记录与模拟服务往来报文 | 本仓 `export_download_tasks_contract.py` | 4a7a361 |
| `download_submit/module.json` | `QbittorrentModule.download` 与 `confirm_pending_download` 在 qBittorrent 4.x、5.0、5.2 三个模拟 WebUI 画像上各 37 组场景（共 111 组、1743 个模拟服务请求；5.2 的添加响应带新任务 ID，旧版为 `Ok.`）：新任务（响应 ID、临时标签轮询、按哈希兜底定位、静默去重）、整包与选集（目标集缺失、取元数据等待与超时、暂停或启动未确认、优先级设置失败、移除失败）、添加失败转已有任务、已有任务受理（原样复用、追加选集、追加未确认、目标被取消、暂停拒绝、手动指定恢复、错误态、“已整理”与多个系统种子标签刷新）、内容为空或无法读取、无实例、读取内容布局失败；待确认核对的未找到、查询失败、整包确认、暂停任务补选集、已确认选集的暂停任务、状态未知、已有任务受理与拒绝；记录每步结果（或异常类名）、临时标签、模拟服务往来报文与等待秒数 | 本仓 `export_download_submit_contract.py` | 4a7a361 |
| `download_add/api.json` | `POST /download/` 与 `POST /download/add` 经真实下载链（`download_single`）与真实 `QbittorrentModule`，在 qBittorrent 4.x、5.0、5.2 三个模拟 WebUI 画像上各 18 组场景（共 126 个请求，模拟服务收到 639 个请求）：请求体校验（缺失、非对象、类型错误、媒体身份成对与零值、旧 `source` 键、空值参数）、未识别与确认继续、显式身份（大小写别名、带空白编号）、含媒体信息下载、保存路径别名与非法路径、无下载目录、磁力链接、种子获取失败与无效地址记忆、登录页内容、指定下载器不存在、添加被拒、已有任务复用与暂停、待确认、查询失败；记录状态码、响应体、识别调用、通知与系统消息、每组的下载记录、文件、失败、待确认与 Outbox 表、`DownloadAdded` 即时投递、站点请求、模拟服务往来报文、等待与临时标签；已完成的 `download.added` 在 Rust 版里去掉站点凭据与地址（工单 #114），测试按字段名单改写期望，待投递的照常比较 | 本仓 `export_download_add_contract.py` | 5e9c74d |
| `download_pending/reconcile.json` | 待确认下载的查询、清理与核对经真实下载链（`list_pending_downloads`、`clear_pending_downloads_for_media`、`reconcile_pending_downloads`）与真实 `QbittorrentModule`，在 qBittorrent 4.x、5.0、5.2 三个模拟 WebUI 画像上各 14 组场景（共 111 次调用，模拟服务收到 285 个请求）：没有记录、整包转正（默认下载器、订阅主键过滤）、电影转正、暂停任务补选集转正与目标集缺失被拒、保护期内未找到（续记核对时间）、过期与恰到截止时刻释放、查询失败与下载器不存在时保留、同一下载器在提交后已写历史的幂等转正（大写哈希、更早历史与其他下载器的历史不算）、没有哈希的记录、按目标键与订阅过滤及按媒体清理、两个线程同时核对只转正一次；记录每次调用结果（已确认记录的上下文 `to_dict()`）、每组的下载记录、文件、失败、待确认与 Outbox 表、`DownloadAdded` 即时投递、模拟服务往来报文与等待 | 本仓 `export_download_pending_contract.py` | 5e9c74d |
| `download_batch/batch.json` | 批量下载经真实 `DownloadChain.batch_download` 的 33 组场景：四个阶段的顺序与提交参数、累计编号拆包映射、整季不足转完整集、整季保留其他季的显式缺集、提交失败与种子获取失败（台账冷却秒数、订阅治理上报）、磁力链不冷却、允许集裁剪、只针对目标集与资源级拒绝、停止状态、多季整包不读种子、完整覆盖只选订阅范围与未覆盖回落、标注集数整包的整季竞争、候选与批次允许集、断档整包、待人工确认候选排除、资源选择事件与排序、电影失败换源、受理未确认封锁其他版本、订阅来源的失败与退避台账、待确认防重与同源或异源刚确认转正、来源识别词、身份不符；记录边界事件序列、已下载候选、剩余缺集与候选最终的识别集数、完整覆盖标记与允许集 | 本仓 `export_download_batch_contract.py` | 5e9c74d |
| `download_batch/existence.json` | 缺集计算经真实 `get_no_exists_info` 的 20 组场景：电影有无媒体服务器、多服务器合并已入库集、总集数覆盖、末集号口径（早于季首、累计编号整季）、元数据季号限定、严格与宽松口径的查询失败、剧集组与缺季集时重新识别（识别失败、仍无季集）、身份无效、叠加已有缺集；记录条目缓存查询、`media_exists` 与识别调用及结果 | 本仓 `export_download_batch_contract.py` | 5e9c74d |
| `download_transfer/transfer.json` | 下载器整理联动与定时整理经真实 `TransferChain`（`process`、`_TransferChain__do_finished` 的下载器部分）与真实 `DownloadChain.download_file_deleted`、真实 `QbittorrentModule`，在 qBittorrent 4.x、5.0、5.2 三个模拟 WebUI 画像上各 22 组场景（共 69 步，模拟服务收到 387 个请求）：未配置下载器监控目录、没有待整理任务、扫描已完成任务（下载历史识别与分类、作业视图去重、监控目录外与缺失文件跳过、季包未完成文件）、结算后打已整理标签（下载完成、仍在下载、选中文件变化、没有扫描记录时监控目录内外、种子不存在、取消选中）、移动成功后删种（未整理媒体残留、只剩排除文件、删种失败记清理失败并通知、种子未完成、复制不删种）、源空目录清理（默认、关闭挂载盘清理时网络盘与本地盘）、下载源文件删除后删种（找到与不存在）；记录每步结果与进度、交给整理的请求、识别调用、待确认核对、通知、事件、挂载盘判断、扫描大小记录、整理历史清理状态列、目录树与模拟服务往来报文 | 本仓 `export_download_transfer_contract.py` | 5e9c74d |
| `site/domain.json` | 站点键与地址规则（工单 #60）：`split_netloc`、`site_domain`（保留多级例外 `u2.dmhy.org` 等完整主机）、站点地址规范化、主机标签，共 37 例 | 本仓 `export_site_contract.py` | 5e9c74d |
| `site/throttle.json` | 站点请求限流 `RequestRateLimiter` 的 78 步时钟序列：访问间隔、滑动窗口次数、站点下发冷却、本地等待上限 60 秒、限流原因文本、站点限流配置的键（站点主键/域名） | 同上 | 5e9c74d |
| `site/repository.json` | 站点仓储在一次性 PostgreSQL 上的 128 步：站点查询/筛选/排序分页、域名准入锁与冲突、新增时 SQLAlchemy 默认值、更新/删除/优先级/重置、Cookie 与 RSS（含快照比较更新）、用户数据（按日写入、默认值、最新与按日期、清理）、站点图标、访问统计（成功/失败、平均耗时、重置）；记录每步结果与执行后四张站点表的行原文 | 同上 | 5e9c74d |
| `site/api.json` | `/api/v1/site/*` 15 个管理接口 7 组场景（102 次请求）：管理员、管理权限与只读主体，列表分页与 422、单站/域名/统计/用户数据/图标/RSS/映射，新增（合成索引定义、认证等级、公开站点、重复域名、无名称索引 500）、更新、Cookie、优先级与删除；记录状态码、集合响应头、响应体、提交后的站点事件与四张站点表 | 同上 | 5e9c74d |
| `sitebridge/string.json`、`http.json` | 站点资源辅助进程替身模块（#61）：闭源站点资源扩展经 `StringUtils` 调用的地址函数（`get_url_domain` 即 `IndexerModule.get_site_domain`，含 u2.dmhy.org 等多级域名例外，及 `get_url_netloc`/`get_url_sld`/`get_url_host`/`get_base_url`）在 35 个地址上的结果；真实 `RequestUtils` 5 种构造参数 × 10 种调用（`post_res`/`get_res`/`request`/`post`/`post_json`/`get_json`/`delete_res`，表单、JSON、原始正文、查询串、Cookie 字符串与字典、显式请求头、代理、超时元组）经 `requests` 实际准备出的方法、地址、请求头与请求体，以及超时、证书、重定向、代理参数（发送被替换为本地记录，不联网）；替身由 `crates/mp-sitebridge/helper/tests` 逐条对拍 | 本仓 `export_sitebridge_contract.py` | 5e9c74d |
| `site_resource/units.json` | 资源包更新与用户认证的纯规则（工单 #63）：`compare_version` 29、`normalize_site_auth_params` 15、`normalize_site_auth_config` 8、`ResourceHelper._get_needed_files` 9 种 Python 版本/系统/架构组合、`GITHUB_PROXY` 前缀与代理选择 7 | 本仓 `export_site_resource_contract.py` | 5e9c74d |
| `site_resource/fetch.json` | 真实 `ResourceHelper` 在替身 `RequestUtils` 上的 39 个场景：清单检查（开关、版本比较、缺文件、未知类型、平台、目标目录、版本号、格式与解析错误、可重试与不可重试的 HTTP 状态和传输异常、镜像前缀）、目录 API（缺下载地址、重试）、下载（分块、长度不符重试、断流耗尽、403、文件名不安全、镜像前缀）；记录结果或异常文案、请求（地址、代理、请求头、超时、是否流式）、退避秒数与进度回调 | 同上 | 5e9c74d |
| `site_resource/update.json` | 真实 `SiteResourceUpdateManager` 19 个场景、72 步：检查、定时检查与开关、手动检查刷新已就绪的旧包、后台下载（同步执行）与失败重试、请求安装、撤销、篡改后校验失败、重启前安装（替换站点资源目录、清掉旧 ABI 扩展）、中断的下载、重启后恢复就绪、版本已达目标后收敛；每步记录状态快照、返回值、状态文件、暂存目录与站点资源目录的文件摘要（时间戳写成 `<now>`，临时根目录写成 `<root>`） | 同上 | 5e9c74d |
| `site_resource/auth.json` | 定时任务 `user_auth`（`SchedulerReconcileOwner.user_auth`）与启动认证在替身 `SitesHelper` 上的 10 个序列、48 步：已认证跳过、存储参数规范化后认证、`AUTH_SITE` 模式、未配置、失败计数到 30 次后停止并只发一次消息、成功清零；记录 `check_user` 参数、认证等级、计数与消息 | 同上 | 5e9c74d |
| `site_resource/api.json` | `/api/v1/site/{auth,supporting,category/{site_id},reset}` 4 组场景（29 次请求）：资源包为合成替身；认证站点与站点目录、分类合并去重与可选分页、域名缺失/不支持/不存在、未认证、认证参数校验与规范化、保存 `UserSiteAuthParams`、权限、重置站点与清空选择；记录状态码、集合响应头、响应体、`check_user` 调用、站点事件、系统配置与站点表 | 同上 | 5e9c74d |
| `site_access/units.json` | 索引器模块与站点访问的纯规则 184 项（工单 #67）：登录与挑战页判断 28、登录页地址 12、请求头值 10、种子身份 19、临时地址 15、旧配方换票响应 18、载荷加密 5（固定 IV）、纯音乐站点 10、关键词清洗 17、失败分类 16、单页容量 11、检查点恢复 5、日志地址 8、重定向凭据 10；站点与凭据均为合成 | 本仓 `export_site_access_contract.py` | 5e9c74d |
| `site_access/flows.json` | 真实 `IndexerModule`、`SiteChain.test`、`DownloadChain` 换票与签名刷新在 HTTP 替身与一次性库上的 105 个场景：搜索 27（含 HDWinG 促销补全与共享冷却）、连接测试 34（重定向、挑战页、浏览器渲染）、换票 35（配方、重定向、脱敏、限流）、地址刷新 9；记录结果、站点观察、请求、流控检查与站点统计，限流说明里的时间写成占位 | 同上 | 5e9c74d |
| `site_access/api.json` | `/api/v1/site/{agent,media/{media_type},test/{site_id},resource/{site_id},userdata/{site_id}}` 13 组场景（60 次请求，用户数据刷新属于工单 #68）：筛选、分页、凭据投影、媒体类型、权限、错误与发出的站点请求 | 同上 | 5e9c74d |
| `site_api/{colapt,fluxtorrent,haidan,hdarea,hddolby,milkie,mtorrent,piggo,rousi,sunnypt,tnode,torrentleech,yema}.json` | API 型专站爬虫经真实 `IndexerModule` 的录制回放，每站一份（工单 #64 共 293 个场景、#65 共 330 个场景，用例在 `scripts/site_api_cases/`）：搜索（浏览、关键词、IMDb、媒体类型、分类、翻页、促销、日期、字段异常、业务与 HTTP 错误、限流冷却、网关重试）、连接检测、换票响应、按种子 ID 重建下载地址、单页容量；记录结果、站点观察（过滤前条数、是否还有下一页）、请求、重试等待与站点统计；Python 内部异常的文本写成占位 | 本仓 `export_site_api_contract.py` | 5e9c74d |
| `site_api/time.json` | 日期文本规则 79 项：`normalize_datetime` 68（固定当前时间）、`format_timestamp` 11 | 同上 | 5e9c74d |
| `cookiecloud/units.json` | CookieCloud 解密 30 项（宽松 Base64、盐与填充边界、错误文案）与 `CookieCloudHelper.download` 103 项（工单 #66）：参数不完整、地址拼接、状态码、载荷与明文的各种类型、按站点域名归组、Cloudflare 与扩展标记过滤、本地密文文件；KEY、密码与 Cookie 均为合成，固定盐加密 | 本仓 `export_cookiecloud_contract.py` | 5e9c74d |
| `cookiecloud/sync.json` | 真实 `SiteChain.sync_cookies` 在 HTTP 替身与一次性库上的 45 个场景：下载失败、自动新增（登录页、公开站点、状态码、代理重试、重定向、扩展域名）、黑名单、已有站点连通/失效/停用、多域名、中途停止；记录返回值或异常、进度、系统消息、`SiteUpdated`、RSS 补全调用、请求、站点表与访问统计 | 同上 | 5e9c74d |
| `cookiecloud/api.json` | `/cookiecloud/` 5 个操作与 `/api/v1/site/{cookiecloud,reset}`、`/api/v1/system/runscheduler(2)` 触发同步任务，25 组场景（154 次请求）：未启用、认证头、gzip、请求体与路径校验、解密、损坏的数据文件、405/307；记录状态码、响应头、响应原文、落盘文件与任务启动参数 | 同上 | 5e9c74d |
| `lxml/html.json` | HTML 树形 503 份（工单 #68）：固定样本覆盖自动闭合、隐含元素、实体、脚本与注释，其余为固定种子的随机样本；另附 XPath 求值；样本全部合成 | 本仓 `export_lxml_contract.py` | 5e9c74d |
| `lxml/xpath.json` | XPath 1.0 求值 21 份文档：轴、谓词、函数、比较与错误 | 同上 | 5e9c74d |
| `site_userdata/{nexus_php,nexus_variants,html_sites,api_sites}.json` | 站点用户数据经真实 `IndexerModule.refresh_userdata` 与各站解析器的录制回放（工单 #68），共 1148 个场景（177、87、258、626，用例在 `scripts/site_userdata_cases/`）：25 种站点模型的身份、流量、分享率、积分、等级、做种翻页、未读消息、字段异常与通用模型回退；记录结果、请求与休眠；页面、响应与凭据均为合成或 Python 仓的脱敏样本 | 本仓 `export_site_userdata_contract.py` | 5e9c74d |
| `site_data/flows.json` | 真实 `SiteChain` 的用户数据刷新链在 HTTP 替身与一次性库上的 80 个场景（工单 #68）：单站与全部站点刷新、中途停止、未读消息与去重、低分享率预警、站点更新后刷新用户数据、缓存图标、清理站点配置；记录返回值或异常、进度、事件、通知、请求与结束后的表 | 本仓 `export_site_data_contract.py` | 5e9c74d |
| `flaresolverr/network.json` | 用 `FlareSolverr` 打开页面（工单 #70）19 个场景（代理与会话模式、失败）与验证码下载、OCR 识别 10 个场景的请求和结果。内置浏览器与账号密码登录已去掉（#118），原来 `browser/` 里登录、渲染与接口的契约随之删除，留下的没有改动；有意差异：`FlareSolverr` 失败时 Python 改用内置浏览器（`engine` 不为空），这里没有结果；验证码图片逐跳取，跳到别的主机时不带 Cookie | `export_flaresolverr_contract.py` | 5e9c74d |
| `rss/feed.json` | 订阅报文 1369 份（工单 #69，固定样本加固定种子的随机报文）：扩展 `parse_rss_items` 的结果（`fast`）、扩展失败后 lxml 容错解析的结果（`lenient`）与是否为订阅文档（`document`）；报文全部合成 | 本仓 `export_rss_contract.py` | 5e9c74d |
| `rss/link.json` | 站点 RSS 的纯规则 149 项：各站获取配方 31、过期提示 31、链接规范化 72、续期时保留原有查询参数 15 | 同上 | 5e9c74d |
| `rss/flows.json` | 真实 `RssHelper`、`ensure_site_rss`、`TorrentsChain` 在 HTTP、浏览器替身与一次性库上的 122 个场景（157 步）：抓取 22、获取链接 22、补全与续期 25（退避、通知节流、并发修改）、站点订阅 21、种子刷新 32（限流、换页、去重、容量、不缓存站点、无效地址、站点选择）；媒体识别按名称查表；记录结果、进度、站点事实、缓存、请求与站点表的 RSS 地址 | 同上 | 5e9c74d |
| `rss/api.json` | `/api/v1/torrent/cache*` 5 个接口 8 组场景（60 次请求）：权限、分页与筛选、`brief`、删除、清理、刷新、重新识别及其对下载失败台账的影响、订阅模式 | 同上 | 5e9c74d |
| `image/units.json` | 图片代理的纯规则 832 项（工单 #91）：公网与内网地址判断 78、允许网段 25、允许名单 70、受信主机 280、站点与媒体服务器地址 34、签名与校验 46、缩略图地址 90、GitHub 镜像 22、重定向目标 27、通知图片签名 22、首跳与重定向的放行判断 138 | 本仓 `export_image_contract.py` | 5e9c74d |
| `image/formats.json` | 真实 `ImageHelper` 对图片内容的识别 8812 项：各格式的合成小图，以及逐字节截断、改写与附加数据的变体；每项记录完整校验与只读文件头两种结果 | 同上 | 5e9c74d |
| `image/api.json` | `/api/v1/system/img/{proxy}`、`/cache/image`、`/notification-image` 的 30 组场景（106 次请求）：条件请求、内容类型、参数校验、地址检查、代理选择、缩略图、签名、磁盘缓存、重试、逐跳重定向与 Cookie、GitHub 镜像；记录状态码、响应头、正文、发出的请求与缓存内容 | 同上 | 5e9c74d |
| `maintenance/backup.json` | 数据库备份的纯规则与编排 170 项（工单 #94）：备份名的生成与解析、名称冲突、策略、保留份数与天数、工具参数与环境、版本与校验结果、失败时的清理 | 本仓 `export_maintenance_contract.py` | 5e9c74d |
| `maintenance/cleanup.json` | 数据表清理 25 组场景：各表保留天数的边界、开关与非法天数、批大小、时区、进行中的任务与仍被引用的记录、单表失败；记录报告、进度与剩下的主键，另有 13 个时区的截止时刻 | 同上 | 5e9c74d |
| `maintenance/api.json` | `/api/v1/system/database/backups` 4 个接口的 7 组场景（45 次请求）：创建、校验、列出、删除、分页、名称检查、保留策略与并发；记录状态码、响应体、条数响应头与目录里剩下的文件 | 同上 | 5e9c74d |
| `mediaserver/units.json` | 媒体服务器接入的纯规则 28 项（工单 #76）：图片代理地址签名 15、条目类型归一 10、按服务器登记的周期任务 3 组 | 本仓 `export_mediaserver_contract.py` | 5e9c74d |
| `mediaserver/sync.json` | 真实 `MediaServerChain.sync` 在本机模拟 Emby 与一次性库上的 20 个场景（26 轮）：媒体库选择、条目总数已知/未知/偏少/为 0、多服务器与指定服务器、离线与未支持类型、读取中途失败、中途停止、重名；记录每次进度、请求与条目表 | 同上 | 5e9c74d |
| `mediaserver/existence.json` | `media_exists` 经真实模块分派器（Emby 与 `FileManagerModule` 本地媒体库）的 13 个场景（47 次查询）：分派顺序、指定服务器、查询失败的宽松与严格口径、本地目录的优先级、类型目录、重命名格式与越界保护 | 同上 | 5e9c74d |
| `mediaserver/api.json` | `/api/v1/mediaserver` 8 个接口的 19 组场景（144 次请求）：分页头、按用户读取、服务器失败、单集编号、条目缓存查询规则、已存在与缺失的季集、参数与请求体校验 | 同上 | 5e9c74d |
| `subscribe/rules.json` | 订阅的纯规则（工单 #72）：洗版优先级、按集优先级与缺集计算 181 个快照（逐函数求值）、分类引用解析 329 项、公开视图 44 项、定时搜索到期 120 项、媒体类型 12 项、唯一身份键 24 项与事件键 | 本仓 `export_subscribe_contract.py` | 5e9c74d |
| `subscribe/repository.json` | 真实订阅、历史、活动仓储与写命令在一次性库上的 11 个场景（222 步）：查询与分页、公开查询与跨来源身份查找、活动覆盖与清理、新增、修改、身份冲突、删除、按身份删除、完成；记录每步结果或异常、发布的事件（保留键顺序）与四张表（含 `outboxmessage`）全部列 | 同上 | 5e9c74d |
| `subscribe/api.json` | `/api/v1/subscribe/` 下 13 个接口 18 组场景（267 次请求）：访问范围、分页、按媒体的三级查找、请求体校验、字段保护、总集数与分类处理、状态、重置、删除、订阅历史；记录状态码、集合响应头、响应体、事件与四张表 | 同上 | 5e9c74d |
| `media_api/query.json` | `/media/search`、`/media/{media_id}`、`/media/seasons`、`/media/groups/{tmdbid}`、`/media/group/seasons/{episode_group}` 的 39 组场景（171 次请求，工单 #77）：媒体、合集与人物搜索的来源选择、排序和分页切片，各来源的电影与剧集详情，季信息的每条回退路径，剧集组，来源故障与断连，参数校验、权限和路由匹配顺序；记录响应、发往 TMDB/豆瓣/Fanart 的请求与被隔离的模块异常 | 本仓 `export_media_api_contract.py` | 5e9c74d |
| `media_api/status.json` | `/media/status` 在一次性库上的 57 次请求（230 张卡片）：媒体库各服务器与季、订阅的访问范围与按季状态、跨来源身份、请求体的各种混合输入与校验、数量上限；另记录对共享关系端口的调用与订阅身份投影 | 同上 | 5e9c74d |
| `media_api/mapping.json` | `/media/mapping` 与 `/media/mapping/match` 的 99 次请求：参数与请求体校验、权限、命中与未命中、查找失败、名额已满、停机与未配置端口；记录端口与匹配函数收到的调用 | 同上 | 5e9c74d |
| `media_api/convert.json` | 其他来源到 TMDB 的身份转换与按需匹配 8 组场景（39 次调用）：豆瓣电影、剧集与季，IMDb，共享关系命中与上报，没有内置规则的来源；记录结果、请求、端口调用与模块异常 | 同上 | 5e9c74d |
| `media_api/client.json` | 共享关系 HTTP 客户端对本机服务的 19 组场景（164 步）：查询参数与请求体全文、请求头、命中与未命中缓存、故障冷却、超时、52 种无效应答、上报的确认与覆盖、重定向、开关与不可达；附时限与缓存常量 | 同上 | 5e9c74d |
| `media_recognize/recognize.json` | `/media/recognize`、`/media/recognize2`、`/media/recognize_file`、`/media/recognize_file2` 的 15 组场景（59 次请求，工单 #90）：标题、副标题、自定义识别词、写成标题的媒体文件路径、来源选择、识别不到与来源故障，两个第三方接口的 API 令牌校验（登录令牌不认），磁盘上存在与不存在的路径得到同样形式的结果；记录响应、外部请求与模块异常 | 本仓 `export_media_recognize_contract.py` | 5e9c74d |
| `media_recognize/scrape.json` | `POST /media/scrape/{storage}` 的 20 组场景（43 次请求）：电影、剧集、季与单集，覆盖已有文件与刮削开关，指定来源、标识与剧集组，识别不到、路径不存在、非媒体文件、参数校验与权限；另记录每次请求后的目录树（NFO 全文与图片摘要）。标了 `deviation` 的 2 组 Rust 有意不同 | 同上 | 5e9c74d |
| `media_recognize/ruletest.json` | `/system/ruletest` 的 7 组场景（69 次请求）：优先级层级、语法与正则错误、体积、做种、发布时间、促销、自定义规则、适用媒体类型与分类、重名规则组、规则组不存在与识别不到 | 同上 | 5e9c74d |
| `media_details/details.json` | `/tmdb` 的 8 个资料接口与 `/douban` 的 5 个接口的 36 组场景（436 次请求，工单 #89）：季、集、剧集组、相似、推荐、合集、演员、人物、参演作品与豆瓣详情，分页边界与无效类型，查不到、限流、密钥无效、非 JSON、断连、超时、条目不符合模型，参数校验、权限与路由匹配顺序；记录状态码、响应体、数量响应头、外部请求与模块异常。标了 `deviation` 的 2 组 Rust 有意不同 | 本仓 `export_media_details_contract.py` | 5e9c74d |
| `media_details/cache.json` | `/tmdb/cache` 三个接口的 9 组场景（40 次请求）：识别缓存的统计与明细、含 `/` 与特殊字符的键、清空、不规则的条目、共享识别计数、权限与路由匹配顺序；另记录每次请求后剩下的键 | 同上 | 5e9c74d |
| `subscribe_create/chain.json` | 真实 `SubscribeChain` 的新增订阅、元数据检查、完成前总集数核对与缺集计算 38 个场景（117 步，工单 #79）：识别与身份回退、跨来源换算、默认参数、二级分类、归属内查重、洗版、总集数推算与回落、媒体库失败、身份冲突；记录每步结果或异常、按次序的边界调用与四张表全部列 | 本仓 `export_subscribe_create_contract.py` | 5e9c74d |
| `subscribe_create/api.json` | `POST /subscribe/`、`POST /subscribe/seerr`、`GET\|POST /subscribe/check` 9 组场景（83 次请求）：归属与冒充、字段默认值、身份与请求体校验、Seerr 令牌与报文、检查的权限与启动参数；记录状态码、`WWW-Authenticate`、响应体、边界调用与四张表 | 同上 | 5e9c74d |
| `subscribe_completion/completion.json` | 真实 `SubscribeChain` 的完成判定、现存媒体检查、待确认下载结算、入库进度、站点与规则组引用清理、候选提交及整理侧识别词反查 62 个场景（206 步，工单 #80）：记录每步结果或异常、按次序的边界调用与四张表全部列；带 `deviation` 的 6 个场景是 Rust 版有意不照搬的行为 | 本仓 `export_subscribe_completion_contract.py` | 5e9c74d |
| `subscribe_completion/files.json` | `GET /subscribe/files/{subscribe_id}` 7 组场景（41 次请求）：访问范围、无效订阅、分集与剧集组、下载记录、媒体库文件、媒体服务器条目与识别失败的回退；记录状态码、响应体与对外查询 | 同上 | 5e9c74d |
| `subscribe_refresh/schedule.json` | 站点每日时间片 22 组（多个时区，含夏令时切换日）、损坏快照的恢复 7 组与站点排程 916 步（工单 #81）：到期与合并、成功与失败的冷却、延后、匹配间隔、跨日与重启；记录每步结果、快照与下一次到期 | 本仓 `export_subscribe_refresh_contract.py` | 5e9c74d |
| `subscribe_refresh/rules.json` | 订阅刷新的纯规则 222 项：候选路由 36、识别前的裁剪 10、是否按订阅识别词重算 80、媒体身份复核 64、站点范围 20、附加过滤参数 12 | 同上 | 5e9c74d |
| `subscribe_refresh/match.json` | 真实 `SubscribeChain` 的共享候选匹配与刷新 42 个场景（55 步）：身份复核、识别词、洗版、过滤、站点范围、待确认下载、准入冲突、停止、手动、站点订阅模式与按时间片的自动刷新；记录是否出错、按次序的边界调用（含进度）、排程快照与四张表全部列；带 `deviation` 的 3 个场景是 Rust 版有意不照搬的行为 | 同上 | 5e9c74d |
| `subscribe_refresh/api.json` | `GET\|POST /subscribe/refresh` 24 次请求：媒体类型校验、权限与定时任务的启动参数 | 同上 | 5e9c74d |
| `subscribe_search/scan.json` | 真实 `SearchChain` 上的真实 `SearchScan` 71 个场景（117 轮，后一轮从前一轮的检查点恢复；364 份检查点、64 次提交）：续页、换词、时间片、站点推迟与长等待、下载冷却、票据重取、失去租约、旧格式与搜索条件变化（工单 #82）；站点、预算、识别与下载是替身 | 本仓 `export_subscribe_search_contract.py` | 5e9c74d |
| `subscribe_search/flow.json` | 真实队列、消费者与订阅链在一次性 PostgreSQL 上的 64 个场景（203 步）：定时、新增、手动与指定搜索，洗版，执行期间暂停、删除、取消与停机，站点与媒体库失败，长等待、冷却与准入冲突；记录每步结果、边界调用、日志与各表的变化 | 同上 | 5e9c74d |
| `subscribe_search/api.json` | `GET\|POST /subscribe/search`、`/subscribe/search/{subscribe_id}` 14 个场景（40 次请求）：参数校验、权限与归属、入队结果和写入的表 | 同上 | 5e9c74d |
| `subscribe_execution/rules.json` | 订阅搜索执行的纯规则 331 项（工单 #75）：站点退避时长 72、等待汇总与文案 42、进程内执行准入 19 步、检查点的公开资源地址 38、候选白名单 9 与载荷读写 4（格式 2、3）、任务状态投影 138、批次进度投影 9 | 本仓 `export_subscribe_execution_contract.py` | 5e9c74d |
| `subscribe_execution/repository.json` | 真实搜索队列、检查点、站点租约与站点预算在一次性库上的 35 个场景（426 步，时钟可推进）：入队合并、提权与延后、认领次序、租约到期与旧令牌、交还、推迟、取消、批次汇总、检查点版本与接管、过期清理、请求间隔、失败冷却与恢复、流控推迟；记录每步结果与四张表的全部列（只列有变化的表） | 同上 | 5e9c74d |
| `subscribe_execution/api.json` | `/api/v1/subscribe/execution/batches` 3 个接口与订阅列表附带执行状态的 5 组场景（61 次请求）：三种用户的可见范围、数量上下限与非法值、最近批次窗口、不存在与已结束的取消；记录状态码、集合响应头、响应体与四张表 | 同上 | 5e9c74d |
| `subscribe_activity/rules.json` | 订阅活动与治理日志的纯规则 262 项（工单 #78）：活动按队列终态收口 108，批次进度 17、直接搜索结果 4、匹配轮次汇总 5 与搜索轮次汇总 25 的文案和计数，pydantic 对 `datetime` 参数的宽松解析 103 | 本仓 `export_subscribe_activity_contract.py` | 5e9c74d |
| `subscribe_activity/repository.json` | 真实搜索队列与活动服务在一次性库上的 76 个场景（427 步，时钟可推进）：活动轮次 42 轮（拒绝、符合、提交与失败的计数和去重、站点累计、明细上限、推迟后恢复、旧记录、取消与异常），搜索返回后的收口 29 组，以及 `subscribe_execution/` 的全部队列场景在有订阅时的活动；记录 `subscribeactivity` 全部列、轮次开始时的内容、每个动作后的计数与收口结果 | 同上 | 5e9c74d |
| `subscribe_activity/api.json` | `/api/v1/subscribe/{subscription_id}/activity`、`/logs` 4 个接口的 12 组场景（192 次请求，9 条实时流共 23 段）：三种用户、订阅历史、分页与时间筛选、参数校验、日志原文与倒序、滚动备份归档、符号链接、实时流的首次写入、末尾行数与滚动；记录状态码、响应头与响应体（ZIP 记录条目） | 同上 | 5e9c74d |
| `search/rules.json` | 多站点搜索的纯规则（工单 #73）：分页收集器 100 组随机步骤、集号写法 8、标题匹配 1890（14 个媒体、45 个资源、3 种季集范围）、是否需要消歧 630、同名作品判别 1764、关键词 70、缺集范围与目标 126、站点关键词 135、站点选择 6、限流退避 144、跳过提示 9、页码 6、删除站点 35、规则组选择与过滤 128；媒体与资源均为合成 | 本仓 `export_search_contract.py` | 5e9c74d |
| `search/flows.json` | 真实 `SearchChain` 在站点、识别、配置、预算与活动替身上的 70 个场景：完整搜索 53（换词、翻页、插件资源、过滤、消歧、预算失败与推迟、进度事件）、逐页识别 7、逐页来源 10；记录结果、统计、进度与调用顺序，并发固定为 1（并发、取消与失败隔离由 Rust 测试覆盖）。Python 的 `meta_info` 省略从未赋值的字段并带内部标记 `_subtitle_flag`，Rust 固定输出全部字段，对拍忽略该标记，只允许多出空值（null、false、0、空串、空列表） | 同上 | 5e9c74d |
| `search_api/rules.json` | 搜索接口不涉及请求的规则 97 项（工单 #74）：上次搜索参数归一 29 与生成 8，手动分页来源标识的编码 5 与解码 27，影视详情补全的来源选择 9、查询条件 10 与合并 9 | 本仓 `export_search_api_contract.py` | 5e9c74d |
| `search_api/stream.json` | 真实 `_stream_search_events` 在虚拟时钟上的 25 组事件流：合并窗口、数量上限、整体替换拆批、心跳、完成事件去重、出错；记录每帧的时刻与内容 | 同上 | 5e9c74d |
| `search_api/api.json` | `/api/v1/search` 6 个接口的 39 组场景（327 次请求）：凭据与权限、参数组合与校验失败、各来源的媒体标识、规则过滤与换词、无结果与站点失败、完整事件序列、手动分页与续页、上次搜索（全局与按用户）、并发搜索的缓存覆盖次序、客户端断开；记录状态码、响应头、响应体或事件，以及站点、识别与插件调用 | 同上 | 5e9c74d |
| `search_api/supplement.json` | 搜索前的影视详情补全 11 个场景（14 次调用、65 次请求）：真实 `MediaChain` 与 TMDB、豆瓣模块经本地模拟网络，格式同 `recognition/scenarios.json` | 同上 | 5e9c74d |
| `monitor/units.json` | 目录监控纯规则 180 项：常量 33、默认配置 8、快照对比 19 与轮询间隔 12、快照保存 14（游标、固定游标、保存文本）/读取 15（别名回退、损坏内容）/重置 4、重扫轮次解析 16、默认过滤 26、候选路径 4 组、蓝光路径 11、目录媒体类型 4、下载目录与存储身份 3、优化建议 4、监控模式决策 7 | 本仓 `export_monitor_contract.py` | 4a7a361 |
| `monitor/dispatcher.json` | `TransferDispatcher` 9 个场景、72 步：去重（TTL 与 LRU 淘汰）、临时文件与扩展名过滤、蓝光原盘折叠与临时文件检查、历史查重闸、整理异常与读取失败登记重试、重试上限放弃与队列上限、配置热更新；替身记录历史查询、整理提交与 `fsproxy` 调用 | 同上 | 4a7a361 |
| `monitor/poller.json` | `RemotePoller` 5 个场景、29 步：首轮基线、增量新增/修改、首轮部分失败、部分失败固定游标、基线读取失败、连续失败告警与恢复、强制全量扫描与基线合并；记录快照调用参数与保存文本 | 同上 | 4a7a361 |
| `monitor/watcher.json` | `LocalDirectoryWatcher` 在临时目录上 5 个场景、82 步（变化派发、整体移入目录的展开与延迟重扫、重扫去重与队列上限、文件稳定性队列与长时间不稳定告警）及 4 个退避重启场景（快速模式回退、退避序列、停止） | 同上 | 4a7a361 |
| `monitor/monitor.json` | `Monitor` 门面 5 个场景、58 步：启动计划（去重、媒体库子目录、网络文件系统轮询、远程轮询任务与间隔）、健康检查（退避重启告警与补偿扫描、静默失效与线程退出重建、启动失败退避重试）、挂载隔离与探测恢复、事件处理与单文件放弃告警、停机；监控线程、挂载探测与存储快照为替身 | 同上 | 4a7a361 |
| `transfer_followup/aiqueue.json` | 整理失败 AI 队列 8 个场景、103 步：真实 `TransferAiQueueService`、`TransactionalTransferAiQueueRepository` 与整理历史仓储在一次性库上执行入队（拒绝、幂等、接管校验、手动重新加入、结算版本变化后重新激活）、列表（状态、游标、上下文与剩余重试预算）、认领（租约冲突、过期计次、转人工、任务不可接管时结为 `superseded`、身份修正授权）与回写（令牌校验、幂等重放、skip/manual、replan 接受与拒绝及计次上限）；持久任务端口为替身；记录每步结果或错误、替身调用、令牌序列与 `transferaiqueue`、`outboxmessage` 全部行（含 webhook 载荷原文） | 本仓 `export_transfer_followup_contract.py` | 4a7a361 |
| `transfer_followup/api.json` | `/api/v1/transfer/ai-queue` 列表、认领、回写 3 个场景（46 个请求）：状态筛选与未知状态、游标与条数、查询/路径/请求体校验（长度、格式、字面量、枚举、多余字段、模型校验器、空体与非法 JSON）、权限、404/409 映射、重放与 replan 拒绝；记录状态码、响应体、替身调用、令牌序列与执行后的两张表 | 同上 | 4a7a361 |
| `transfer_followup/notifications.json` | 整理通知 104 例：失败阶段标签（12）、失败文案（8）、失败通知渲染（9）、失败通知按钮（10）、失败消息（9）、按钮回调解析（12）、失败自动入队资格（19）、失败通知快照（4）、成功与失败分组键（7）、成功通知合并（7）、聚合器操作序列与发送记录（7，虚拟事件循环，含损坏的循环） | 同上 | 4a7a361 |
| `transfer_followup/outbox.json` | 整理 Outbox 主题 40 例：`transfer.*` 父主题展开（18：6 个父主题 × 3 种处理器与 webhook 组合，逐处理器子意图与整理失败 webhook 意图的载荷原文）、`transfer_failed_webhook_data`（6）、`webhook.delivery` 投递（16：8 种配置与应答——未配置或空白地址、地址与密钥去空白、空白密钥、2xx/3xx/5xx、超时与连接错误——乘 2 个载荷，记录签名请求头、正文与结果）；另记已登记主题清单 | 同上 | 4a7a361 |
| `transfer_followup/results.json` | 整理终态 `transfer.*` 结果事件 31 例（23 例登记事件）：输入取自 `transfer_execution/scenarios.json` 每次已结算的执行回合（冻结计划、源文件、整理结果、覆盖裁定与结算回执，`<ROOT>` 换成 `/srv/mp48`、`<masked>` 换成固定值），另有 11 个变体（字幕、音轨、非媒体、无扩展名、无目标文件、目录源不是蓝光目录）；真实 `restore_planned_task`、`_durable_transfer_event`、`_transfer_result_payload`、`transfer_result_event_key` 与 `snapshot_transfer_result` 给出主题、事件键与载荷原文 | 同上 | 4a7a361 |
| `qbittorrent/scenarios.json`、`module.json` | qBittorrent 下载器：真实 `qbittorrent-api` 与 MoviePilot 封装驱动本地模拟 WebUI（4.6.7/API 2.9.3、5.0.5/2.11.2、5.2.1/2.15.1 三种形态）。客户端 34 个场景（登录与会话过期重登、API 密钥、认证失败、不可达主机、5xx 重试、添加链接/文件/Cookie、查询、控制、标签清理与查找、文件），模块 4 个场景（按 `Downloaders` 初始化、任务投影与路径映射、可整理筛选、`test`）；共 335 次请求的请求/应答原文、各步结果与等待秒数；固定测试凭据 `admin`/`test-password` | 本仓 `export_qbittorrent_contract.py` | 4a7a361 |
| `qbittorrent/units.json` | `parse_address`（12）、站点 Cookie 拆分（18）、任务状态归一（24）、查询状态归一（20）、路径映射（10 + 5）、`format_compact_size`（20）、`format_duration`（12）、添加结果解析（14） | 同上 | 4a7a361 |
| `notify/wechat/crypto.json` | 企业微信回调加解密向量：签名（5）、PKCS#7（6）、加密（5，注入随机前缀）、解密（12）、URL 验证（4）、非法密钥（5） | 本仓 `export_notify_contract.py` | 4a7a361 |
| `notify/wechat/client.json` | 企业微信自建应用客户端 26 个场景、84 个请求：令牌获取与缓存过期、文本/图文/原生图片/文件发送、errcode 重试、素材下载、菜单 | 同上 | 4a7a361 |
| `notify/wechat/parse.json` | 37 个回调解析场景：应用模式加密 XML（验签、解密、事件、图片、语音、管理员命令）与智能机器人 JSON 回调 | 同上 | 4a7a361 |
| `notify/telegram/client.json` | Telegram 客户端 35 个场景、105 个请求：MarkdownV2/HTML/纯文本、按钮、海报与降级、长消息分块、429 冷却、话题与会话映射、文件、命令、更新处理；附 `standardize` 对照表（`markdown`） | 同上 | 4a7a361 |
| `notify/telegram/parse.json` | 25 个入站解析场景：消息、按钮回调、实体链接、附件、管理员与白名单 | 同上 | 4a7a361 |
| `notify/wechatclawbot/client.json` | 微信 ClawBot（iLink）22 个场景、97 个请求：报文候选回退、媒体上传与 AES-128-ECB 加密、二维码登录、轮询解析、附件下载解密、目标选择 | 同上 | 4a7a361 |
| `notify/wechatclawbot/parse.json` | 3 个入站解析场景（17 步）：去重、管理员命令、附件规整 | 同上 | 4a7a361 |
| `config_write/api.json` | 系统设置、识别词与过滤规则的写入接口（工单 #85）：真实 FastAPI 应用在一次性 PostgreSQL 与临时 `app.env` 上的 28 个场景、266 个请求（14 个接口，含权限与请求体校验），逐请求记录状态码、响应体、发布的 `ConfigChanged`、`app.env` 全文、`systemconfig`、订阅的规则组引用与订阅活动 | `export_config_write_contract.py` | 5e9c74d |
| `config_write/schema.json`、`values.json` | 写入时按类型校验的 26 个系统配置键的结构，及真实校验器在 170 个取值上的结果（规范化后的值或错误文本） | 同上 | 5e9c74d |
| `system_ops/logs.json` | 日志、进度与重启接口（工单 #92）的 14 组场景（201 步）：倒序全文、文件名限制（穿越、绝对路径、编码、符号链接、非日志文件）、权限与参数、归档、末尾记录的级别与关键字筛选和长度上限、实时跟随（半行、滚动、截断、大文件）、进度快照、重启端口的三种结果 | `export_system_ops_contract.py` | 5e9c74d |
| `system_ops/host.json` | `/dashboard/processes` 与 `/dashboard/network2` 在合成 `procfs` 上的 12 例：状态、内存与运行时长、名称补全，流量求和、回绕、网卡增减与读取失败 | 同上 | 5e9c74d |
| `system_ops/modules.json` | `/system/moduletest/{moduleid}` 的 86 例：豆瓣、Fanart、TMDB 的各种状态码，目录与存储检查，五类服务的可用、不可用、初始化失败与没有实例，未启用、不移植与未知模块 | 同上 | 5e9c74d |
| `diagnosis/nettest.json` | 网络测试（工单 #93）：35 份配置下的完整目标目录、28 个展示地址、57 个重定向地址的判定、50 次测试的请求序列与结果（错误码、限流、正文核对、重定向次数与方法、代理、旧地址参数、未登记目标），以及 4 种请求实际发出的请求头 | `export_diagnosis_contract.py` | 5e9c74d |
| `diagnosis/doctor.json` | 系统自检（工单 #93）的 83 例：日志分类、时间范围、去重与遮盖，令牌（含 `--fix`）、端口与代理，数据库配置与端口探测，备份，前端目录，宿主模块，容器入口，端口监听进程；另有 8 份报告的结构、文本与退出码 | 同上 | 5e9c74d |
| `precheck/rules.json` | 切换前检查（工单 #109）用来核对判断的例子：144 条识别词与 118 条过滤正则在 6 个标题上的真实结果，40 份命名模板与 15 份通知模板在一部电影、一集电视剧上的真实渲染结果；包括 Python 能用而 Rust 不能用、两边都能用而结果不同的写法 | `export_precheck_contract.py` | 5e9c74d |
| `api_docs/pages.json` | 四个接口文档路由（工单 #96）的 7 个场景、60 个请求：开关打开、关闭与来回切换，查询参数、方法不符与结尾斜杠，中文与含标记的项目名 | `export_api_docs_contract.py` | 5e9c74d |
| `api_docs/document.json` | 开关打开时 `/api/v1/openapi.json` 的完整内容（340 个接口），保持 Python 输出的键顺序 | 同上 | 5e9c74d |
| `api_docs/requests.json` | 340 个接口在没有凭据、凭据无效时的响应，以及按接口描述逐处改坏参数与请求体所得的 2583 条校验结果 | 同上 | 5e9c74d |
| `api_docs/schema.json` | 请求体模型 `MediaInfo` 与 `TransferRegistrationAudit` 的校验结构，Rust 在运行时按它校验 | 同上 | 5e9c74d |
| `message/units.json` | 消息通知（工单 #87）：真实的模板渲染 49 例（默认模板、自定义、坏模板与原始对象）、发送时段 23 组配置（跨午夜、坏数据）、按开关路由 224 例、通知开关 9 组、三个渠道的筛选与发送目标 94 例、Telegram 正文转换 17 例、网页实时消息 4 组；渠道客户端是记录器，时钟固定 | `export_message_contract.py` | 5e9c74d |
| `message/api.json` | 消息历史、通知中心与渠道管理的 6 个接口（工单 #87）：一次性 PostgreSQL 上的 20 个场景、101 个请求（权限、分页、可见范围、清理时间的新旧格式、渠道配置的规整与校验、改名后登录缓存的迁移、管理动作的错误路径），逐请求记录响应、`ConfigChanged`、系统配置与登录缓存；联网的管理动作不在契约里，由 Rust 测试用本机替身验证 | 同上 | 5e9c74d |
| `interaction/dialogs.json` | 聊天交互（工单 #88）：真实的消息链、媒体交互、`/sites` 与 `/subscribes`、整理交互和命令在四个渠道（Telegram、企业微信、微信 `ClawBot`、网页）上的 151 组对话、697 步（申请与关联码、权限、搜索订阅下载、按钮与翻页、会话过期与他人的会话、命令），逐步记录发出的消息、业务动作与事件；业务动作、授权与消息出口是记录器 | `export_interaction_contract.py` | 5e9c74d |
| `interaction/titles.json` | 片名判断 67 条、按钮回调数据解析 22 条、命令清单与渠道菜单；重启记录的位置与文件内容（十六进制），以及之后两次启动各自发出的通知 | 同上 | 5e9c74d |
| `interaction/api.json` | `/message/`、`/message/web`、`/message/commands`、`/message/commands/run` 与 `/webhook/` 的 7 个接口、60 个请求（工单 #88）：企业微信回调地址校验、令牌与权限、网页消息的文本与图片、命令执行与校验错误、媒体服务器回调的表单与参数；消息链与回调链是记录器，记录交给它们的内容 | 同上 | 5e9c74d |
| `user/schema.json` | 用户管理与渠道授权（工单 #86）：5 个请求体模型的 JSON Schema，渠道成员的能力清单、支持的渠道、需要能力的操作与公开操作 | `export_user_contract.py` | 5e9c74d |
| `user/api.json` | 用户写接口 7 个与 `/authorization` 4 个（工单 #86）：一次性 PostgreSQL 上的 14 个场景、161 个请求与 115 次授权服务调用（权限、请求校验、最后一个超级管理员、头像、个人配置、申请、审批、关联码、渠道停用与账号变更的影响），逐步记录响应或错误、私发的消息与各数据表的变化；时钟固定，密码哈希与关联码不写入 | 同上 | 5e9c74d |
| `mcp/keys_schema.json`、`keys.json` | 个人 MCP 密钥与 MCP 请求体（工单 #95）：请求体的 JSON Schema；一次性 PostgreSQL 上的 7 个场景、137 个请求（创建、查看、吊销、管理员审计、权限与校验错误），逐步记录响应与数据表变化；密钥、编号与时钟是固定的合成值 | `export_mcp_contract.py` | 5e9c74d |
| `mcp/catalog.json`、`api_schema.json` | MCP 的操作目录与参数合同（工单 #95），编译进 `mp-mcp`：184 个业务操作的接口、级别、影响、恢复方式与确认要求，9 个工具，45 个服务动作；`api_schema.json` 的 `schema` 是 Python 由业务 OpenAPI 生成的输入合同原文。`mp-mcp` 按 `src/catalog.rs` 的名单去掉 18 个 | 同上 | 5e9c74d |
| `mcp/core.json` | MCP 的策略与处理规则（工单 #95）：网页权限 192 例、参数校验 1061 例、按级别与权限裁剪的合同、确认令牌（固定密钥与时钟）、脱敏 2377 例、结果封装与截断 79 例 | 同上 | 5e9c74d |
| `mcp/protocol.json` | MCP 协议（工单 #95）：真实的 `/mcp` 处理函数，35 组 725 个 JSON-RPC 请求（协议版本、批量与非法请求、目录、确认、限流、资料检索、资源、各主体的权限）和 6 个主体的 228 个 REST 请求；业务接口、资料服务与服务工具是记录器，长文本以 `{字符:次数}` 与摘要表示 | 同上 | 5e9c74d |
| `mcp/database.json` | 数据库工具（工单 #95）：SQL 词法判断 63 例，一次性 PostgreSQL 上的 53 步执行（列类型、行数上限、写入、凭据表、错误）；Python 只把 `systemconfig` 当作凭据表，Rust 版的名单更长（工单 #114），拒绝说明的差异列在 `tests/database_contract.rs`，工具说明的改写列在 `src/catalog.rs` 的 `REWORDED` | 同上 | 5e9c74d |
| `mcp/services.json` | 下载器与媒体服务器工具（工单 #95）：真实脚本 `mp-downloader.py`、`mp-mediaserver.py` 对本地模拟服务的 122 与 81 个用例，含请求与应答原文；只有合成的地址与凭据 | 同上 | 5e9c74d |
| `mcp/resources.json` | 只读资源（工单 #95）：Python 的列出与读取规则对着 `crates/mp-mcp/resources` 运行，31 个条目与 86 个地址（含路径穿越、编码与大小写变体）；资源本身由 `export_mcp_resources.py` 生成，删改逐条列在 `scripts/mcp_cases/resource_edits.py` | 同上 | 5e9c74d |
| `plugin/scenarios.json` | 内置插件（工单 #98）：Python 真实的插件运行时、事件总线、命令与调度器加载 4 个合成插件，一次性 PostgreSQL 上的 15 个场景、221 步（22 个接口、插件自带接口、事件、定时任务、命令、认证等级变化），逐步记录响应与运行中的实例、定时任务、命令、通知、系统消息和数据表的变化 | `export_plugin_contract.py` | 5e9c74d |
| `download_tag/scenarios.json` | 下载任务分类与标签（工单 #99）：真实的 `DownloadSiteTag` 插件（jxxghp/MoviePilot-Plugins 234c794，3.3.1 版）接到有状态的模拟 qBittorrent，32 个场景逐步记录发出的 162 个请求、识别调用和最后的任务、标签、分类、配置与数据 | `export_download_tag_contract.py` | 5e9c74d |
| `download_tag/config.json` | 同一插件的登记信息、13 组配置的解析结果与定时服务、17 段 Tracker 映射、识别缓存键与配置表单 | `export_download_tag_contract.py` | 5e9c74d |
| `downloader_helper/scenarios.json` | 下载器助手（工单 #102）：真实的 `DownloaderHelper` 插件（hotlcc/MoviePilot-Plugins-Third 62f573e，4.0.9 版）接到有状态的模拟 qBittorrent 与临时目录里的数据文件，42 个场景、54 步，逐步记录 79 个修改任务的请求与通知，以及最后的任务、数据文件与配置 | `export_downloader_helper_contract.py` | 5e9c74d |
| `downloader_helper/config.json` | 同一插件的登记信息、13 组配置的启用状态、定时服务与写回结果、14 段 Tracker 映射、配置表单，6 组仪表盘 | `export_downloader_helper_contract.py` | 5e9c74d |
| `episode_group/scenarios.json` | TMDB 剧集组刮削（工单 #103）：真实的 `EpisodeGroupMeta` 插件（jxxghp/MoviePilot-Plugins 234c794，3.2.5 版）与真实的 Emby 客户端接到有状态的模拟 Emby，79 个场景、93 步，逐步记录对 Emby 的请求与内容、下载的图片、分集条目、媒体目录里的文件、插件数据、通知、系统消息与接口应答 | `export_episode_group_contract.py` | 5e9c74d |
| `episode_group/config.json` | 同一插件的登记信息、自带接口、13 组配置的解析结果、8 种旧数据的迁移、6 种数据的数据页、5 段去抖过程与配置表单 | 同上 | 5e9c74d |
| `plugin_identifiers/scenarios.json` | 识别词同步两件插件（工单 #101）：Python 真实的插件运行时加载原 `RemoteIdentifiers` 2.4.1 与 `USyncIdentifiers` 1.0.0，31 个场景、100 步（定时更新、立即运行、下载失败、订阅事件、改配置，以及 15 个原插件会出错的场景），逐步记录全局识别词、插件数据、配置与收到的请求；另有登记信息与表单 | `export_plugin_identifiers_contract.py` | 5e9c74d |
| `signin/scenarios.json` | 站点自动签到（工单 #105）：Python 真实的插件运行时加载官方 `AutoSignIn` 3.0.20（jxxghp/MoviePilot-Plugins 234c794），80 个场景、124 步（通用签到、六个专用签到、登录组、API 检测、浏览器仿真、历史接续、重试、时段、命令、接口、删除站点）。站点自动更新（`SiteRefresh`）已去掉（#118），它的 11 个场景随之删除，其余没有改动，另有页面判断、失败归类与周期写法的样例；`old` 是所有者现用的 `AutoSignIn` 2.6.1（thsrite/MoviePilot-Plugins becff73）：它留下的配置、当天历史与按日明细，以及它读回 3.0.20 写下的配置与数据 |
| `site_statistic/scenarios.json` | 站点数据统计（工单 #104）：Python 真实的插件运行时加载原 `SiteStatistic` 1.9.7（jxxghp/MoviePilot-Plugins 234c794），读一次性 PostgreSQL 里的 `siteuserdata`，30 个场景、149 步（零值、缺项、停用与删除的站点、跨零点、只有一天、往前找读数、疑似舍入的 PB 读数、单位边界、重复事件、旧配置、单站刷新接口，以及 6 个原插件结果不对的场景），逐步记录数据页、仪表盘、通知、接口应答、插件数据与配置；另有登记信息与表单 | `export_site_statistic_contract.py` | 5e9c74d |
| `subscribe_group/scenarios.json` | 订阅规则自动填充（工单 #100）：真实的 `SubscribeGroup` 插件（thsrite/MoviePilot-Plugins becff73，3.0.0 版）在一次性 PostgreSQL 上的 49 个场景、54 步，逐步记录事件之后的订阅字段、操作历史、已处理标记与识别调用；下载事件的识别信息由真实 `MetaInfo` 得出 | `export_subscribe_group_contract.py` | 5e9c74d |
| `subscribe_group/config.json` | 同一插件的登记信息、13 组配置的解析结果与清理开关、55 段识别文字到规则的换算、4 种历史的数据页与配置表单 | 同上 | 5e9c74d |
| `emby/scenarios.json`、`module.json` | Emby 媒体服务器：真实 `app/modules/emby` 驱动本地模拟 Emby。客户端 30 个场景（初始化与用户解析、管理员回退、重连、服务器 ID 回退路径、配置缺失、不可达主机、API 密钥错误、用户认证、媒体库与同步库过滤、电影搜索、条目详情与投影、剧集季集的「查询失败」与「未找到」两类结果、缓存 ID 失效重搜、媒体库条目分页与递归、继续观看与最近入库、远程与外网图片、刷新、15 种 Webhook 报文与 6 种异常报文、自定义请求），模块 7 个场景（按 `MediaServers` 初始化与初始化错误、`media_exists`、统计、`mediaserver_*`、Webhook 路由、`test`、`scheduler_job`、用户认证与拦截）；共 417 次请求的请求/应答原文与 296 步结果；固定测试凭据 API 密钥 `emby-test-api-key-0000` | 本仓 `export_emby_contract.py` | 4a7a361 |
| `emby/units.json` | `format_emby_item`（30）、`from_provider_ids`（15）、`is_compatible`（10）、`emby_episode_numbers`（14）、`emby_query_params`（7）、`emby_latest_watch_state`（10）、`standardize_base_url`（7）、`MediaServerConf` 校验（17） | 同上 | 4a7a361 |
| `torrent/rules.json` | 种子获取与解析纯规则（工单 #53）：17 个种子样本的 `get_fileinfo_from_torrent_content`、`download_hashes`（v1/v2/混合、截断、尾随垃圾、HTML、磁力）与 `is_magnet_link`，磁力文本哈希 8、`resource_identity` 12、`is_expiring_download_url` 8、`rate_limit_cooldown` 14、`torrent_rate_limit_error` 11、首次下载确认页识别与表单解析 14、`resolve_site_user_agent` 8、`_credential_origin` 14、换票缓存键 `_indirect_torrent_cache_key` 5；`app/domain/torrent.py` 的 `episode_selection_for_context` 8、`select_torrent_files` 12、`select_episode_files` 5、`ConfirmedSelection` 读取 16 与记录 5、`decide_existing_task` 14、`confirmed_target_files` 6 | 本仓 `export_torrent_contract.py` | 4a7a361 |
| `torrent/download.json` | 真实 `TorrentHelper.download_torrent` 驱动脚本化的模拟站点（`pt.example`、`cdn.example`）38 个场景：磁力地址、缓存命中与损坏、代理、同来源/跨来源重定向（凭据与 Referer 移除）、重定向到磁力、缺目标/环路/非法目标/内嵌账号/超过上限、正文磁力、JSON 与 429 限流、空内容、404 记忆无效地址、瞬时失败与传输错误重试（退避 1、2 秒）、签名地址不重试、HTML 重试后记为无效、首次下载确认页（提交、303 跳转、跨来源 307 拒绝、无表单与提交后的各种失败）、站点冷却；记录每个请求（方法、地址、Cookie、UA、Referer、是否代理、表单）、站点额度、限流记录、退避、无效地址、缓存写入与结果 | 同上 | 4a7a361 |
| `indexer_spider/search.json` | 通用站点爬虫 `SiteSpider` 的搜索与浏览地址（工单 #62）：53 组站点配置与请求（关键词、批量与分隔符、IMDb 搜索区域与 `imdbid_format`、NexusPHP `catN`、TTG 分类字段、重复 `cat[]` 参数与分类项附加参数、媒体类型专用路径与回退、浏览路径与起始页、翻页拼接、路径占位符与转义、未知占位符报错、站点媒体类型冲突、无域名或无搜索配置）；记录能否搜索、地址、本地分页偏移、单页数量与按请求类型标注 | 本仓 `export_indexer_spider_contract.py` | 5e9c74d |
| `indexer_spider/parse.json` | `SiteSpider.parse` 在合成站点配置与 HTML/RSS 样本上的结果（47 组）：NexusPHP 通用模板整页（促销倍率、H&R、标签、分类、发生时间单元格、相对时间不入发布时间）、上游 moviepilot-rust 测试样例、过滤器与模板、登录与权限提示页、XML 声明、无服务端页码的本地分页窗口、RSS；每组同时记录生产路径（Rust 扩展 0.3.16，编译不了配置时回退 PyQuery，`backend` 标明）与纯 Python 回退的结果，其中 9 组用了 jQuery 伪类、生产路径走 PyQuery | 同上 | 5e9c74d |
| `indexer_spider/hdwing.json` | HDWinG 促销补全的纯函数：CSRF 令牌 5、Turnstile 门控 5、占位符 3、促销片段净化 11、接口载荷 7、回填 3；`_describe_unusable_response` 6 | 同上 | 5e9c74d |

每个 JSON 文件自带元数据（openapi.json 在 `x-moviepilot-export`，其余在 `meta`）：生成脚本、git sha、Python 版本和关键依赖版本，不含时间戳，键稳定排序；同一提交重复导出逐字节一致。字段说明见各文件的 `fields`/`meta_fields`/`result_fields` 和 Python 仓 `docs/development-setup.md` §6.4。

c67684a 与 00a69a6 之间只加了结构基线脚本、一个清理迁移和 `McpApiKey.operations` 的 ORM 声明顺序，不影响 OpenAPI 与识别、过滤结果。

## 对拍时要注意

- **识别**：以 `results.production` 为准（生产环境用 moviepilot-rust 扩展，Python 回退只作参照）。两后端在 `test_calls` 有 27 例、`custom_words` 有 1 例分歧（带括号的动画电影类型、个别英文名、EAC3 5.1 音频、AVC-8bit 视频编码、`{[...;s=0]}` 识别词的总季数等），Rust 版要按生产结果实现；`semantic_mocks` 标记的 3 例换了 anitopy 替身，不参与比对。
- **过滤**：Python 回退（pyparsing）把整体加括号的层级（如 `(1080P)`）误判为未知规则，生产后端结果正确；`rule_parse` 中 4 例规整后的语义分歧都属于这种情况。只配 tmdb 条件的规则在没有媒体信息时会匹配所有样本，两后端一致，按现状保留。
- **通用站点解析**（`indexer_spider/`）：以 `expected`（生产路径）为准，`python` 只作参照。扩展路径（`backend = rust`）逐字段严格比较；扩展编译不了的配置（jQuery 伪类）生产走 PyQuery，Rust 版的选择器按 PyQuery 语义求值（下标、`tbody` 与 `.text()` 换行），字段取值规则沿用扩展，比较时去掉值为 `None` 的字段、数字按浮点比较，目前没有未登记的差异。两后端本身就有分歧（扩展省略空字段、倍率为浮点、`contents` 下标按折叠后的文本取等），Rust 版跟扩展。日期文本相对当前时间的过滤器（`date_en_elapsed_parse`、`now`）不进契约，只在单元测试里验证格式。
- **SSE**：实际 6 个端点（计划原写 8 个），见 `routes.json` 的 `summary`。
- **结构**：`baseline.sql` 不含数据，回放后的库 `alembic_version` 为空；Rust 版全新安装时另写 `alembic_version` 和初始数据，接管规则见根目录 README「数据库接管」（#25）。所有者可用 `schema_baseline.py dump --against baseline.sql` 在生产库副本上自查。

- **配置**：随机令牌在导出时替换为 `<token_urlsafe:N>`，临时目录替换为 `<tmp>`。`TMDB_API_KEY`、`FANART_API_KEY` 的默认值是上游内置的公共接口密钥，按所有者决定原样收录，与 Python 版一致。
- **日志**：时间取自注入的固定时刻，调用来源按场景注入（Rust 侧取源文件名，见 `mp-log` 文档）。文件日志的毫秒沿用 Python 的浮点截断（`.007` 秒记为 `,006`），控制台按 Python 3.14 `LogRecord` 计算（`.999999999` 秒记为下一秒 `,000`）。
- **运行时**：`outbox/store.json` 需要可建库的 PostgreSQL（`--pg-url`），脚本建删 `{前缀}_export_*` 一次性库，不碰其他库。
  `fsworker/protocol.json` 的输出行已规范化：根目录写成 `<root>`，设备号、inode、ctime 置零，目录与符号链接的时间和大小置零
  （Rust 测试做同样的规范化）。cron 序列在夏令时空档里 Python 返回“虚构”的墙上时间，Rust 测试按瞬时比较。
- **TMDB/Fanart**：素材 `scripts/fixtures/tmdb_fanart_material.json` 是用上游内置公共密钥从公开只读接口抓取的少量原始响应；
  录制中的密钥一律是假值 `00000000000000000000000000000000`（Fanart 换 Key 场景另用 `1111…`）。Rust 回放（`crates/mp-media/tests/contract.rs`）
  只归一化 Fanart 请求的 `user-agent`（Python 是 httpx 默认 UA，mp-http 不发默认 UA）。繁简转换按 `units.json` 的 `zhconv` 表注入（见 `mp-media` 文档的许可证说明）。
  限流场景的重置时间取相对值，导出与回放都在发送响应时按当前时间计算。
- **豆瓣**（`douban/`）：素材 `scripts/fixtures/douban_material.json` 是用 Python 源码中的公开应用标识从公开只读接口抓取的少量原始响应
  （抓取 10 次、收录 8 个并裁剪；电视剧详情与演职员、IMDb 查询、人物作品等是脚本内的合成数据）。录制中的应用标识一律是假值（`apiKey` 为 `0000…`，`apikey` 为 `1111…`），
  公开标识本身只以 SHA-256 记在 `units.json` 的常量里；签名密钥是 Frodo 客户端公开常量，签名随假值与固定 `_ts` 一起录制。
  导出时 `random.choice` 换成按场景从 0 开始的轮换、重试等待只记录不等待、限流等待消息里的秒数写成 `<wait>`。
  Rust 回放（`crates/mp-media/tests/douban_contract.rs`）逐字段比对请求（`test` 场景的请求头除外：Python 走同步 `requests`），
  `MediaInfo` 投影属于 #36，只比对其中的 `douban_info` 与季信息。
- **识别链**（`recognition/`）：复用 `tmdb_fanart_material.json` 与 `douban_material.json` 素材，共享服务是脚本内的模拟应答，**从不连接真实共享服务**；用户标识固定为 `ffff…`（64 位），密钥均为假值。结果是 Python `MediaInfo.to_dict()`（含 `detail_link`、`title_year`，TMDB 结果另有动态属性 `recognize_cache_hit`）。请求头里等于 `settings.USER_AGENT` 的 UA 写成 `<user_agent>`（含本机内核版本），httpx 默认 UA 写成 `<httpx-default>`；Rust 回放（`crates/mp-recognize/tests/contract.rs`）把配置的 UA 写成同一占位符，`<httpx-default>` 对应不发 UA，其余请求字段与请求体逐字节比对。缓存只比较键与值（过期时间不比较）。
- **qBittorrent**：模拟服务按录制顺序应答；Rust 回放只比对 `Host`、`Authorization`、`Cookie`、`Content-Type`、`Content-Length` 五个请求头（User-Agent、Accept 等由各自 HTTP 库决定，见 `mp-downloader` 文档），请求体逐字节比对（分隔符换回 `<boundary>`）。等待秒数记录而不真正等待。
- **Emby**：模拟服务只监听 `127.0.0.1`，不连任何真实 Emby；API 密钥、访问令牌与密码都是固定测试值。Rust 回放按录制顺序应答，只比对 `Host`、`Content-Type`、`Content-Length`、`X-Emby-Authorization` 四个请求头（Python 的 `python-urllib3` User-Agent 不录制，见 `mp-mediaserver` 文档），查询串与请求体逐字节比对。
- **存储**（`storage/`）：目录树建在临时目录，路径里的根目录写成 `<root>`，不能按 UTF-8 编码的路径与内容写成 `{"fs_hex": ...}`；文件默认修改时间固定为
  `1700000000.123456789`，未指定的目录为 `1600000000`。`api.json` 的文件项里目录的 `modify_time`、`change_time_ns` 与 `fileid` 随环境变化，写成
  `<mtime>`、`<ctime>`、`<fileid>`（Rust 回放做同样的规范化）；接口导出时关闭了 `fsworker` 代理，鉴权依赖换成按请求头选择的固定用户
  （超级用户、带 `manage` 权限的管理用户、普通用户），系统配置用内存仓库。递归改名遇到媒体文件的情形由 `naming/api.json` 覆盖（#42）。
- **命名**（`naming/`）：导出进程按启动组合根装配识别（无自定义识别规则，媒体扩展名取运行期设置，使用 Rust 识别加速器），主机名固定为
  `contract-host`，磁盘拓扑换成“首段路径相同即同盘”。模板结果按 jinja2 记录；Rust 用 minijinja 渲染（`crates/mp-naming`），回放
  （`crates/mp-naming/tests/contract.rs`）要求成功结果逐字相同、Python 报错时 Rust 也报错，未知过滤器/测试与路径类错误的文案必须一致；
  已知差异（`%` 运算、对未定义变量切片、`~` 拼接 `None`/布尔）标记在测试里并断言仍然不同。`api.json` 的识别链、TMDB 集信息与认证是替身，
  Rust 回放（`crates/mp-api/tests/transfer_http.rs`）注入同样的桩识别服务，比对响应与桩的调用记录；路径里的临时根目录写成 `<root>`。
  递归改名按文件系统的枚举顺序处理文件（Python 与 Rust 相同，顺序随文件系统而变），回放把调用按文件分组、按路径排序后比较。
- **二级分类**（`classification/`）：时钟固定（接口场景另有固定的 `now`），哈希与排序都按稳定顺序。`chain.json` 复用 `recognition/` 的导出子进程与素材，
  把识别链的 `classification_service` 换成真实的分类执行服务；补充 provider 走 Python TMDB 同步客户端（requests，不发 `Accept`），Rust 回放
  （`crates/mp-classify/tests/chain.rs`）复用异步客户端，库默认的 `Accept` 不比较，告警只比较 ` error=` 之前的部分。`api.json` 用一次性 PostgreSQL
  （`--pg-url`），鉴权依赖换成按请求头选择的固定用户，识别换成按来源与 ID 查表的桩；Rust 回放（`crates/mp-api/tests/classification_http.rs`）
  在临时库上按场景写入系统配置、历史记录与旧 `category.yaml`，比对响应、修订号响应头、桩的调用记录与执行后的 `MediaClassificationPolicy`。
- **刮削**（`scraping/`）：`chain.json` 复用 `recognition/` 的导出子进程与素材，另加图床（`image.tmdb.org`、`assets.fanart.tv`、`img*.doubanio.com`）
  路由；图片素材是 Pillow 按固定像素生成的 JPEG/PNG/WebP/GIF 与一段 SVG（`images`，base64），请求额外记录 `Referer`。场景的初始文件是 `tree`，执行后的
  目录树是 `final_tree`（路径相对临时根目录，消息里的根目录写成 `<root>`）。Rust 回放（`crates/mp-scrape/tests/chain.rs`）按目录枚举顺序刮削子项，
  请求按无序多重集合比较；库默认的 `Accept: */*` 与 Fanart 请求的 `python-urllib3` UA 不比较；WebP 转出的 PNG 只比较模式、尺寸与像素摘要
  （压缩字节随编码器不同）。其余文件按大小、SHA-256 与 NFO 原文比较。
- **整理历史**（`history/`）：两份文件都在一次性 PostgreSQL（`--pg-url`）上生成，时钟固定为 `2026-12-10T08:00:00+00:00`
  （`Asia/Shanghai`），历史 `date` 用本地时间格式，租约时间用 UTC 带微秒格式，AI 队列令牌按调用顺序写成 `tok-N`。种子行按列类型
  `CAST` 写入并重置序列，表快照把每列转成文本、列名排序、按 `id` 排序。`api.json` 的鉴权依赖换成按 `x-contract-user` 选择的固定用户
  （超级用户、`manage`、`search`、`discovery`），存储只用本地存储，路径里的临时根目录写成 `<ROOT>`，`modify_time` 与 `fileid` 写成
  `<masked>`（响应与表快照都做）。Python 按 `date DESC` 排序，同一时刻的行顺序由数据库决定，场景已避开同刻并列；Python ORM 对缺省键
  填 `{}`/`[]` 默认值，Rust 写入接口要求完整载荷，回放（`crates/mp-history/tests/repository_contract.rs`）按 ORM 默认值补齐。
  `transfer_replan` 场景（#46）的失败任务由 API 子进程用真实 `TransferPlanningInput`/`TransferPlanCheckpoint`/
  `TransferExecutionCheckpoint` 与 `build_transfer_operation_id` 展开（种子里的 `$replan` 规格，展开结果写回契约种子），覆盖接纳、
  人工身份授权、预算耗尽、失败阶段、检查点损坏/版本/指纹、步骤与执行检查点异常各分支；Python 清除原值非空的 JSON 列时写入 JSON
  `null`（`none_as_null=False`），表快照里为文本 `null`。接口回放在
  `crates/mp-api/tests/history_http.rs`，仓储回放另有认领租约与队列认领的并发测试。
- **整理准入与规划**（`transfer/`）：`admission.json`、`recovery.json`、`replay.json` 在一次性 PostgreSQL（`--pg-url`）上生成，
  时钟固定为 `2026-08-27T10:00:00+00:00`（`Asia/Shanghai`），每步可用 `at` 推进；第 n 次 `uuid4()` 为 `UUID(int=n)`（任务标识与租约令牌），
  `task_id_from` 强制下一次取指定任务的标识以覆盖唯一约束冲突。规划与回放在临时目录树上运行（文件内容为条目文本，修改时间固定为
  `1700000000`），文件系统代理关闭（直连模式，与 Rust 测试的 `FsProxy` 一致），主机名固定为 `contract-host`。路径中的临时根目录写成
  `<root>`；文件项的 `change_time_ns`、`fileid` 与目录的 `size` 随文件系统变化，写成 `<change_time_ns>`、`<fileid>`、`<dir_size>`；
  指纹按规范化后的载荷计算（表行中与载荷一致的输入指纹同样替换）。Rust 回放在 `crates/mp-transfer/tests/`：`models_contract.rs`、
  `admission_contract.rs`、`recovery_contract.rs`、`planning_contract.rs`、`replay_contract.rs`；回放事件比较时忽略任务元数据中值为
  `null` 的 `_explicit_episodes`（Python `to_dict` 在属性赋值过时才带该键，见 `mp-transfer` 的有意差异）。另有租约 CAS 并发与
  “规划中途被杀 → 重启”的回放测试（`lease_recovery.rs`）。
- **整理执行与结算**（`transfer_execution/`）：仓储、场景与接口在一次性 PostgreSQL（`--pg-url`）上生成，时钟固定为
  `2026-08-27T01:30:00+00:00`（`Asia/Shanghai`），失败重试预算 3 次，无插件（拦截与覆盖检查事件没有处理器），文件系统代理关闭。
  场景的临时根目录写成 `<ROOT>`，与根目录相关的 64 位十六进制按首次出现顺序写成 `<sha:N>`，覆盖暂存名里的哈希写成 `<hash>`，文件易变
  身份写成 `<masked>`，`attempt_token` 写成 `<attempt>`；`seed` 是执行前的表行，Rust 回放（`crates/mp-transfer-exec/tests/`）按它建同样的
  初始状态（重算与根目录相关的规划输入指纹），以同一规则规范化后整体比对。接口组的请求体里的操作标识在导出时展开为真实值；回放在
  `crates/mp-api/tests/transfer_review_http.rs`。另有不依赖契约的崩溃恢复验收（`crates/mp-transfer-exec/tests/crash_recovery.rs`）：
  在每个步骤边界与结算前杀死子进程，恢复后结果与一次跑完一致且不重复外部操作。
- **整理工作流**（`transfer_workflow/`）：`workflow.json` 在一次性 PostgreSQL（`--pg-url`）与临时目录树（文件修改时间固定为 `1767225600`）上
  生成，文件系统代理关闭，主机名固定为 `contract-host`；识别替身只按规范媒体标识返回固定结果，存储链直接调用 `FileManagerModule`，
  非递归列举结果固定为目录在前、同类按路径字节序（Python 本地存储按 `os.scandir` 枚举顺序返回，跨文件系统不确定；Rust 侧
  有意排序，见 `mp-transfer-flow` 文档），整理批次标识固定为 `batch-0`。路径中的临时根目录写成 `<root>`，文件项的 `change_time_ns`、`fileid` 与目录的 `size` 同 `transfer/`
  写成占位符。`jobs.json` 把作业视图的单调时钟换成可推进的固定值。Rust 回放在 `crates/mp-transfer-flow/tests/`：`units_contract.rs`、
  `jobs_contract.rs`、`workflow_contract.rs`；另有同步/后台队列/重启恢复/目录监控准入的端到端测试（`flow_e2e.rs`）与接口组合测试
  （`crates/mp-api/tests/transfer_queue_http.rs`，含 #48 结算钩子：`transfer.*` 结果事件、失败自动入 AI 队列与通知）。
- **整理后刮削**（`transfer_scrape/`）：目录树、存储与规范化同 `transfer_workflow/`，识别按文件名查表。仓储、作业视图、队列、租约、步骤执行与
  结算都是 Python 正式实现，只把成功通知聚合器的登记与释放、事件总线的发送换成记录器，因此记录的是真实的先后次序。`restart` 释放租约、
  丢弃内存状态并回放持久登记；`detached` 去掉任务的批次标识，用来固定“先全部入队再执行”的次序；`lose_leases` 清空本进程的租约登记。
  目标目录的时间写成占位符。照搬的 Python 行为：没有批次的作业只看最后一个任务，它失败或是字幕时不发事件；重启后已记录的刮削目标不恢复。
  Rust 回放在 `crates/mp-transfer-flow/tests/scrape_contract.rs`（载荷另验证能还原成刮削请求；停机丢弃批次也在这里），正式装配下从下载完成到
  写出 NFO 与图片的验收在 `crates/moviepilot/src/acceptance/scrape.rs`。
- **待确认与失败记录**（`download_records/`）：`repository.json` 与 `outbox.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上
  生成，时钟固定为 `2026-12-10T08:00:00+00:00`（`Asia/Shanghai`），`outbox.json` 的随机片段固定为 `0123456789abcdef0123456789abcdef`；
  种子与表快照的写法同 `history/`。`rules.json` 用 `SimpleNamespace` 替身构造媒体、元数据与种子（Rust 还没有 `Context`/`TorrentInfo`，
  规则输入是从领域对象取出的字段），种子哈希与季集对应关系由脚本注入。有意差异：Python 读 `TorrentInfo` 上不存在的
  `torrent_id`/`info_hash` 属性（恒为空），Rust 不提供这两个输入；`urlparse` 遇到方括号不配对的主机名抛 `ValueError`（契约里记为
  `{"error": ...}`），Rust 跳过该地址改用下一个来源，回放按 `y.org:id=2` 比较。Python 先查后写，Rust 先更新、未命中再插入（带
  `ON CONFLICT`），自增主键与 Python 一致。Rust 回放在 `crates/mp-history/tests/download_records_contract.rs`（`repository.json`）与
  `crates/mp-download/tests/records_contract.rs`（`rules.json`、`outbox.json`）。
- **整理剩余接口**（`transfer_api/`）：`api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）与临时目录树（文件修改时间固定为
  `1767225600`，每组场景重建）上用 `TestClient` 生成，鉴权依赖替换为按 `x-contract-user` 选择的主体，文件系统代理关闭，主机名固定为
  `contract-host`，磁盘拓扑与接口、链路配置快照按生产组合根登记；存储链直接调用 `FileManagerModule`（非递归列举的排序同 `transfer_workflow/`），
  识别替身按来源与编号返回固定结果并记录参数、按元数据识别为空，`put_to_queue` 为记录器；预览在进程内规划（模块分发只到文件管理模块，
  链式事件没有处理器）。路径与文件项的规范化同 `transfer_workflow/`。前台非预览整理（实际转移文件）不在契约内。非法 JSON 请求体只用
  非截断的输入（截断输入的位置由 `download_tasks/` 覆盖：Python 报在输入末尾）。Rust 回放在
  `crates/mp-transfer-manual/tests/contract.rs`（`anitopy.json`、`recommend.json`）与 `crates/mp-api/tests/transfer_manual_http.rs`（`api.json`）。
- **下载任务接口**（`download_tasks/`）：`api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上用 `TestClient` 生成，
  下载器是真实的 `QbittorrentModule`，连 `export_qbittorrent_contract.py` 的模拟 WebUI（新增 `torrents/renameFolder` 应答，既有契约不受影响），
  每组场景重新启动模拟服务并重新装配模块（初始化报文记为第 -1 步）。下载器配置带路径映射（`<root>/downloads` 对应 `/downloads`），
  报文不含临时根目录；端口写成 `<port>`，仪表盘非零的剩余空间写成 `<free_space>`。鉴权依赖替换为按 `x-contract-user` 选择的主体，
  识别替身按来源与编号返回固定结果、按元数据识别为空，分类策略为空。Rust 回放在 `crates/mp-api/tests/download_http.rs`
  （复用 `crates/mp-downloader/tests/common` 的模拟服务，逐个比较响应、识别调用与模拟服务收到的请求）。
- **qBittorrent 提交编排**（`download_submit/`）：真实 `QbittorrentModule` 连 `export_qbittorrent_contract.py` 的模拟 WebUI，按路径排队的脚本应答模拟各步的下载器状态（排完后回到模拟服务的默认应答），每组场景重新启动模拟服务并重新装配模块（初始化报文记为第 -1 步）。临时标签的随机串替换为按次序的 `MPTAG00001`…，`time.sleep` 只记录秒数；种子是脚本内构造的单文件电影与四个文件的季包（任务哈希由 `info` 计算，只用单一 v1 哈希：Python 把哈希集合转成列表时顺序随进程变化）。Python 抛出的步骤记为 `raised`，Rust 返回 `None`（Python 由模块调度器吞掉后同样得到 `None`）。导出环境：Python 3.15（本环境取不到 3.14），未装 `brotli`、`pillow-avif-plugin`、`psycopg2-binary`（与本契约无关）。Rust 回放在 `crates/mp-downloader/tests/contract_submit.rs`。
- **手动添加下载接口**（`download_add/`）：`api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上用 `TestClient` 生成，
  下载链是真实的 `DownloadChain.download_single`（下载历史、失败、待确认仓储与可恢复事件写入同生产组合根），下载器是真实的
  `QbittorrentModule`（模拟服务与临时标签同 `download_submit/`），种子由子进程内的站点模拟服务按路径提供（端口写成 `<site_port>`；
  `page_url` 用不带端口的固定主机，使失败指纹与待确认键不随端口变化）。当前时间固定为 `fixed_now`（时区 `timezone`），`uuid4` 固定为
  `occurrence`；站点协议端口分发到索引器模块的协议解释，站点表为空，种子 HTTP 端口同生产组合根。识别替身按来源与编号返回固定结果、
  按元数据识别为空、跨来源投影无结果、媒体补全原样返回；链式事件没有处理器，`DownloadAdded` 的即时投递只记录事件键。
  每组场景前清空五张表与种子缓存目录（无效地址记忆不清空，两边按相同顺序累积）。Rust 回放在 `crates/mp-api/tests/download_add_http.rs`。
- **待确认核对**（`download_pending/`）：`reconcile.json` 在一次性 PostgreSQL 上生成，下载链、下载器、模拟服务、固定时间与事实标识同
  `download_add/`（没有下载目录与识别调用）。每组场景前清空五张表，再按 `seed` 插入待确认与下载历史行：插入语句是
  `INSERT INTO 表 (列…) SELECT 列… FROM json_populate_record(NULL::表, 行)`，两边相同；载荷形状取自 `download_add/` 的待确认场景。
  `concurrent` 场景两个线程（Rust 为两个任务）同时调用核对，只比较各自转正条数排序后的结果，两边模拟服务收到的请求序列相同
  （只有持锁的一方访问下载器）。Rust 回放在 `crates/mp-api/tests/download_pending.rs`。
- **批量下载与缺集**（`download_batch/`）：不连数据库与下载器，替换的边界见导出脚本说明（资源选择事件、排序、失败冷却台账、
  待确认核对、单资源提交、种子获取、失败记录、订阅治理与停止状态；缺集计算替换媒体服务器名称、条目缓存、`media_exists` 与识别）。
  台账指纹由 Python 算出写进场景，Rust 端口按收到的指纹列表应答，事件序列同时比较两边算出的指纹。缺集字典写成列表保留顺序，集号升序
  （Python 用集合差记账，顺序取决于散列）。视频后缀为 `RMT_MEDIAEXT` 默认值。条目缓存的 SQL 查询另由
  `crates/mp-download/tests/mediaserver_item_cache.rs` 在一次性 PostgreSQL 上覆盖。Rust 回放在 `crates/mp-download/tests/download_batch.rs`。
- **下载器整理联动**（`download_transfer/`）：`transfer.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上生成，
  下载器是真实的 `QbittorrentModule`，连 `export_qbittorrent_contract.py` 的模拟 WebUI（删种失败场景用脚本应答连续返回 500），
  每组场景重建临时目录树（`<root>`）、按 `seed` 插入下载与整理历史、登记作业视图任务并预置扫描大小记录。`do_transfer`
  换成记录器（整理执行本身由 `transfer_workflow/` 覆盖），待确认核对、手动处理通知与挂载盘判断同样换成记录器，识别替身按来源与编号
  返回固定结果。Python `_cleanup_successful_transfer` 读取作业视图任务上不存在的 `username` 与 `target_directory`（生产中清理失败通知
  与关闭挂载盘空目录清理会抛 `AttributeError`），导出脚本给作业视图任务补上这两项以导出 Python 的意图，Rust 版在作业视图任务上保存它们。
  导出环境：Python 3.14.11，未装 `brotli`、`pillow-avif-plugin`。Rust 回放在 `crates/mp-api/tests/download_transfer.rs`
  （同文件另有有状态模拟服务上的端到端用例：下载完成 → 定时整理 → 已整理标签/删种，含杀进程后恢复）。
- **聊天交互**（`interaction/`）：不需要数据库，时钟固定。随机的会话编号换成 `<id>`，步骤里的 `{id}` 是最近一次输出里的编号；业务动作（搜索、下载、订阅、
  站点、整理）与授权按契约内 `world` 应答并记录。`api.json` 只比对接口行为：`calls` 里的 `process`、`web`、`webhook` 是交给两条链的内容，Rust 的
  网页消息由 `routes/message.rs` 的单元测试比对，重启记录由 `restart_notice.rs` 的单元测试逐字节比对，Emby 回调由 `crates/mp-api/tests/interaction_http.rs` 用本机替身验证；损坏的 multipart 表单
  Python 为 500，Rust 为 400。Rust 回放在 `crates/mp-interaction/tests/dialogs.rs` 与 `crates/mp-api/tests/interaction_http.rs`；站点列表里“更新 Cookie”的按钮、说明与登录步骤已去掉（#118），
  回放时由 `without_login` 从期望里去掉按钮与说明；其余有意的差异见
  `crates/mp-interaction/src/lib.rs`，由各自的测试断言。渠道的验签、去重、停止与重载在 `crates/mp-message/tests/receive.rs`。
- **订阅仓储与规则**（`subscribe/`）：`repository.json` 与 `api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上生成，墙上时钟固定为
  `2026-12-10T08:00:00Z`（`Asia/Shanghai` 16:00；本地时刻列回放时换成本进程时区的写法）。随机标识（32 位十六进制）按场景结束时在四张表中首次
  出现的次序写成 `<hex:n>`，不在表里的写成 `<hex>`。跨来源身份投影与执行状态是契约内 `projections`、`execution_statuses` 的按表替身，活动分类策略取
  契约的 `policy`；接口场景按 `x-contract-user` 选择 `admin`（超管）、`user` 与 `other`。Python 没有规定次序的查询，用例只取结果唯一或与主键次序
  一致的输入，Rust 版一律按主键排序。Rust 回放在 `crates/mp-subscribe/tests/contract.rs` 与 `crates/mp-api/tests/subscribe_http.rs`；Python 顺序执行
  的契约覆盖不到的并发修改、完成与删除冲突由 `crates/mp-subscribe/tests/concurrency.rs` 在真实 PostgreSQL 上测试。
- **新增订阅与元数据检查**（`subscribe_create/`）：在一次性 PostgreSQL 上生成，时钟与随机标识的写法同 `subscribe/`。`SubscribeChain`、订阅仓储与写命令、
  端点与 Seerr 鉴权都是真实代码；识别、身份换算与媒体库是契约内 `media`、`by_title`、`projections` 与场景 `library` 的按表替身，补图、总集数推算事件、
  通知、广播事件、自动搜索入队、待确认核对与完成对账换成记录器，每次越过边界按次序记入 `calls`，事件与通知的载荷是保留键顺序的 JSON 文本。
  元数据检查读取的订阅固定为主键次序（原查询没有排序，更新后的行序由存储决定），总集数修正写入的时间取固定时钟。`seerr` 场景的
  `["background", …]` 是 Python 每季一个后台任务，Rust 版在一个任务里按季依次新增，回放时略去这类记录。Rust 回放在
  `crates/mp-subscribe/tests/chain.rs`（另有检查期间用户改动订阅的用例）与 `crates/mp-api/tests/subscribe_create_http.rs`（另有归属、令牌与日志用例）。
- **订阅完成与下载治理**（`subscribe_completion/`）：准备方式、时钟、随机标识与替身同 `subscribe_create/`。订阅链、完成命令、站点与规则组的引用清理、
  进度投影和候选提交都是真实代码；下载链换成按场景 `confirmed`、`listed`、`batches` 应答的替身，提交前的治理钩子照常调用。Python 的完成事件与历史取
  进度写入前的快照，Rust 版在行锁内取删除前的当前行；回放时用同一步最后一次 `subscribe.modified` 里的当前行改写期望值，且只允许 `lack_episode` 与
  `current_priority` 不同。带 `deviation` 的场景（缺集未知却完成订阅、把其他季的任务或没有季号的入库记到本季等）只作证据，Rust 版的结果由
  `deviations_keep_subscriptions` 逐个断言；`Subscribe|[1]` 这类内容不是对象的来源关键字，Rust 版视为无效。Rust 回放在
  `crates/mp-subscribe/tests/completion/`（另有并发完成、判定期间被修改或删除、写入失败回滚的用例）、`crates/mp-subscribe/tests/files.rs`、
  `crates/mp-transfer-flow/tests/subscribe_words.rs`（`words` 场景）与 `crates/mp-api/tests/subscribe_files/`（只比较不涉及媒体库文件与媒体服务器的场景）。
- **搜索接口**（`search_api/`）：站点、作品、资源与凭据全是合成的；站点请求、媒体识别、系统配置与进度换成记录调用的替身，端点、鉴权依赖、
  `SearchChain`、规则模块与文件缓存都是真实代码。站点并发固定为 1，`api.json` 把合并窗口放大到 30 秒、心跳 60 秒，事件不随机器快慢变化；窗口与心跳
  的时刻由 `stream.json` 在虚拟时钟上记录。步骤的 `hold` 让某次站点请求挂起，期间执行 `during` 中的请求（并发），或以 `disconnect` 断开客户端，断开后
  记录到 `["cancelled", 站点]`。`supplement.json` 复用识别契约脚本的模拟网络。Rust 回放在 `crates/mp-search/tests/api_rules.rs`、
  `crates/mp-recognize`（单元测试与 `tests/contract.rs`）、`crates/mp-api/src/search_stream.rs` 与 `crates/mp-api/tests/search_http.rs`；与 `search/` 相同，
  `meta_info` 只允许多出空值。
- **订阅搜索执行**（`subscribe_execution/`）：在一次性 PostgreSQL 上生成，时钟从 `2026-12-10T08:00:00.6Z` 起由场景的 `advance` 步骤推进。
  `repository.json` 的步骤参数用 `$名称.字段` 引用之前带 `save` 的步骤结果；`changed` 只列本步有变化的表，值为全部行，列名见 `columns`；随机标识
  在整个场景内按首次出现的次序编号。检查点由真实的 `SearchScan._restore` 与 `state` 读写（搜索条件视为没有变化）。写出时对象的键会排序，
  拒绝原因的先后另记在 `reason_order`。入队与收口顺带写的订阅活动见 `subscribe_activity/`，这里没有建订阅，不产生活动。Python 取消批次时用会话里缓存的旧批次
  汇总，仍有任务在执行的批次状态停在 `running` 直到下一次汇总，Rust 版照搬。Rust 回放在 `crates/mp-subscribe-queue/tests/{rules,repository}.rs`
  与 `crates/mp-api/tests/subscribe_execution_http.rs`；并发抢占、锁次序与杀进程恢复由同 crate 的 `concurrency.rs`、`crash_recovery.rs` 测试。
- **订阅活动与日志**（`subscribe_activity/`）：`repository.json` 与 `api.json` 在一次性 PostgreSQL 上生成，时钟与步骤写法同 `subscribe_execution/`；
  `round` 步骤是一轮活动，`returned` 是搜索返回后的收口，键顺序有意义的内容保存为文本。每步只在 `subscribeactivity` 有变化时记录 `rows`。
  接口场景的 `file` 步骤改动临时日志目录；日志内容与其中的凭据都是合成的。实时流直接驱动端点的响应体，把轮询间隔换成人工放行，`segments` 的
  第一段是连接建立时的输出，其后与 `actions` 一一对应；归档名里的时间是导出时的本地时间（东八区），回放时换成本进程时区的写法。
  两处请求有意与 Python 不同：编号超出 64 位整数（Python 500）与路径段里编码的 `/`（Python 404）都是 422。Rust 回放在
  `crates/mp-subscribe-queue/tests/activity.rs`、`crates/mp-api/src/pydatetime.rs` 与 `crates/mp-api/tests/subscribe_activity_http.rs`；活动写入
  失败、并发、凭据用途、路径越界与实时流断开由同处的其他用例测试，日志作用域由 `crates/mp-subscribe/tests/log_scope.rs` 测试。
- **仪表盘、日志与运行控制**（`system_ops/`）：不需要数据库，不访问网络。`logs.json` 的步骤写法同 `subscribe_activity/`，另有 `progress`（进度流，
  `actions` 是对进度的操作）与 `control`（设置重启端口替身，其后的 `restarts` 是它被调用的次数；不会重启任何东西）；`parts` 是组成大文件的
  `[文本, 重复次数]`，超过 2000 字的文本只记录字数、SHA-256 与结尾。`host.json` 的 `tree` 是写到临时目录的 `procfs`，命令行与环境变量里放了
  合成的口令，响应里不应出现。`modules.json` 用真实的模块管理器与各模块的 `test`，外部请求和客户端是替身；`{error}` 是实例初始化失败的原因，
  两边文字不同，只核对位置。有意的差异：日志目录内的符号链接与含 `..` 的文件名（Python 只看最终位置）、解释器脚本的进程名（Python 读命令行）。
  Rust 回放与越权、断开、停机、名额、大文件等用例在 `crates/mp-api/tests/system_ops_http.rs`，读取规则在 `crates/mp-log/src/directory.rs`。
- **网络测试与系统自检**（`diagnosis/`）：不需要数据库，不访问外网。`nettest.json` 的 `catalogues`、`runs` 只写与默认不同的设置，`replies` 是传输替身依次返回的
  响应（`null` 为无法连接），`requests` 是 Python 发出的请求，`result.timed` 表示是否给出耗时；`wire` 取自本机回环地址上的服务。`doctor.json` 的 `groups` 按检查分组，
  `files` 是临时目录里的文件，`findings` 是该项检查的全部发现；备份内容 `valid`、`broken`、`unavailable` 决定校验替身的结果，端口用例的 `files` 与 `links` 是合成的 `procfs`。
  有意与 Python 不同的地方写在 `crates/mp-diagnosis/src/nettest/mod.rs`、`crates/mp-diagnosis/src/doctor/mod.rs` 的模块说明里，对拍时在测试的 `STRICTER_REDIRECTS`、
  `REMOVED` 与 `expected` 中逐条列出。Rust 回放在 `crates/mp-diagnosis/tests/`，内网跳转、TLS、体积、时限、并发合并与遮盖等用例也在那里；权限与响应结构在
  `crates/mp-api/tests/diagnosis_http.rs`。
- **内置插件**（`plugin/`）：需要一次性 PostgreSQL，不访问网络。每个场景写明安装清单、实例、配置、数据与认证等级，`initial` 是启动后的状态，`steps` 的 `changed` 只记
  变化的部分。`kind` 为 `http`、`event`（广播事件，等处理完）、`job`（手动执行定时任务）、`command` 或 `auth`（改认证等级）。合成插件写在导出脚本里：`Alpha` 用到
  全部触发点，`Beta` 每个方法都出错，`Gamma` 按配置初始化失败，`Delta` 需要更高的认证等级；Rust 的等价替身在 `crates/mp-plugin/tests/support/doubles.rs`。
  Rust 回放在 `crates/mp-api/tests/plugin_contract.rs`，有意的差异逐条写在 `expected_state`、`expected_card` 与 `expected_result` 里，理由另见 `crates/mp-plugin/src/lib.rs`。
  `%252e%252e` 的样例不在契约里：测试客户端会多解码一次，由 Rust 的测试直接验证。
- **下载任务分类与标签**（`download_tag/`）：需要一次性 PostgreSQL 和插件仓的检出，不访问网络。仓内不含插件源码，只有它对合成数据的反应。`clients` 是各下载器的初始任务、标签与分类，
  `fail` 让某个接口前几次返回错误；步骤的 `kind` 为 `event`（下载添加）、`service`（定时服务）、`once`（立即运行一次）、`remove`（任务被删）或 `restart`（下载器重启）。
  登录、版本查询不记录；同一请求里的多个标签按字典序排列。`foreign` 是原插件会删、而它们并不属于本插件的标签，Rust 不删。Rust 回放在 `crates/mp-plugin-downloadtag/tests/contract.rs`，
  有意的差异逐条写在 `DIFFERENCES`、`FINAL_DIFFERENCES` 与 `expected` 里，理由另见该 crate 的 `src/lib.rs`；每一处删标签、改分类的条件另由 `tests/safety.rs` 验证。
- **下载器助手**（`downloader_helper/`）：需要一次性 PostgreSQL 和插件仓的检出，不访问网络。仓内不含插件源码，只有它对合成数据的反应。`files` 是开始时的数据文件，`{root}` 是
  临时目录；步骤的 `kind` 为 `service`（定时服务）、`once`（立即运行一次）、`added`、`source`、`deleted`（下载添加、源文件删除、下载任务删除事件，`remove` 是事件之前删掉的文件）或
  `wait`（只推进 Rust 的时钟）。`writes` 只记修改任务的请求，要求删除数据时模拟下载器会真的删掉临时目录里的文件。Transmission 的客户端只是为了能导入插件的空替身。
  Rust 回放在 `crates/mp-plugin-downloaderhelper/tests/contract.rs`，有意的差异逐步写在 `DIFFERENCES` 里，多数是修正原插件的误删；每个删除条件另由 `tests/safety.rs` 从正反两面验证。
- **TMDB 剧集组刮削**（`episode_group/`）：需要一次性 PostgreSQL 和插件仓的检出，不访问网络。仓内不含插件源码，只有它对合成数据的反应。每个场景写明 Emby 的条目、分集总数比给出的多几集（`hidden`）、
  哪些请求返回错误（`faults`）、剧集组、插件配置与数据、媒体目录里的文件；`groups` 为空值、`seasons` 里没有这个编号表示 TMDB 查询失败。步骤是整理完成事件、接口调用或所有者改条目（`edit`）。
  模拟 Emby 收到改写后只留提交的字段，另有几项由它自己维护（导出脚本的 `OWNED`），这是对真实 Emby 的假设；图片都是 1×1 的 JPEG，写成注释里的名称，临时目录写成 `ROOT`。连接时的查询不记录。
  Rust 回放在 `crates/mp-plugin-episodegroup/tests/contract.rs`，有意的差异逐条写在 `DIFFERENCES`、`NOT_ASKED`、`FORM_DIFFERENCES` 与 `Expected::step` 里，理由与写入条件表见该 crate 的 `src/lib.rs`；
  对拍看不出来的条件另由 `tests/safety.rs` 验证。
- **识别词同步两件**（`plugin_identifiers/`）：需要一次性 PostgreSQL 与两个插件仓的本地副本，不访问外网。插件源码由真实的插件运行时加载，不放进本仓；来源提交写在 `meta.plugins`。
  远程文件由本机的替身代理应答，地址都是合成的；“3 秒后运行一次”在配置保存后立即执行，重试的等待只记秒数（`waits`）。每个场景写明开始时的识别词、配置、数据、订阅与
  远程文件，每一步记录全局识别词、插件数据、已保存的配置与收到的请求。名字里带“修正”的场景里，原插件会误删、误改手写内容或写入不是识别词的东西，Rust 的结果不同，
  逐条写在 `crates/mp-plugin-identifiers/tests/identifiers/contract.rs` 的 `corrected`、`corrected_data` 与 `requests` 里（后者另有一处：令牌不发给 GitHub 以外的地址），其余必须一致。
- **站点自动签到**（`signin/`）：需要一次性 PostgreSQL 与两个插件仓的本地副本，不访问外网。HTTP、浏览器与验证码识别都是替身，页面是自己合成的；时刻与随机数由场景给出
  （`now`、`random`）。`web` 的键是方法与地址，值依次给出，最后一个一直沿用；请求记下方法、地址、Cookie、UA、来源页、超时与表单，验证码图片与识别合记为 `CAPTCHA`。依次用三个进程：真实的 2.6.1
  跑出所有者的库，3.0.20 接着它跑，2.6.1 再读 3.0.20 写下的。数据页的样式文字不记。名字里带“修正”的场景里原插件的结果不对，Rust 的结果逐条写在
  `crates/mp-plugin-signin/tests/signin/contract.rs` 的 `check` 里；其余必须一致，只有通知的字段与页脚按宿主的排版换算（`expected`）。
  原插件发现 Cookie 失效时发事件让 `SiteRefresh` 去登录，本版本不发，改在通知最后写明用 CookieCloud 同步或手动更新，也由 `expected` 换算。
  站点的开关改叫「用 FlareSolverr 打开」（#118），提示里的“浏览器仿真”由 `renamed` 换算；`site_access/flows.json` 的连接测试也一样。
- **站点数据统计**（`site_statistic/`）：需要一次性 PostgreSQL 与插件仓的本地副本，不访问外网。插件源码由真实的插件运行时加载，不放进本仓；来源提交写在 `meta.plugin`。
  插件看到的当前时刻是场景里写明的钟面时间（`now` 与 `clock` 步骤），与导出的日期无关；`refreshable` 是单站刷新的结果，空值表示没有取到数据；“3 秒后运行一次”在配置保存后立即执行，
  只记全部刷新的次数（`refreshed`）。“各种情形”三个场景的读数由固定种子生成。接口步骤的 `user` 表示密钥放在哪里：地址里、请求头里、两处都放、写错或不放。
  名字里带“修正”的场景里原插件的结果不对，Rust 的结果逐条写在 `crates/mp-plugin-sitestatistic/tests/sitestatistic/contract.rs` 的 `check` 里，其余必须完全一致。
- **订阅规则自动填充**（`subscribe_group/`）：需要一次性 PostgreSQL 和插件仓的检出，不访问网络。仓内不含插件源码，只有它对合成数据的反应。每个场景写明订阅、下载历史、系统配置、插件配置与数据，
  `categories` 是识别替身按媒体标识给出的二级分类；历史时间检查格式后写成 `TIME`。Rust 回放在 `crates/mp-plugin-subscribegroup/tests/contract.rs`，有意的差异逐条写在 `DIFFERENCES`，
  理由另见该 crate 的 `src/lib.rs`；填与不填的每个条件、重复投递与并发修改另由 `tests/safety.rs` 验证。
- **切换前检查**（`precheck/`）：不需要数据库，不访问外网。`errored` 表示 Python 编译或替换时报错，`ignored` 表示这一行被当作注释跳过；`results` 是各标题的结果，
  渲染失败时为 `{"error": 异常类型}`。回放不是要求两边结果相同，而是要求检查工具说对：结果不同必须提示，Rust 不能用必须「需处理」。`crates/mp-precheck/tests/contract.rs`
  的 `CAUTIOUS`、`HIDDEN`、`ONLY_RUST` 逐条列出例外与理由。只读、不带密钥与各项结论的测试在 `crates/moviepilot/tests/precheck.rs`，直接运行程序。
- **接口文档与请求校验**（`api_docs/`）：不需要数据库，不访问外网。`requests.json` 由真实的应用与路由得到，端点函数换成替身，只运行 FastAPI 的依赖与
  校验：`anonymous`、`invalid` 是没有凭据与凭据无效时的响应（公开接口为 `null`），`cases` 是被拒绝的请求，`issues` 为位置、文案与类型；`accepted` 只记
  Python 也接受的样例名。`/plugin/file/` 依赖插件运行时，这里没有结果，记为 `unavailable`；结果在 `plugin/scenarios.json`。Rust 回放在 `crates/mp-api/tests/parity_http.rs`，没有例外名单。
  Rust 实际返回的文档只列已实现的接口，由 `crates/mp-api/tests/api_docs_http.rs` 按路由登记表从 `document.json` 生成；登记表变化后运行
  `scripts/update_api_docs.sh`。
- **图片代理**（`image/`）：域名解析换成文件里的 `dns` 表，图片站换成 `remote` 里按次序应答的替身（最后一条重复使用，没有列出的地址为 404），
  不访问网络；图片由 Pillow 现场生成，密钥与凭据都是合成的。`formats.json` 的 `variants` 是对样本的改法：截到 `cut` 字节、把 `at` 处改成
  `byte`、末尾附加 `append`。有意与 Python 不同的条目在 `crates/mp-image/tests/contract.rs` 里逐一列出，接口回放在
  `crates/mp-api/tests/image_http.rs`；DNS 重绑定、逐跳检查、大小上限、缓存链接与日志由 `crates/mp-image/tests/{security,logging}.rs` 测试。
- **数据库备份与数据清理**（`maintenance/`）：`backup.json` 用替身工具录下传给 `pg_dump`、`pg_restore` 的参数与环境，口令是合成的；
  `cleanup.json` 与 `api.json` 在一次性 PostgreSQL 上用真实代码执行，种子在 `seeds`，执行后剩下的主键在 `left`，数据库错误文本只保留表名。`api.json` 里
  新建备份的文件名写成 `<created:N>`，时间与大小换成占位符。有意与 Python 不同的地方写在 `crates/mp-maintenance/src/backup/mod.rs` 的模块说明里；
  接口回放在 `crates/mp-api/tests/database_http.rs`，真实工具的备份与还原、超时、停机、符号链接和口令不外泄由
  `crates/mp-maintenance/tests/backup_postgres.rs` 测试，定时任务与命令行由 `moviepilot` 的单元测试覆盖。
- **站点仓储与管理接口**（`site/`）：`repository.json` 与 `api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上生成，
  种子与索引定义全是合成数据（`example.org`、`sample.net`、`newsite.org` 等；`u2.dmhy.org` 只用来覆盖多级例外的站点键），不含任何真实
  站点定义、Cookie 或账号。`Site.lst_mod_date` 的模型默认值是 Python 模块导入时间，契约里写成 `<import-time>`，Rust 版用写入时的当前时间，
  回放只要求该列有值。接口场景用依赖覆盖替换主体（`x-contract-user`）、认证等级与索引定义加载器，站点事件由记录器收集。
  Rust 回放：`crates/mp-site/tests/contract.rs`（域名、限流、仓储）与 `crates/mp-api/tests/site_http.rs`（接口）。
- **目录监控**（`monitor/`）：时钟全部固定（单调时钟、墙钟与去重缓存时钟分开），临时根目录写成 `<root>`。Python 的变化集合与重扫队列
  依赖 `set` 迭代顺序，契约只比较按路径排序后的重扫队列；门面场景让重试驱动先等同一轮的其他恢复动作结束（最多 0.3 秒），固定并发
  恢复动作的执行顺序（Rust 回放用 `MonitorTiming::pending_settle` 做同样的事，恢复超时放宽到 2 秒）。快照保存文本保留条目键顺序，
  契约整体按键排序输出，所以另附输入的原始文本（`snapshot_text`、`answers_text`）。Rust 回放在 `crates/mp-monitor/tests/`。
- **整理后续处理**（`transfer_followup/`）：`aiqueue.json` 与 `api.json` 在一次性 PostgreSQL（`--pg-url`，库名带 `--pg-prefix`）上生成，
  时钟固定为 `2026-12-01T08:00:00.123456+00:00`（`aiqueue.json` 的 `advance` 步按秒推进），认领令牌按调用顺序写成
  `claim-token-<20 位序号>`，请求体里的 `{"token": n}` 表示第 n 个令牌。持久任务端口（执行快照、身份修正授权、重新规划）是按场景配置的
  替身，调用按 Python 关键字参数记录。Rust 版与 Python 一样在队列记录的同一事务内暂存 webhook 意图，契约比较最终的行与载荷原文。接口场景的鉴权依赖换成按 `x-contract-user` 选择的 `admin`（超管）、`manager`（`manage` 权限）与
  `plain`（无权限）；回放在 `crates/mp-transfer-followup/tests/aiqueue_contract.rs` 与 `crates/mp-api/tests/transfer_ai_queue_http.rs`。
  `notifications.json` 的聚合器用虚拟事件循环（`call_soon`/`call_later` 记录、按序触发、可模拟已关闭或抛错的循环），发送记录按操作序号；
  `outbox.json` 的投递时刻固定为 `delivery_now`，HTTP 传输为记录请求的替身。回调历史标识只覆盖 ASCII 数字（Rust 版不接受其他
  Unicode 数字，见 `mp-transfer-followup` 的 crate 文档）。`results.json` 不需要数据库：蓝光目录判定（`StorageChain.is_bluray_folder`）
  换成取用例 `bluray` 字段的替身，结算身份取执行契约的回执；回放在 `crates/mp-transfer-followup/tests/results_contract.rs`（载荷按
  JSON 文本逐字节比较，另在一次性库上经 `TransferResultEffects` 暂存并核对重复事件键的唯一约束冲突）。
- **HTTP 解码**：Python 用 chardet，Rust 用 chardetng；夹具只要求解码文本一致，编码名只比对 UTF-8/BOM 判定（兼容模式下 chardet 置信度低于 0.8 的样例除外，见 `mp-http::decode`）。
- **消息渠道**（`notify/`）：目录按渠道分（`notify/<渠道>/client.json` 为 HTTP 回放场景，`parse.json` 为入站解析，企业微信另有 `crypto.json`）。
  场景字段：`responses` 是 mock 依次返回的响应（`json`/`text`/`body_b64`、`status`、`headers`、`drop` 表示断开连接），`steps` 是调用序列，
  `outcomes` 是逐步返回值或异常，`requests` 是 Python 实际发出的请求（只记录 `content-type`、`accept`、`user-agent`、`authorization`、
  `authorizationtype`、`x-wechat-uin` 请求头），`sleeps` 是重试与冷却等待，`logs` 是 warning 及以上日志，`unused_responses` 必须为 0。
  占位符：`{mock}` mock 基址、`{boundary}` multipart 边界、`{tmp}` 临时目录、`{user_agent}` 系统 UA。Rust 测试（`crates/mp-notify/tests/`）
  只规整这些本质上不确定的部分：`python-` 开头的库默认 UA 与库默认 `Accept` 不比较，`ConnectionError:` 之后的底层错误描述统一为 `<transport>`。
  全部令牌、密钥都是固定假值，不连真实企业微信或 Telegram。
- **种子获取与解析**（`torrent/`）：导出子进程在临时 `CONFIG_DIR` 中直接加载 `app/application/torrent/download.py` 与
  `app/modules/indexer/download.py`（`app.modules.indexer` 包在该提交缺少 `app.application.site.sites`，不能整体导入），换票缓存键与凭据来源
  两个私有函数从 `app/chain/download/submission.py` 按源码提取后执行。HTTP 端口、`torrents` 缓存区、系统代理、站点协议、站点额度、
  `time.sleep` 与无效地址记忆都换成记录器，从不联网；站点、Cookie 都是假值。Rust 回放（`crates/mp-torrent/tests/contract_rules.rs`、
  `contract_download.rs`）用脚本化传输与临时目录缓存逐项比对请求、额度、限流记录、退避、无效地址、缓存与结果。确认页 Python 用 lxml、
  Rust 用 html5ever，契约样例都是规范页面；严重畸形页面的容错结果可能不同（见 `mp-torrent` 文档）。
- **媒体查询接口**（`media_api/`）：五份文件都由导出器的子进程执行真实 Python 代码。`query` 与 `convert` 复用识别契约的接线（本机 CONNECT
  代理按场景应答，素材都是仓库里已有的合成或脱敏文件）；共享关系的中心服务始终是替身，`client` 用本机回环服务，都不访问外网。
  Rust 回放在 `crates/mp-api/tests/media_http.rs` 与 `crates/mp-recognize/tests/mapping_contract.rs`，并发、取消与停机由
  `crates/mp-recognize/tests/mapping_concurrency.rs` 覆盖。没有收录的两种输入：`SEARCH_SOURCE` 为空（设置模型会换成 `themoviedb`，端点读不到）；
  超出 64 位的季号（Rust 的宽松整数转换统一只支持 64 位，见 `mp-auth` 的 `optional_int`）。
- **识别与刮削接口**（`media_recognize/`）：真实端点、识别链、刮削链与 `FilterModule`，接线复用识别、刮削与媒体查询三份契约，图床也由本机代理
  应答。Rust 回放在 `crates/mp-api/tests/media_recognize_http.rs`，其中另测 Python 没有的授权范围、越界符号链接、断开与停机；WebP 转出的
  PNG 只比较模式、尺寸与像素。`/system/ruletest` 的种子只有标题与副标题，体积、做种与发布时间都按 0 判断，规则写错也只返回“不符合过滤规则！”，
  Rust 照搬。重名的规则组，响应里是第一个的定义，过滤用最后一个，同样照搬。
- **TMDB 与豆瓣资料接口**（`media_details/`）：真实端点、`TmdbChain`、`DoubanChain` 与 TMDB、豆瓣模块，接线复用媒体查询契约；上游由本机代理
  应答，素材是仓库里已有的脱敏文件与合成数据；超时场景经一个只接受连接、不应答的本机代理，超时缩短到 0.3 秒，记录连接次数。识别缓存的条目由真实 `TmdbCache.update` 写入。`identifiers_cannot_change_the_target` 记录
  Python 把豆瓣编号与剧集组编号原样拼进地址后实际请求的路径，Rust 按 `deviation.paths` 请求；`tmdb_timeout` 记录
  Python 经代理超时后不重试，Rust 重试一次。Rust 回放在
  `crates/mp-api/tests/media_details_http.rs`，其中另测缓存删除与清空的落盘、并发写入与配置重建，以及日志和响应不含密钥。

## 重新导出

配置契约（在本仓根目录，用 Python 仓的虚拟环境运行，只读 Python 仓）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_config_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/config
```

日志与 HTTP 契约（同上，`--output-dir` 指向 `contracts`，会写 `log/` 与 `http/`；`TZ` 由脚本固定）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_log_http_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts
```

认证契约（同上；密钥、密码、TOTP 共享密钥与通行密钥私钥都是为契约生成的固定测试值）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_auth_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/auth
```

运行时契约（同上；需要一次性 PostgreSQL 实例，只建删以 `--pg-prefix` 开头的临时库）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_runtime_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix pgr29
```

只读接口契约（同上；在临时 `CONFIG_DIR` 中运行，不连数据库与网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_api_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/api
```

种子获取与解析契约（同上；不连数据库与网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_torrent_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/torrent
```

通用站点解析契约（同上；只读 Python 仓，按文件加载索引包，不执行依赖闭源资源包的包初始化，不连数据库与网络；需要安装 `moviepilot-rust`）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_indexer_spider_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/indexer_spider
```

资源排序与种子纯规则契约（同上；在临时 `CONFIG_DIR` 与固定本地时钟下运行，不连数据库与网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_sort_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/sort
```

TMDB 与 Fanart 契约（同上；脚本在子进程内启动本地 MITM 代理，回放 `scripts/fixtures/tmdb_fanart_material.json`，不连外网）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_media_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts
```

qBittorrent 契约（同上；只连脚本内的本地模拟服务，端口写成 `<port>`、multipart 分隔符写成 `<boundary>`）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_qbittorrent_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/qbittorrent
```

消息渠道契约（同上；只连脚本自起的本地 mock，子进程以 `-I -B -X utf8` 运行，重复导出逐字节一致）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_notify_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/notify
```

Emby 契约（同上；只连脚本内的本地模拟服务，端口写成 `<port>`，不可达场景用已关闭端口 `<closed_port>`）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_emby_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/emby
```

豆瓣契约（同上；脚本在子进程内启动本地 MITM 代理并拦截一切非本机域名解析，回放 `scripts/fixtures/douban_material.json`，不连外网）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_douban_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/douban
```

识别链契约（同上；子进程内启动本地 MITM 代理并拦截一切非本机域名解析，TMDB/豆瓣/共享服务全部是本地模拟）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_recognition_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/recognition
```

简繁转换契约（同上；只调用本地函数，不连网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_zhconv_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/zhconv
```

本地存储与存储接口契约（同上；在临时目录中运行，不连数据库与网络，`api.json` 用 FastAPI `TestClient`）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_storage_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/storage
```

命名模板与目录规则契约（同上；不连数据库与网络，`api.json` 用 FastAPI `TestClient`）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_naming_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/naming
```

二级分类契约（同上；`api.json` 需要可建库的 PostgreSQL，脚本建删一次性库；`chain.json` 只连本地 mock 代理）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_classification_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/classification \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

刮削与 NFO 契约（同上；`chain.json` 只连本地 mock 代理，在临时目录中运行）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_scraping_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/scraping
```

整理历史契约（同上；需要可建库的 PostgreSQL，脚本建删 `mp_history_export_*` 一次性库，接口场景在临时目录中运行）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_history_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/history \
  --pg-url postgresql://postgres@HOST:5432/postgres
目录监控契约（同上；在临时目录中运行，不连网络与数据库）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_monitor_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/monitor
```

整理准入与规划契约（同上；需要可建库的 PostgreSQL，脚本建删 `mp_transfer_export_*` 一次性库，规划与回放在临时目录中运行）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_planning_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

整理执行与结算契约（同上，需要可建库的 PostgreSQL；`--pg-prefix` 为一次性库名前缀）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_execution_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer_execution \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t47
```

整理后续处理契约（同上；需要可建库的 PostgreSQL，脚本建删带 `--pg-prefix` 前缀的一次性库）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_followup_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer_followup \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

整理工作流契约（同上，需要可建库的 PostgreSQL；`--pg-prefix` 为一次性库名前缀）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_workflow_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer_workflow \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t50
```

整理后刮削契约（同上，需要可建库的 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_scrape_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer_scrape \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t113
```

整理剩余接口契约（同上，需要可建库的 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_transfer_api_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/transfer_api \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t51
```

qBittorrent 提交编排契约（不需要数据库）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_submit_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_submit
```

下载任务接口契约（同上，需要可建库的 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_tasks_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_tasks \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t52
```

手动添加下载接口契约（同上，需要可建库的 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_add_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_add \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t56
```

待确认核对契约（同上）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_pending_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_pending \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t57
```

批量下载与缺集计算契约（不需要数据库）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_batch_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_batch
```

下载器整理联动契约（同上）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_transfer_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/download_transfer \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t59
```

站点仓储与管理接口契约（同上）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_site_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t60
```

站点资源包更新、用户认证与站点目录接口契约（同上；`api.json` 需要一次性 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_site_resource_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site_resource \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t63
```

索引器模块与站点访问契约（同上；`flows.json`、`api.json` 需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_site_access_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site_access \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t67
```

API 型专站爬虫契约（同上；需要一次性 PostgreSQL，不访问网络；`--only colapt,time` 只导出其中几份）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_site_api_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site_api \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t64
```

CookieCloud 契约（同上；`sync.json` 需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_cookiecloud_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/cookiecloud \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t66
```

媒体服务器接入（工单 #76，同上；需要一次性 PostgreSQL，Emby 是本机回环的模拟服务，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_mediaserver_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/mediaserver \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t76
```

站点用户数据（工单 #68）、站点 RSS 与种子缓存（工单 #69）及两者共用的 lxml 契约（同上；除 lxml 外都需要一次性 PostgreSQL，不访问网络；`--only api_sites` 只导出其中几份）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_lxml_contract.py \
  --python-repo /path/to/MoviePilot
/path/to/MoviePilot/.venv/bin/python scripts/export_rss_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/rss \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t69
/path/to/MoviePilot/.venv/bin/python scripts/export_site_userdata_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site_userdata \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t68
/path/to/MoviePilot/.venv/bin/python scripts/export_site_data_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/site_data \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t68d
```

订阅仓储与规则契约（同上；`repository.json` 与 `api.json` 需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t72
```

新增订阅与元数据检查契约（工单 #79，同上；需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_create_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_create \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t79
```

订阅完成与下载治理契约（工单 #80，同上；需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_completion_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_completion \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t80
```

订阅刷新契约（工单 #81，同上；需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_refresh_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_refresh \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t81
```

订阅搜索契约（工单 #82，同上；需要一次性 PostgreSQL，不访问网络；`--only scan` 只导出其中一份）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_search_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_search \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t82
```

媒体查询接口（工单 #77，同上；`status.json` 需要一次性 PostgreSQL，不访问网络；`--only query` 只导出其中一份）：

```bash
/path/to/MoviePilot/.venv/bin/python -I scripts/export_media_api_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/media_api \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t77
```

识别、手动刮削与过滤规则测试接口（工单 #90，同上；不需要数据库，不访问网络；`--only scrape` 只导出其中一份）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_media_recognize_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/media_recognize
```

TMDB 与豆瓣资料接口（工单 #89，同上；不需要数据库，不访问网络；`--only cache` 只导出其中一份）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_media_details_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/media_details
```

订阅搜索执行契约（工单 #75，同上；需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_execution_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_execution \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t75
```

订阅活动与日志契约（工单 #78，同上；需要一次性 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_activity_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/subscribe_activity \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t78
```

多站点搜索（工单 #73，同上，不需要 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_search_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/search
```

搜索接口（工单 #74，同上，不需要 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_search_api_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/search_api
```

数据库备份与数据清理（工单 #94，同上，需要一次性 PostgreSQL 与主版本不低于它的 `pg_dump`、`pg_restore`；不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python -I scripts/export_maintenance_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/maintenance \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t94
```

图片代理（工单 #91，同上，不需要 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python -I scripts/export_image_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/image
```

仪表盘、日志与运行控制（工单 #92，同上，不需要 PostgreSQL，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_system_ops_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/system_ops
```

网络测试与系统自检（工单 #93，同上，不需要 PostgreSQL，只使用本机回环地址）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_diagnosis_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/diagnosis
```

切换前检查（工单 #109，同上，不需要 PostgreSQL）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_precheck_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/precheck
```

接口文档与请求校验（工单 #96，同上，不需要 PostgreSQL；约一分钟）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_api_docs_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/api_docs
```

配置写入接口（工单 #85，同上，需要一次性 PostgreSQL；只写自建的临时配置目录，不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_config_write_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/config_write \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t85
```

消息通知（工单 #87，同上，需要一次性 PostgreSQL；渠道客户端是记录器，不连接任何消息平台）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_message_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/message \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t87
```

聊天交互与消息接收（工单 #88，同上，不需要数据库，不连接任何消息平台）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_interaction_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/interaction
```

用户管理与渠道授权（工单 #86，同上，需要一次性 PostgreSQL；私发的消息只记录，不连接任何消息平台）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_user_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/user \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t86
```

MCP（工单 #95，同上，需要一次性 PostgreSQL；不连接任何外部服务）。第一条生成随程序提供的 Skill 与文档，第二条用
`--only 部分名` 可以只导出一部分：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_mcp_resources.py \
  --python-repo /path/to/MoviePilot --output-dir crates/mp-mcp/resources
/path/to/MoviePilot/.venv/bin/python scripts/export_mcp_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/mcp \
  --pg-url postgresql://postgres@HOST:5432/postgres --pg-prefix t95
```

内置插件（工单 #98，同上，需要一次性 PostgreSQL；不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_plugin_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/plugin \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

下载任务分类与标签（工单 #99，同上；另需插件仓 jxxghp/MoviePilot-Plugins 的检出）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_download_tag_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/moviepilot-plugins --output-dir contracts/download_tag \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

下载器助手（工单 #102，同上；另需插件仓 hotlcc/MoviePilot-Plugins-Third 的检出）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_downloader_helper_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/MoviePilot-Plugins-Third --output-dir contracts/downloader_helper \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

TMDB 剧集组刮削（工单 #103，同上；另需插件仓 jxxghp/MoviePilot-Plugins 的检出）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_episode_group_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/moviepilot-plugins --output-dir contracts/episode_group \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

识别词同步两件（工单 #101，同上，另需两个插件仓的本地副本，只读）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_plugin_identifiers_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/plugin_identifiers \
  --remote-repo /path/to/jxxghp/MoviePilot-Plugins --usync-repo /path/to/wikrin/MoviePilot-Plugins \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

站点自动签到（工单 #105，同上，另需两个插件仓的本地副本，只读）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_signin_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/jxxghp/MoviePilot-Plugins \
  --old-repo /path/to/thsrite/MoviePilot-Plugins --output-dir contracts/signin \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

站点数据统计（工单 #104，同上，另需插件仓的本地副本，只读）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_site_statistic_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/jxxghp/MoviePilot-Plugins --output-dir contracts/site_statistic \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

订阅规则自动填充（工单 #100，同上；另需插件仓 thsrite/MoviePilot-Plugins 的检出）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_subscribe_group_contract.py \
  --python-repo /path/to/MoviePilot --plugin-repo /path/to/moviepilot-plugins --output-dir contracts/subscribe_group \
  --pg-url postgresql://postgres@HOST:5432/postgres
```

`docs/api-coverage.json`（Rust 版已实现接口清单）不在本目录：它由 `crates/mp-api/tests/readonly_http.rs`
生成，与编进程序的接口文档、`docs/p8-acceptance.md` 一起由 `scripts/update_api_docs.sh` 重写，测试保证它与路由登记表一致，
`scripts/check_contracts.py` 保证清单中的接口都在 `openapi/routes.json` 里且统计一致。

其余在 Python 仓根目录（输出目录必须在仓库外）：

```bash
python scripts/rewrite/openapi_snapshot.py --output-dir OUT/openapi
MOVIEPILOT_TEST_PG_URL=postgresql://postgres@HOST:5432/postgres \
  python scripts/rewrite/recognition_corpus.py --output-dir OUT/corpus/recognition
python scripts/rewrite/filter_corpus.py --output-dir OUT/corpus/filter
python scripts/rewrite/schema_baseline.py compare --admin-url postgresql://postgres@HOST:5432/postgres \
  --prefix TMP --output OUT/schema
```

`schema_baseline.py` 只能连一次性实例（会建删临时库）。

### 结构基线（工单 #120）

`schema/` 不再由我方 Python 仓导出：正式机跑的是官方版，结构与精简版不同。现在的基线是正式库只含结构的转储
（Alembic head `f3a7c1d9e2b4`，交接仓 `surveys/2026-12-25-prod-schema-f3a7c1d9e2b4.sql`），载入 PostgreSQL 16 后按 `schema_baseline.py` 的规则规范化；
它是一路升级上来的库。官方镜像 v3.3.9 在空库上新建的库（v3.3.7、v3.3.8 是同一个 head），表、列、类型与可空性和它相同；
不同的是部分列的次序、八张表 `id` 的生成方式（自增列或序列）以及 `agentchat.display_epoch`、`mcpapikey.read_only` 有没有默认值。
写入时不要依赖这些：两种库都要能用（正式库的结构由本基线与演练覆盖，新建的库由 `docker/acceptance/takeover.py` 覆盖）。

其余目录仍由精简版（结构版本 `29ece6065139`）导出，行为以它们为准。整表比较时用 `crates/mp-db/tests/support/contract_columns.json` 里那时的列名与次序；
官方版多出来的列，以及下面几处以官方版为准的行为，由各自的测试核对，不看契约里的旧值：

- 订阅的身份键多算了归属账号与音乐类型（`crates/mp-subscribe/tests/data/official_identity.json`，由官方镜像算出）；
- 分类字段多了 `media.title`、`media.keywords`；默认策略样例见 `crates/mp-classify/tests/data/official_policy.json`；
- MCP 数据库说明多列了官方版的表与列（改动在 `scripts/mcp_cases/resource_edits.py`，`mcp/resources.json` 里两份文件的大小与摘要随之更新）；
- 音乐订阅不更新元数据（Python 会把它算进进度）；
- MCP 密钥只含未知权限分类时全部拒绝（Python 当成不限制）；
- Telegram 渠道没有默认会话也能用，只发给绑定的账号（`notify/telegram/client.json` 的 `config-incomplete` 因此改用没有令牌的配置）。
- 官方版 v3.3.2–v3.3.10 移植过来的行为（对应测试里逐处写明，契约文件不改）：
  - qBittorrent 选集设完优先级要回读确认才启动，已选中的目标文件不重复设置（`download_submit/module.json` 与 `download_pending/reconcile.json`，由 `mp-downloader/tests/common` 按录制的文件列表补出回读请求）；
  - 资源没标年份、两边媒体来源不同又没有可比较的编号时，首播年份不同不当作另一部作品（`search/rules.json` 的 `same_work`）；
  - 整理成功通知按媒体身份与季合并，不再按种子分开，静默窗口 180 秒（`transfer_followup` 的成功分组键）；
  - 同一种子还有整理失败的文件时不打“已整理”标签（`download_transfer/transfer.json` 的 `cleanup_torrent_not_done` 因此没有后四个请求）；
  - 媒体信息里没有请求的季或该季没有分集时，不再查询媒体库（`mediaserver/api.json` 的 `notexists_tv` 因此少一次查询）；
  - 整理失败通知的“重新生成计划”按钮真正重新识别并规划（`interaction/dialogs.json` 的 `redo` 多一个 `regenerate`）；
  - 文件列表多一个可选参数 `case_sensitive`（`openapi/` 没有）；
  - 没有要求缓存的图片请求不写磁盘（`image/api.json` 的 `cached`）；
  - 搜索、站点资源、媒体详情与 TMDB、豆瓣接口收到无效的媒体类型时返回 400「不支持的媒体类型」，不再是 500（`search_api`、`site_access`、`media_api`、`media_details`；媒体服务器接口仍是 500）；
  - 本地 `CookieCloud` 的用户 KEY 放宽为 1–128 个字母、数字、`-` 与 `_`（`cookiecloud/api.json`、`api_docs/requests.json`）；
  - 新增订阅没提交搜索间隔时继承默认规则，事件载荷里不再有空的 `search_interval`（`subscribe_create/api.json` 的 `outboxmessage`）；
  - 多选历史一起重新整理时，每条记录用自己的媒体、季集与下载任务，不再因为互不相同而全部失败（`transfer_api/api.json` 的 `manual_errors`、`manual_background`）；
  - 通知同时发给管理员和用户、而用户就是管理员时只发一次（`message/units.json` 的 `routes`）；
  - 多一个接口 `DELETE /transfer/queue/all`（停止整个整理队列，登记在 `mp_api::routes::BEYOND_CONTRACT`，不进接口文档与 `docs/api-coverage.json`），`GET /transfer/queue/page` 多返回 `pending_total`（数据库里等待恢复、还没载入队列的任务数）；
  - 删除整理队列里的单个任务时，还在等待的真正撤下并删除持久登记，不再只从列表里去掉（`transfer_queue_http.rs`、`mp-transfer-flow/tests/flow_e2e.rs`）。
- 官方版 v3.3.1、v3.3.11–v3.4.2 移植过来的行为（对应测试里逐处写明，契约文件不改）：
  - 订阅刷新时认不出的资源，失败次数与重新识别的结论写回资源缓存，满三次后不再重复识别（`mp-subscribe-refresh/tests/refresh/safety.rs`、`mp-rss/tests/flows.rs`）；
  - `EMPTY_RESULT_CACHE_TTL` 默认由 30 分钟改为 2 小时，TMDB 识别的未命中另放一处，不占有效结果的容量（`config/fields.json`、`config/load_cases.json`、`recognition/scenarios.json` 的 `empty_result_cache_ttl`）；
  - 只要有一条订阅没有限定站点就刷新全部站点，不再只刷新其他订阅限定的那几个；
  - 平铺种子的文件路径按任务目录换算，只选中部分文件时不再整轮不整理；
  - 补取详情页后重新套用过滤规则；
  - et8、PTT、我堡、莫妮卡、观众、U2、UBits、UHDBits、GPW、DICMusic、JPopsuki 等站按现在的页面取 RSS 地址（`rss/link.json`、`rss/flows.json` 的 `pttime`、`ourbits`、`monika`、`audiences`）；
  - 网页接口按账号开通的功能逐项核对权限，不再只隐藏前端入口，没开通的返回 403「用户权限不足」。网络测试、模块测试、规则测试与站点认证参数只给超级管理员（`mp-api/src/access.rs`、`mp-api/tests/config_write_http.rs` 的 `web_accounts_are_limited_to_their_features`）。与官方不同的两处：完整的站点列表 `GET /site/` 含 Cookie，要有站点管理权限；没有移植的“发现”“媒体库”两类权限仍按原来的判断；
  - 同一个文件系统上复制时先尝试写时复制，不再因为临时文件还不存在而每次都完整复制；克隆用的暂存名只有随机标识（`mp-storage/tests/partials.rs`）；
  - 开启数据清理时，空跑的订阅轮次保留 14 天，其他已结束的保留 90 天（`DATA_CLEANUP_SUBSCRIBE_ACTIVITY_EMPTY_DAYS`、`DATA_CLEANUP_SUBSCRIBE_ACTIVITY_DAYS`，`config/fields.json` 里还没有；官方为此加的索引没有移植，数据库结构不变）；
  - 种子缓存没有变化时不重写文件（`mp-rss/tests/flows.rs`）；
  - 内置规则 `4K` 不再把从 UHD 压成低分辨率的资源算进去，`UHD`、`DOLBY`、`HDR`、`3D` 用官方 v3.4.2 的写法（`filter/corpus.json` 的 `f-026`、`f-045`、`f-055`）；
  - 自定义规则的做种人数可以写范围 `a-b`，只收 ASCII 数字；大小规则可以只写一个下限（`config_write/api.json` 的自定义规则场景、`filter/corpus.json`）；
  - 资料里没有中文名时，从 TMDB 的其他标题与翻译里找中文名；年份和资源标的对不上的识别结果不上报到共享识别；
  - 多碟原盘的 `Disc 1`、`S01D02` 这类目录，剧名与季用上级目录的，重命名后的碟目录统一为 `Disc N`；以 `.en`、`.english` 结尾的字幕认作英文；
  - 媒体服务器把没有的编号写成 `0` 时当作没有；
  - RSS 条目从描述里取副标题与标签；下载种子途中站点下发的 Cookie，后续同源请求会带上；
  - 要求直连的图片连不上时，改走系统代理再试一次（内网地址除外）；
  - 手动整理指定的目标目录已经含有媒体目录名时拒绝执行，不再套出两层同名目录；
  - 订阅活动写明资源被哪个优先级规则组排除（「未命中优先级规则组「…」」）并附逐档结论 `priority_levels`；洗版没达到升级条件时写明具体原因。原来一律是「不符合优先级过滤规则」（`mp-filter/src/engine.rs`、`mp-subscribe-refresh/tests/`）；
  - `GET /subscribe/page` 在服务端筛选、排序、分页订阅列表，每页最多 200 条（`mp-api/src/routes/subscribe.rs`，不在 openapi 快照里）；原来的整表接口不变；
  - 刮削图片偏好 `ScrapingArtwork`：指定图片的首选来源、文件名、季图片的保存位置，以及海报和背景图的分辨率、有无文字（`mp-scrape/src/preferences.rs`、`mp-scrape/tests/artwork.rs`）。没有设置时与原来完全一样；它不在设置合同的 210 项里，只能用 `/system/setting/ScrapingArtwork` 读写。

- 本仓发现原版有问题、有意改掉的行为（对应测试里逐处写明，契约文件不改）：
  - qBittorrent 已经收下任务、只是没读到内容布局时，按默认布局继续并返回任务哈希，不再当作添加失败（`download_submit/module.json` 的 `*/layout_error`、`*/pending_layout_error`；原来下一轮会再下载一份）；
  - 订阅的开始集大于资料里的总集数时，继续等开始那一集，不再当作已经完成而删除订阅（`subscribe_create/chain.json` 的 `missing_scope` 第 8 号）；
  - 附加过滤条件写成无效的正则时一律按不满足处理，原来写错的排除条件等于没有；
  - 覆盖方式为 `always`、`latest`、`never`、`size` 时，裁决之后才出现的同名目标不再被覆盖，整理报「目标位置已有别的文件」；“保留最新”只删除同一作品的旧版本，平铺目录里的其他电影不动；
  - 用户停止的整理不再自动重试；
  - 站点用户认证连续失败 30 次后改为每 6 小时试一次，不再停到重启；微信 ClawBot 断网时只重试，平台连续拒绝 10 次才清除登录；
  - 登录限流先占名额再核对密码，同时发来的尝试不能越过次数限制；通行密钥认证的请求体上限 256 KB，超出返回 413；
  - 同步媒体库时读不到某部剧的分集，保留上次同步的季集，不再清空；
  - Fanart 请求失败的结果只缓存 5 分钟；
  - 整理历史按时间倒序时，同一秒的记录再按编号倒序，翻页不重复不遗漏。
  - 删除“目标已有同名文件、拒绝覆盖”的失败记录时，勾选了删除媒体库文件也保留目标：那是整理前就有的文件（`mp-history/tests/media_delete.rs`）；
  - 目标位置已是其他成功记录的文件时（洗版覆盖后两条记录同路径），删除旧记录或重新整理旧记录都保留该文件（同上，及 `mp-transfer-flow/tests/flow_e2e.rs`）；
  - 清理没有媒体的目录时，还没下完的文件（`DOWNLOAD_TMPEXT`）与整理中间文件也算有内容；移动后清理源目录时，没整理走的字幕和音轨同样保留；
  - 复制出来的文件与源文件大小不同时放弃；覆盖式移动在确认新文件写到磁盘之后才删源文件和旧文件（`mp-storage/tests/partials.rs`、`mp-transfer-exec/tests/settlement_effects.rs`）；
  - 连接不上 TMDB、豆瓣（含限流与服务端故障）时，整理任务留到稍后重试，不写失败记录、不计失败次数；原来当作查无此片，失败几次后停掉自动整理；
  - 本轮有文件没能登记（目录读不出来、入队失败、被停止）时，种子不打“已整理”，由下一轮扫描补上。
  - 搜索与刷新首页拿到 401、403、5xx 或人机验证页、又没有解析出种子时算失败，不再当作“搜过了、没有结果”；返回 429 时按 `Retry-After`（一分钟到一小时，缺省五分钟）暂停访问该站（`search/` 的 `forbidden_page`、`server_error_page`，`rss/flows.json` 的 `forbidden`、`rate_limited`）；
  - 读取用户数据、取 RSS 与签到遵守站点的访问频率设置：RSS 额度要等一分钟以上时这一轮不取；用户数据与签到最多等一分钟，之后照常访问。读取用户数据途中遇到 429 时整次放弃（`site_userdata/` 的 `*_http_429`）；
  - 连接不上 TMDB、豆瓣时，订阅候选的识别失败不计次数；
  - 删掉种子里一集的源文件、其余视频还在磁盘上时，保留下载任务，只把这一集设为不下载（`mp-download/src/source_deleted.rs`、`mp-api/tests/download_transfer.rs`）；
  - 下载站点资源包时校验证书，并核对仓库目录里给出的 SHA-1；配置了 GitHub 代理而拿不到 SHA-1 时不安装。GitHub 令牌只发给 GitHub 自己的域名，不发给代理（`mp-resource/tests/contract.rs`）；
  - 同时核对密码的登录超过 32 个时返回 503 与 `Retry-After: 2`，不再无限排队；
  - CookieCloud 没有开启鉴权时，最多存 20 个 KEY、共 256 MiB，满了返回 507，已有的 KEY 仍可更新；
  - 读取外部响应最多 128 MiB，超过算请求失败；
  - 复制文件用单独的 `fsworker` 子进程，复制大文件期间其他文件操作不用等（`moviepilot/tests/fsworker.rs`）。

`FlareSolverr` 与验证码识别契约（同上；不需要数据库，不启动浏览器、不访问网络）：

```bash
/path/to/MoviePilot/.venv/bin/python scripts/export_flaresolverr_contract.py \
  --python-repo /path/to/MoviePilot --output-dir contracts/flaresolverr
```
