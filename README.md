# MoviePilot-RS

MoviePilot 后端的 Rust 重写，基于个人精简版 fork（samir2015dzh/MoviePilot v3，精简工单 #1–#21 已完成）。

- 目标：在保持现有数据库结构与前端 API 兼容的前提下，用 Rust 替换 Python 后端，显著降低常驻内存。
- 前端继续使用 samir2015dzh/MoviePilot-Frontend，不改动。
- 闭源站点资源包由常驻 Python 辅助进程承载（替身模块），其余全部由 Rust 实现。
- 数据库只支持 PostgreSQL。

计划、决策与工单记录在私有交接仓库 MoviePilot-handover（`plans/2026-12-07-rust-rewrite-plan.md`）。

## 结构

cargo workspace，crate 按分层放在 `crates/`：

| crate | 职责 |
|---|---|
| `mp-core` | 公共定义：版本号，与 Python `json.dumps` 逐字节一致的 JSON 序列化 |
| `mp-config` | 部署配置：字段全集、环境变量 / `app.env` / secrets 来源、类型转换、回写 `app.env`、遗留 `DB_TYPE` 检查，与 Python 版逐项对拍 |
| `mp-log` | 日志：tracing 层，文件与控制台格式、按大小滚动、插件与作用域日志路由、运行期等级调整，按资源读取、跟随与归档作用域日志（不跟随符号链接），与 Python 版逐字节对拍 |
| `mp-http` | HTTP 客户端基础设施（reqwest）：代理（含 SOCKS）、UA、超时、重试、证书校验、Cookie、请求头、响应解码，对应 Python `RequestUtils` |
| `mp-db` | 数据库层：sqlx 连接池（参数与 Python 版对应）、以 `contracts/schema` 的结构基线为 `0001_baseline` 的迁移、启动时从 Alembic 接管（见下） |
| `mp-auth` | 认证与授权：JWT（HS256，认证令牌与资源令牌）、bcrypt、TOTP、通行密钥（WebAuthn）、登录限流、个人 MCP 密钥、首次初始化，与 Python 版对拍；用户的新增、修改、删除与个人配置写入（工单 #86：行锁内复核最后一个启用的超级管理员）；令牌带账号凭据指纹，改密码后立即失效（本版签发的令牌 Python 版仍接受，Python 版签发的令牌需要重新登录） |
| `mp-authorization` | 渠道授权（工单 #86）：消息渠道成员的申请、审批、能力与内部账号，账号关联码的生成与兑换（只存摘要、五分钟有效、一次性、按发送者限次），按渠道身份查询权限、允许的操作、投递对象与记忆归属；供接收消息与命令（#88）调用；对照 `contracts/user/` 在 `mp-api` 回放，并发、限次与时效另有测试 |
| `mp-runtime` | 运行时基础：事件类型与契约、进程内事件总线、进度快照，`APScheduler` 语义的调度器（cron/interval/date 触发器、合并错过的触发、单实例、超时与取消、仪表盘数据模型），与 Python 版对拍 |
| `mp-outbox` | 持久副作用 Outbox：与 Python 版同表同格式的暂存、认领租约、退避重试与死信、逐处理器展开、恢复任务，出站 webhook 签名；可插拔主题处理器；下载事件处理完成后去掉载荷里的站点凭据，以前完成的记录分批补清（工单 #114） |
| `mp-fsworker` | 文件系统操作代理：`moviepilot fsworker` 子进程（与 Python `fsworker.py` 同协议）与父进程客户端（超时强杀、重试、复制进度断流判定） |
| `mp-storage` | 存储基础：`StorageBase` 接口与快照比对、`FileItem`、存储实例配置（旧版 ID、URI、规范化/保存/重置）、本地存储（经 `mp-fsworker` 的列目录、复制/移动/硬链接/软链接/写时复制整理方式，临时文件原子替换、超长文件名回退、跨设备回退、进度与取消）、文件浏览的安全子项名、自然排序与关键字匹配、`mimetypes` 与下载响应头；对照 `contracts/storage/` 逐场景回放 |
| `mp-meta` | 媒体标题与路径识别引擎：普通影视/动漫双分支识别、路径多级合并、17 个派生属性与离散集号、日式番剧期数修正、自定义识别词引擎、显式媒体标签解析、制作组/流媒体平台/自定义占位符/内容变体匹配（对照全部 P0 识别语料逐条零差异对拍） |
| `mp-filter` | 过滤规则、附加过滤与资源排序引擎：35 条内置规则集、规则布尔表达式解析/校验/错误诊断、延迟层级解析与多组串联 `pri_order`、基于 `jiff` 的发布时长与 `mp-meta` 集均大小校验、订阅附加过滤及 Web 短标签规范化、多维度资源稳定降序排序/分组去重与季集匹配（对照全部 P0 过滤语料与 `contracts/sort/` 逐条零差异对拍） |
| `mp-media` | 外部媒体数据客户端：TMDB v3（缓存键与 TTL、限流、连接重试、错误消息同 Python）、`TmdbApi` 与 `themoviedb` 模块的名称/年份/季/IMDb 匹配计划、Fanart 图片选择；豆瓣 Frodo 客户端（签名、UA 池、缓存与限流）与 `douban` 模块的匹配、详情、搜索、人物与补图；对照 `contracts/tmdb/`、`contracts/fanart/`、`contracts/douban/` 逐场景回放 |
| `mp-recognize` | 媒体识别链：元数据经 TMDB/豆瓣匹配组装 `MediaInfo`（与 Python `to_dict()` 一致的投影）、识别缓存（键、TTL、负缓存、JSON 持久化）、插件补充与名称辅助识别扩展点、共享识别查询/上报（去重、退避）与命中计数（写 `systemconfig`）、搜索前按来源补全别名与 TMDB 标准字段；媒体、人物与合集搜索；其他来源到 TMDB 的身份转换、共享关系客户端（缓存、冷却、在途上限）与按需查找协调（工单 #77）；按来源编号查相似、推荐、合集、演员、人物与参演作品，识别缓存的原子写入与配置重建后的交接（工单 #89）；对照 `contracts/recognition/`、`contracts/media_api/contracts/search_api/supplement.json` 逐场景回放 |
| `mp-naming` | 命名模板与目录规则：jinja2 兼容的重命名模板渲染（minijinja，补齐 Python 字符串格式化与常用过滤器）、命名变量字典与可复用的上下文构建、`get_rename_path`（插件命名事件与媒体库根目录约束）、`RENAME_FORMAT` 规范化、分类引用解析与分类路径校验、`DirectoryHelper` 目录匹配与媒体库/下载路径、同盘判断、整理目标路径（电视剧蓝光目录、特典、字幕改名）；对照 `contracts/naming/` 逐例对拍 |
| `mp-classify` | 二级分类策略引擎：pydantic 等价的策略结构校验、领域校验与重叠规则警告、媒体事实构造与规则求值（推荐/生效分类、标签、追踪）、跨来源事实补充（TMDB provider、超时、并发与 TTL 缓存）、识别结果收口（经 `mp-recognize` 的收口扩展点写入 `classification` 快照，无策略时兼容旧算法）、旧版 `category.yaml` 迁移与只读投影、目录配置的稳定 ID 引用校验、`MediaClassificationPolicy` 的事务化发布（`FOR UPDATE` + revision 比较）、有界历史与回滚、预览与近期历史影响分析；对照 `contracts/classification/` 逐例与逐场景回放 |
| `mp-downloader` | 下载器客户端：qBittorrent WebUI API（登录与会话过期重登、API 密钥、4.x/5.x 接口差异、添加链接/文件与站点 Cookie、查询、控制、标签、限速、文件优先级）与 MoviePilot 封装、按 `Downloaders` 系统配置初始化的模块（任务投影、路径映射、可整理筛选），对照 `contracts/qbittorrent/` 逐请求对拍 |
| `mp-download` | 下载器运行时与下载任务管理（工单 #52）：按 `Downloaders` 装配 qBittorrent 模块并随配置变更重载、下载器入口（列表、启停、标签、高级修改、删除、统计、根目录改名、`scheduler_job` 巡检）、按哈希可重入的下载器任务锁（`DOWNLOADER_TASK_LOCKS`）、任务管理服务（列表投影与普通用户过滤、高级修改与保存路径校验、识别归类的预览与执行：改根目录名并迁移保存路径）；下载待确认与失败记录规则和下载成功结算（工单 #54，`contracts/download_records/`）；接口对照 `contracts/download_tasks/` 在 `mp-api` 回放 |
| `mp-indexer` | 站点索引的通用 HTML 解析（工单 #62）：移植生产环境使用的 moviepilot-rust 扩展解析引擎（字段模板、过滤器、日期、促销倍率与 H&R、分类映射），扩展编译不了的 jQuery 伪类按 PyQuery 语义求值；`SiteSpider` 的搜索与浏览地址、能否搜索、登录与权限提示页识别、无服务端页码时的本地分页、按请求或站点类型补分类；HDWinG 促销补全的请求判断、载荷净化与回填；契约 `contracts/indexer_spider/` |
| `mp-site` | 站点仓储与站点管理（工单 #60）：站点键与地址规则（多级例外保留完整主机）、`site`/`siteuserdata`/`siteicon`/`sitestatistic` 四张表的仓储（与 Python 同表同格式，域名准入锁、SQLAlchemy 插入默认值与变更检测）、新增/更新/Cookie/优先级/删除/重置的写入命令与 `SiteUpdated`/`SiteDeleted` 事件、站点请求限流（访问间隔、次数窗口、站点下发冷却），并作为种子下载的站点限流实现；索引定义来自资源包（#63 的 `mp-resource` 注入）；对照 `contracts/site/` 逐例与逐步回放，接口在 `mp-api` 回放 |
| `mp-resource` | 站点资源服务（工单 #63）：组装闭源资源包辅助进程（`mp-sitebridge`，替身回调读部署配置、#60 的站点表、经 `mp-http` 发请求）、认证等级缓存（接进 `mp-auth` 与新增站点）、用户站点认证（参数规范化、定时任务 `user_auth` 与启动认证、辅助进程重启后重新认证）、资源包更新（清单检查、下载校验、待安装状态，与 Python 同目录同格式；确认安装后先用暂存副本试运行辅助进程自检，通过才替换资源目录并重启辅助进程，失败不替换旧版；定时任务 `system_update_check`）；对照 `contracts/site_resource/` 回放，接口在 `mp-api` 回放 |
| `mp-lxml` | 与 lxml 结果一致的 HTML 解析与 XPath 1.0 求值（工单 #68）：按 libxml2 的规则处理自动闭合、隐含元素、实体与脚本，供站点用户数据解析器沿用 Python 的定位表达式；对照 `contracts/lxml/` 逐例回放 |
| `mp-site-access` | 索引器模块与站点访问（工单 #67）：单站搜索与浏览（语言与资源包流控检查、关键词清洗、站点额度、失败分类、访问统计、媒体身份与站点凭据补全）、单页容量与检查点恢复、站点连接测试（逐跳重定向与凭据清除、登录与挑战页判断）、换票与临时下载地址刷新（接到 `mp-torrent` 的端口，错误脱敏）、种子身份与临时地址识别、旧配方换票响应与 NexusPHP 载荷加密；专站爬虫经 `AdapterRegistry` 按解析器名登记：HDWinG 与 API 型站点 ColaPT、FluxTorrent、海胆、HDArea、HDDolby、Milkie、M-Team（工单 #64）、猪猪（Piggo）、Rousi、SunnyPT、TNode、TorrentLeech、Yema（工单 #65），用 `FlareSolverr` 打开页面的 `SiteBrowser` 与验证码识别（工单 #70，内置浏览器已在 #118 去掉）；站点用户数据（工单 #68）：25 种站点模型的账户、流量、做种与未读消息解析（声明的模型取不到用户时改用三种通用模型），刷新入库、未读消息与低分享率通知（经 `mp-message` 发送）、站点图标缓存、站点更新后的后续处理；对照 `contracts/site_access/`、`contracts/site_api/`、`contracts/site_userdata/`、`contracts/site_data/`、`contracts/flaresolverr/` 逐例与逐场景回放，接口在 `mp-api` 回放 |
| `mp-cookiecloud` | CookieCloud（工单 #66）：CryptoJS 兼容的 AES 解密（错误文案与 Python 一致）、读取本地密文文件或远端服务并按站点域名归组 Cookie、把 Cookie 同步到站点表（连通的站点不动、失效的更新 Cookie、资源包支持的新站点探测登录后新增，直连失败经代理重试，黑名单）、本地服务的密文存取与有上限的 gzip 解压；`/cookiecloud/` 兼容服务在 `mp-api`，定时任务 `cookiecloud` 与配置热重载在 `moviepilot` 装配；对照 `contracts/cookiecloud/` 逐例与逐场景回放，接口在 `mp-api` 回放 |
| `mp-lxml` | 与 lxml 结果一致的 HTML 解析与 XPath 1.0 求值（工单 #68）：按 libxml2 的规则处理自动闭合、隐含元素、实体与脚本，供站点用户数据解析器沿用 Python 的定位表达式；对照 `contracts/lxml/` 逐例回放 |
| `mp-rss` | 站点 RSS 与种子缓存（工单 #69）：订阅报文解析（先按生产使用的 moviepilot-rust 扩展规则，失败时按 lxml 的容错规则解析）、过期提示识别、各站 RSS 链接配方与规范化、缺失地址补全与过期续期（验证通过且配置未变才保存，失败指数退避）、`TorrentsChain` 的站点首页与订阅刷新、媒体识别、按站点合并的 JSON 缓存、删除、清理与重新识别；要用 `FlareSolverr` 打开的站点经 `SiteBrowser` 端口（#70）；`/torrent/cache*` 接口在 `mp-api`，`SiteUpdated` 事件的补全在 `moviepilot` 装配；对照 `contracts/rss/` 逐例与逐场景回放 |
| `mp-library` | 媒体服务器接入（工单 #76）：按系统配置 `MediaServers` 装配 Emby 并随配置变更重载、媒体库与播放列表查询（图片地址带代理签名）、媒体库条目同步（逐条写 `mediaserveritem`、清理陈旧条目与已停用服务器）与按服务器的周期任务参数、媒体存在性来源 `ExistenceSource` 的生产实现（先 Emby，再按命名模板反推目录检查本地媒体库）；`/mediaserver` 接口在 `mp-api`，`mediaserver_sync` 任务、断线重连与配置热重载在 `moviepilot` 装配；对照 `contracts/mediaserver/` 逐例与逐场景回放 |
| `mp-image` | 图片代理（工单 #91）：地址检查（允许名单、媒体服务器受信主机、签名地址；拒绝内网、回环、元数据与各种内嵌 IPv4 的地址）、每跳重新检查并固定连接到检查过的地址、换来源即清除 Cookie 与 `Referer`、正文大小与总时限、按内容识别的图片类型、按哈希命名且不跟随符号链接的磁盘缓存、媒体服务器缩略图与 GitHub 镜像地址改写、通知图片签名 |
| `mp-maintenance` | 数据库备份与数据清理（工单 #94）：用 `pg_dump` 生成自定义格式的备份，先写临时文件、经 `pg_restore --list` 校验后才以 `0600` 发布，同一时间只有一个，超时或停机时结束子进程；口令只经子进程环境传递；保留份数与天数只删名字符合规则的备份，目录里的其他文件与符号链接都不碰；离线还原在单个事务里执行，失败时数据库不变。历史、消息、站点数据、订阅与下载记录、Outbox 和搜索任务按保留天数分批删除，每批一个事务，停机后可以重跑。接口 `/system/database/backups` 在 `mp-api`，定时任务与命令行 `moviepilot database {backup,list,verify,restore}` 在 `moviepilot`；对照 `contracts/maintenance/` 逐例与逐场景回放 |
| `mp-diagnosis` | 网络连通性测试与系统自检（工单 #93）。网络测试只接受目录里登记的目标，逐跳核对重定向（两种地址解析规则都要在登记范围内，换主机时不得是内网地址，直连固定在核对过的地址上），限制总时长与正文大小，结果与日志不含密钥、令牌和代理口令。自检的十一项各自限时、互不影响，只读；同一时刻只进行一次，并发请求共用结果，不会同时启动多个 `pg_restore`；输出前遮盖凭据。接口 `/system/nettest`、`/system/nettest/targets`、`/system/doctor` 在 `mp-api`，命令行 `moviepilot doctor [--json] [--fix] [--deep]` 在 `moviepilot`；对照 `contracts/diagnosis/` 逐例回放 |
| `mp-precheck` | 从 Python 版切换前的只读检查（工单 #109）：数据库版本与结构、四个队列是否排空、登录密钥、识别词与过滤规则和模板试编译、去掉的功能是否仍在使用、目录权限与剩余空间。会话与事务都设为只读，配置只读加载，不写任何文件、不联网；没查到的显示为「无法判断」，不算通过；输出统一去掉密钥。命令行 `moviepilot precheck [--json]` 在 `moviepilot`，用法见 `docs/precheck.md`；对照 `contracts/precheck/` 核对判断 |
| `mp-subscribe` | 订阅仓储与规则（工单 #72）：`subscribe`/`subscribehistory`/`subscribeactivity` 三张表的仓储（与 Python 同表同格式），新增、修改、状态、重置、删除、按媒体身份删除与完成等写命令及同一事务内的 Outbox 意图（行锁内推导修改，并发修改、完成与删除互斥），跨来源身份查找，洗版优先级、按集优先级与缺集计算，访问范围（管理员看全部，其他人只看自己的）；每轮执行的业务活动（工单 #78）：站点与资源的计数、最多 100 条资源明细、推迟后续记同一条活动，以及单个订阅的日志作用域；订阅链（工单 #79）：识别媒体并新增订阅（默认参数、二级分类、归属内查重、新增通知），元数据、总集数与剧集范围的定时检查（总集数回落先核对媒体库，行锁内按当前行推导）；下载治理与完成判定（工单 #80）：媒体库与缺集核对（查询失败或结果对不上时按未知处理，不完成也不改缺集）、待确认下载结算、入库进度、按集与全集洗版的完成、候选提交前的复核与剧集范围，行锁内按当前行完成（写历史、删除订阅与 Outbox 意图同一事务），删除站点与规则组后的引用清理，文件明细；共享候选的匹配（工单 #81）：按身份与标题路由候选、识别前裁剪、候选识别与身份复核、站点范围与过滤参数，供刷新与搜索（#82）共用；`/subscribe/` 下 20 个订阅接口与 4 个活动、日志接口在 `mp-api`；新订阅的自动搜索（#82）留端口，执行状态由 `mp-subscribe-queue` 提供；对照 `contracts/subscribe/`、`contracts/subscribe_activity/`、`contracts/subscribe_create/`、`contracts/subscribe_completion/` 逐例、逐步与逐请求回放 |
| `mp-subscribe-queue` | 订阅搜索的持久队列与站点预算（工单 #75）：`subscriptionsearchbatch`/`subscriptionsearchtask`/`subscriptionsitebudget`/`searchsession` 四张表的仓储（与 Python 同表同格式），入队去重、认领、续租、推迟、交还、取消与批次汇总，站点租约、请求间隔与失败冷却（实现 `mp-search` 的 `SiteBudget` 端口，搜索被丢弃时归还租约），搜索检查点的存取与编解码（格式 3，兼容 2），进程内执行准入，执行状态与批次进度投影；队列变更共用一把建议锁，锁次序固定；`/subscribe/execution/batches` 3 个接口在 `mp-api`；入队、收口、交还与取消在同一事务内更新订阅活动（失败只撤销活动部分），搜索与匹配轮次的汇总日志、任务收口规则（#78）；队列的消费者（#82）尚未接入；对照 `contracts/subscribe_execution/`、`contracts/subscribe_activity/` 逐例、逐步与逐请求回放，另有并发与杀进程恢复测试 |
| `mp-subscribe-refresh` | 订阅刷新（工单 #81）：按站点的每日时间片（每天 36 次，夜间 4 次）、最短间隔与失败冷却，可保存的排程快照（重启与配置变更后沿用，派发时先预留间隔）；首页抓取模式的自动刷新（有限并发访问到期站点，单站失败、超时或恐慌只延后该站，停机限时收尾）、手动与站点订阅模式的立即刷新；匹配轮次逐条取得执行准入、写自己的日志与活动；`/subscribe/refresh` 接口在 `mp-api`，定时任务 `subscribe_refresh` 在 `moviepilot` 装配；对照 `contracts/subscribe_refresh/` 逐例、逐步与逐场景回放 |
| `mp-subscribe-search` | 订阅搜索的执行（工单 #82）：跨缺集逐页搜索（每页先写检查点再续页、择优提交或交还队列，约 60 秒交还一次，恢复后不重复请求和提交；长时间等待的站点本轮跳过），持久队列的消费者（认领、续租、推迟、交还、取消与收口，多个消费者抢同一任务只执行一次，进程退出或租约过期后由别处接手，停机时放弃等待中的站点请求并交还任务），新增订阅、定时补搜与手动搜索的入队；交给下载器前核对任务租约、取消以及订阅是否仍在、已暂停或改了条件；与订阅刷新共用执行准入；`/subscribe/search` 接口在 `mp-api`，定时任务在 `moviepilot` 装配；对照 `contracts/subscribe_search/` 逐轮、逐步与逐场景回放 |
| `mp-search` | 多站点搜索核心（工单 #73）：搜索计划（关键词、缺集范围）、各站并发而站内串行的逐页调度、站点预算与活动记录端口、换词与提前停止的状态机、规则组过滤、媒体身份匹配与同名消歧、去重、上下文投影与进度事件，订阅与手动分页共用的逐页来源（`SearchSources`）及目标收集屏障；丢弃搜索即取消在途请求，单站失败不影响其他站，纯音乐站点不参与；删除站点后清理搜索站点由 `moviepilot` 装配。搜索服务（工单 #74，`SearchService`）：按标题与按媒体搜索、手动逐页搜索（来源标识、续页与页摘要）、上次搜索的参数归一与结果缓存（全局与按用户，临时目录下的 JSON 文件），订阅的跨缺集搜索在 `mp-subscribe-search`；对照 `contracts/search/`、`contracts/search_api/` 逐条与逐场景回放 |
| `mp-notify` | 消息渠道客户端：企业微信自建应用（令牌缓存、发送、素材、菜单、WXBizMsgCrypt 回调加解密）、Telegram Bot API（格式化、按钮、分块、429 冷却、更新与回调处理）、微信 ClawBot iLink（报文候选、AES-128-ECB 媒体上传、二维码登录、轮询解析），三渠道入站解析与 SystemConfig `Notifications` 接线；对照 `contracts/notify/` 回放对拍 |
| `mp-message` | 消息通知的发送（工单 #87）：通知模板的沙箱渲染（系统配置 `NotificationTemplates`，与 Python 相同的变量与 Jinja 写法）、按通知开关 `NotificationSwitchs` 与用户绑定决定接收人、发送时段 `NotificationSendTime` 与排队、同时发往三个渠道且互不影响、持久通知的确认与重试、消息历史与可见范围、网页实时消息、渠道配置的校验脱敏与扫码登录管理；渠道消息的接收（工单 #88）：Telegram 与微信 `ClawBot` 长轮询、企业微信回调的验签解密，重复投递只处理一次，随配置重载切换，停机时等在途处理结束；对照 `contracts/message/` 逐例回放，发送链路用本机替身验证 |
| `mp-interaction` | 聊天里的交互与命令（工单 #88）：渠道成员的「申请使用」与关联码，媒体搜索、订阅与下载的对话（按钮与翻页，会话属于本人且 24 小时过期），`/sites`、`/subscribes` 的列表操作，`/redo` 与整理失败处理，命令清单、渠道菜单与执行；每次操作按当前授权检查，业务动作由 `mp-api` 接到现有的搜索、下载、订阅、站点与整理；对照 `contracts/interaction/` 逐步回放，完整流程见 `moviepilot` 的 `acceptance/chat.rs` |
| `mp-mcp` | 外部智能体的 MCP 服务（工单 #95）：JSON-RPC 协议、操作目录与参数合同、按密钥收窄的权限、一次性确认令牌、结果脱敏与截断、下载器与媒体服务器的固定动作、只读会话保证的数据库工具（存有凭据的表要显式允许，工单 #114）、中心资料检索、编译进程序的 Skill 与文档；操作由 `mp-api` 在进程内调用同一套接口，照常经过鉴权。没有对应接口的 17 个操作不提供（名单见 `src/catalog.rs`）；对照 `contracts/mcp/` 逐条回放 |
| `mp-plugin` | 内置插件框架（工单 #98）：插件编译进程序，沿用 Python 版的标识、配置（`plugininstance`）与数据（`plugindata`）；登记信息、加载与启停、重载、重置、停机，广播事件、定时服务、命令、延迟任务、表单、数据页、仪表盘与自带接口，日志写 `logs/plugins/<标识>.log` 并按实例设等级；单个插件出错或崩溃不影响别处。没装过或没启用的插件不会运行。触发点的取舍与“怎样新增一个内置插件”见 `src/lib.rs`；对照 `contracts/plugin/` 逐步回放。具体插件由 #99 到 #105 加入，登记在 `moviepilot` 的 `src/plugins.rs` |
| `mp-plugin-downloadtag` | 内置插件“下载任务分类与标签”（工单 #99，标识 `DownloadSiteTag`）：给 qBittorrent 任务加站点标签、剧名标签和电影/电视/动漫分类，下载添加时即时处理，也按计划补全旧任务与辅种，可选清理没有任务使用的标签；沿用原插件的配置与识别缓存，默认停用。只移除、删除本插件自己写法的标签，不覆盖已有分类；逐条条件与有意差异见 `src/lib.rs`；对照 `contracts/download_tag/` 逐请求回放 |
| `mp-plugin-downloaderhelper` | 内置插件“下载器助手”（工单 #102，标识 `DownloaderHelper`）：给 qBittorrent 任务自动加 BT/PT、站点与非全选标签，恢复已完成而停着的任务，源文件删掉后删除对应的任务与辅种，另有活动种子与实时速率两类仪表盘；沿用原插件的配置，默认停用。自动删种另有开关，条件比原插件严，分不清时不删；条件表、修正的误删与有意差异见 `src/lib.rs`；对照 `contracts/downloader_helper/` 逐步回放 |
| `mp-plugin-episodegroup` | 内置插件“TMDB 剧集组刮削”（工单 #103，标识 `EpisodeGroupMeta`）：整理完成一部剧后按 TMDB 剧集组改写 Emby 里各集的标题、简介、评分与分集图，图也可以写进媒体目录；自动匹配或在数据页选剧集组，同一部剧的连续入库合并成一次；沿用原插件的配置与待处理数据，默认停用，只支持 Emby。按集号对应，确定是这部剧、分集列表取全、内容有变化才写，不清空已有内容，不盖掉所有者换的图；写入条件表与有意差异见 `src/lib.rs`；对照 `contracts/episode_group/` 逐步回放 |
| `mp-plugin-identifiers` | 内置插件：共享识别词（`RemoteIdentifiers`）与识别词单向同步（`USyncIdentifiers`），工单 #101。前者按 cron 拉取共享词表写进全局识别词，后者把订阅自带的识别词同步到全局识别词。只换掉有记录证明是自己写的行，不动手写的识别词；读改写在一个事务里，与设置页保存互相排队；下载失败、网页、空内容或过大时保持原样。原插件误删误改的情形与对应规则见 `src/lib.rs`；对照 `contracts/plugin_identifiers/` 逐步回放 |
| `mp-plugin-signin` | 内置插件“站点自动签到”（`AutoSignIn`），工单 #105。按周期给选中的站点签到或打开首页保持登录，六个站点有专用签到，其余走通用签到，看到明确的完成提示才算成功；Cookie 不随跳转发到别的主机，失效时只提示用 CookieCloud 同步或手动更新（用账号自动登录的 `SiteRefresh` 已在 #118 去掉）。沿用原插件 3.0.20 与 2.6.1 的配置与数据，默认停用。站点表、切换后的变化与退回办法见 `src/lib.rs`；对照 `contracts/signin/` 逐步回放 |
| `mp-plugin-sitestatistic` | 内置插件“站点数据统计”（工单 #104，标识 `SiteStatistic`）：把站点数据刷新写入的读数做成数据页与仪表盘（汇总、每日增量图、各站点明细），全部站点刷新完后发一条统计通知，内容没有变化不重复发；另有一个按域名刷新单个站点的接口（API 密钥）。沿用原插件的配置与数据，默认停用。原插件在同名站点、同一天多条读数、上传量相同时算错或漏列的情形已修正，逐条见 `src/lib.rs`；对照 `contracts/site_statistic/` 逐步回放 |
| `mp-plugin-subscribegroup` | 内置插件“订阅规则自动填充”（工单 #100，标识 `SubscribeGroup`）：添加订阅后按二级分类套用规则，电视剧下载后把种子的分辨率、质量、特效、制作组与站点填进订阅里空着的字段；沿用原插件的配置与历史，默认停用。用户自己填的一律保留，事件重复投递不会重复处理，写回不发事件；逐条条件与有意差异见 `src/lib.rs`；对照 `contracts/subscribe_group/` 逐步回放 |
| `mp-scrape` | 刮削与 NFO：`minidom.toprettyxml` 逐字节一致的 NFO 生成（TMDB 电影/剧集/季/单集、豆瓣、通用刮削器）、TMDB/豆瓣/Fanart 图片清单与补图、模块分派与图片合并、刮削开关（`ScrapingSwitchs`）、图片命名/落盘位置/别名与“同类图片已存在”判断、下载图片的校验与格式规范（JPEG/PNG 原样、WebP 转 PNG、安全的 SVG）、刮削链（文件/目录/原盘/剧集/季/集、元数据刮削事件）与整理批次的刮削事件聚合；允许读写的目录范围（不跟随越界的符号链接）、单项失败继续其余、同一目录树排队与停机中断（工单 #90）；整理后的自动刮削由 `mp-transfer-flow` 按批次发事件、`mp-api` 组装刮削链处理（工单 #113）；对照 `contracts/scraping/` 逐例与逐场景回放 |
| `mp-history` | 整理与下载历史仓储（sqlx，与 Python 同表同格式）：整理历史的查询、标题分词/通配搜索、统计与写入，下载历史与下载文件，待整理任务的准入、租约认领/心跳/释放与过期接管（CAS 条件更新），执行步骤与结算回执，AI 复核队列的入队/认领/重放/结算；历史应用层（删除连带清理文件、清理确认、失败与损坏记录丢弃、重新规划前置检查、手动登记与审计）；对照 `contracts/history/` 逐步与逐场景回放 |
| `mp-transfer` | 整理状态机一（准入与规划）：规划输入、计划项、提供方快照与规划检查点的校验、规范 JSON 与指纹（与 Python 同格式），持久准入（幂等、冲突、显式重做替换）、租约认领/心跳/释放与过期接管（CAS 条件更新与租约围栏），规划检查点推进与规划失败记录，宿主规划（目录解析、目标路径、特典与叶子枚举、有效分类），执行快照投影、人工身份授权与 AI 接管判定，重新规划的规划输入改写，启动回放与恢复心跳；对照 `contracts/transfer/` 逐例与逐步回放 |
| `mp-transfer-exec` | 整理状态机二：执行与结算（工单 #47）。冻结计划的持久步骤执行（准备/开始/完成/失败续跑/延期/耗尽，租约 fencing，遗留 STARTED 步骤按外部观测恢复或转人工复核），本地存储上的复制/移动/硬链接/软链接与 never/always/size/latest 覆盖，剧集附加文件；整理结果与历史/结算回执原子结算（结算中断可重放），失败重试预算与人工复核判定/放弃；结算事务内附加写入（`SettlementEffects`）与提交后动作（`TransferFollowup`）钩子；契约 `contracts/transfer_execution/`，另有杀进程崩溃恢复验收 |
| `mp-transfer-flow` | 整理工作流入口与整理队列（工单 #50）：`do_transfer` 请求阶段（存储身份绑定、媒体身份校验、候选收集与过滤、历史闸门、逐文件元数据与集数定位模板、下载历史关联、提交回执）、识别与 #46 准入规划、#47 执行结算的单任务收口；整理作业视图（`/transfer/queue/page` 投影、失活清理）、后台整理队列（`TRANSFER_THREADS` 个 worker）与恢复回放下游（`ReplaySink`），目录监控的整理准入（`TransferIntake`），结算钩子接入 #48 的 `transfer.*` 结果事件与结算后续处理（前台手动整理的成功结算不通知）；对照 `contracts/transfer_workflow/` 逐例与逐场景回放，另有同步/队列/重启恢复的端到端测试；整理批次（工单 #113）：批次内任务全部结束后先释放等待的成功通知，再按目标目录各发一个 `metadata.scrape` 事件，恢复回放的任务在作业结束时直接发出，对照 `contracts/transfer_scrape/` 逐场景回放；聊天里的重新整理（工单 #88）：清理失败记录或旧结果后重新整理；下载器整理联动（工单 #59）：定时整理已完成下载任务（作业视图去重、下载历史识别、监控目录覆盖判断、扫描大小记录），结算后打“已整理”标签，移动成功后删种（未整理媒体残留时保留、删种失败记清理状态并通知）与源空目录清理，对照 `contracts/download_transfer/` 在 `mp-api` 回放，另有有状态模拟 qBittorrent 上的端到端测试（含杀进程后恢复） |
| `mp-monitor` | 目录监控：远程存储快照轮询（快照持久化、对比、游标与部分失败、连续失败告警、动态间隔）、本地目录监控线程（notify，快速/兼容模式决策、整体移入目录的展开与延迟重扫、文件稳定性队列、退避重启）、事件分发（下载临时文件过滤、蓝光原盘折叠、去重、整理历史查重闸、失败重试队列）、健康检查（静默失效与线程退出重建、启动失败退避重试、挂载无响应隔离与探测恢复、补偿扫描）与生命周期；整理准入经 `TransferIntake` 端口接入；对照 `contracts/monitor/` 逐例与逐场景回放 |
| `mp-transfer-manual` | 手动整理、目的路径、集数定位推荐与完整整理队列的纯逻辑（工单 #51）：手动整理的请求整理（媒体类型、集数定位、历史还原的季集）与响应组装（提交回执、单项与批量预览、失败文案），目的路径匹配，集数定位模板推荐（自定义规则优先，否则以 `anitopy` 移植的集数为第一候选、与原生识别交叉校验的智能分析），`TransferJob`/`MediaInfo`/`MetaInfo`/`FileItem` 等响应模型投影；对照 `contracts/transfer_api/` 逐例回放 |
| `mp-transfer-followup` | 整理结算后的后续处理：整理失败 AI 队列用例（入队资格与接管校验、租约认领与身份修正授权、幂等回写、经 `mp-transfer` 重新规划、计次转人工，队列记录与出站 webhook 同一事务写入），失败与成功通知的文案、渲染、按钮与回调解析、分组键与成功合并、失败自动入队，批次等待与 30 秒静默窗口的通知聚合器，结算事务内暂存 `transfer.*` 结果事件（`TransferResultEffects`）与结算提交后的 AI 接管和通知聚合（`TransferResultFollowup`），`transfer.*` Outbox 父主题展开与 `webhook.delivery` 签名投递；对照 `contracts/transfer_followup/` 逐步与逐场景回放 |
| `mp-api` | axum 路由：健康探针，`/login`、`/mfa`、`/auth` 认证接口，登录后外壳、用户与系统设置的只读接口，存储实例与文件管理接口（`/storage`），整理命名推荐与预览（`/transfer/name`），二级分类策略的读取、校验、预览、影响分析、发布、历史与回滚（`/media/classification`）；下载与整理历史的查询、删除（可连带删源/目标文件）、清空、清理确认、丢弃损坏记录、重新规划入口与手动登记（`/history`），仪表盘统计与整理趋势（`/dashboard/statistic`、`/dashboard/transfer`）；整理失败 AI 队列的列表、认领与回写（`/transfer/ai-queue`）；整理人工复核的查询、判定与放弃（`/transfer/tasks/*/manual-review`）与手动整理成功历史检测（`/transfer/manual/history`）；手动整理、目的路径匹配与集数定位推荐（`POST /transfer/manual`、`/transfer/manual/target-path`、`/transfer/episode-format/recommend`），完整整理队列、队列窗口与取消（`GET /transfer/queue`、`/transfer/queue/page`、`DELETE /transfer/queue`），立即执行下载器文件整理（`GET /transfer/now`）与按任务 ID 启动定时服务（`/system/runscheduler`、`/system/runscheduler2`）及整理工作流的组合（识别端口、配置来源）；下载任务管理（`/download/*` 8 个接口）与下载器仪表盘统计（`/dashboard/downloader`，速率、累计量与下载目录剩余空间，btrfs 按文件系统去重）；媒体服务器的媒体库、最新入库、继续观看、单集编号与存在性（`/mediaserver/*` 8 个接口）；媒体搜索、详情、季与剧集组、共享关系查询与按需查找、批量入库与订阅状态（`/media/*` 8 个接口，工单 #77）；标题与文件路径识别、手动刮削与过滤规则测试（`/media/recognize`、`/media/recognize2`、`/media/recognize_file`、`/media/recognize_file2`、`/media/scrape/{storage}`、`/system/ruletest`，工单 #90）；TMDB 与豆瓣资料（`/tmdb/*` 11 个、`/douban/*` 5 个接口，工单 #89：季、集、相似、推荐、合集、演员与人物，TMDB 识别缓存的查看、删除与清空仅超级管理员，改动立即落盘）；站点资源搜索与上次搜索（`/search/*` 6 个接口，两个 `stream` 为 SSE：事件合并、心跳、断开即取消搜索）；站点 Cookie 不随搜索结果与站点资源发给前端，搜索结果的下载地址（可能带 passkey 或 API 密钥）换成加密串，下载时由服务端还原并补上 Cookie（有意与 Python 不同，见 `torrent_secrets.rs`）；订阅搜索批次的进度与取消（`/subscribe/execution/batches` 3 个接口）；系统设置、识别词与过滤规则的保存（`/system/env`、`/system/setting/{key}`、`/system/settings`、`/system/identifiers`、`/rule/*`，共 14 个接口，工单 #85：原子写 `app.env`、事务内改写系统配置、删除或改名规则组时级联更新引用，提交后广播 `ConfigChanged`）；订阅的业务活动与执行日志（`/subscribe/{subscription_id}/activity`、`/logs` 4 个接口，日志实时流定期重新核对令牌与归属）；新增订阅、Seerr 通知与元数据检查（`POST /subscribe/`、`/subscribe/seerr`、`/subscribe/check`，工单 #79）；立即刷新订阅站点（`/subscribe/refresh`，工单 #81）；手动搜索全部或单个订阅（`/subscribe/search`、`/subscribe/search/{subscribe_id}`，工单 #82）；消息历史、通知中心与通知渠道的保存和管理（`/message/{history,web,notification}`、`/notification/{config,manage}` 6 个接口，工单 #87：响应不带渠道凭据），渠道消息的接收、网页消息、命令清单与执行（`/message/`、`/message/web`、`/message/commands`、`/message/commands/run`）与 Emby 回调（`/webhook/`），共 7 个接口（工单 #88）与网页实时消息（`GET /system/message`）；用户的新增、修改、删除，本人资料、头像与个人配置的写入（`/user`，头像按内容识别类型并限制大小）与渠道成员的关联码、审批和直接授权（`/authorization` 4 个接口），工单 #86；图片代理、图片缓存与通知图片（`/system/img/{proxy}`、`/system/cache/image`、`/system/notification-image`，工单 #91）；数据库备份的列出、创建、校验与删除（`/system/database/backups` 4 个接口，工单 #94，仅超级管理员）；日志的实时流、全文、下载与末尾查询，处理进度流，重启，模块连接测试，进程列表与网络流量（`/system/logging`、`/system/logs/read`、`/system/progress/{process_type}`、`/system/restart`、`/system/moduletest/{moduleid}`、`/dashboard/{processes,network,network2}` 等 9 个接口，工单 #92）；个人 MCP 密钥的创建、查看、吊销与管理员审计（`/mcp/keys` 5 个接口）和 MCP 服务（`/mcp`、`/mcp/tools` 6 个接口，`API_TOKEN` 或个人密钥），工单 #95；接口文档（`{API_V1_STR}/openapi.json`、`/docs`、`/docs/oauth2-redirect`、`/redoc`，工单 #96：由 `API_DOCS_ENABLE` 控制，默认关闭，只列已实现的接口，压缩后编进程序）；统一响应、分页与错误格式，路由登记与鉴权，可复用的鉴权提取器；已实现接口清单见 `docs/api-coverage.json`，与 Python 的差异见 `docs/p8-acceptance.md` |
| `moviepilot` | 可执行文件：启动时依次准备数据库、媒体识别链与二级分类、认证、事件总线、Outbox 恢复（登记整理结果主题与 webhook 投递处理器）与定时服务、整理队列与待处理整理恢复（结算注入整理结果事件与结算后续处理）、目录监控（配置变更事件触发热重载）、配置热重载（下载器、媒体服务器、识别链与媒体来源、整理扩展名、通知渠道与发送时段、定时服务、日志；仍需重启的设置见 `mp-api` 的 `config_write.rs`）、下载器模块（登记每 10 分钟的 `scheduler_job`，顺带保存 TMDB 识别缓存）、媒体服务器模块（`scheduler_job` 断线重连，`mediaserver_sync` 手动任务与按服务器的周期同步）、数据库备份、数据表清理与手动缓存清理（`database_backup`、`data_cleanup` 默认不启用，`clear_cache` 只能手动执行）、订阅刷新（`subscribe_refresh`：首页抓取模式每分钟检查到期站点，站点订阅模式按 `SUBSCRIBE_RSS_INTERVAL`）、订阅搜索（`subscribe_search` 在 `SUBSCRIBE_SEARCH` 开启时按 `SUBSCRIBE_SEARCH_INTERVAL` 补搜到期订阅，`new_subscribe_search` 补搜新增订阅，`subscribe_search_queue` 执行持久队列）、下载器整理联动（每 5 分钟的下载文件整理 `transfer`，可持久恢复；删除下载源文件后从下载器删除任务）、站点删除后清理搜索站点后才就绪；随后开始接收渠道消息与命令，停机时先停止接收并等在途处理结束（工单 #88）；停机时在途请求最多再等 60 秒，请求重启时以退出码 75 退出（见下文“重启”）；`moviepilot fsworker` 子命令 |

`contracts/` 是从 Python 版导出的契约基准，见其中的 README。

## 开发

工具链由 `rust-toolchain.toml` 固定，rustup 会自动安装。提交前跑与 CI 相同的检查：

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
python3 scripts/run_tests.py
cargo deny check advisories bans licenses sources
python3 scripts/check_contracts.py
```

`scripts/run_tests.py` 编译并同时运行全部测试程序，内容与 `cargo test --workspace --all-targets --locked` 相同，只是快几倍；
只跑一部分时照常用 `cargo test -p <crate>`。

新增、删除路由后运行 `scripts/update_api_docs.sh`（需要数据库），重写接口文档、`docs/api-coverage.json` 与 `docs/p8-acceptance.md`，提交改动的文件；
没有更新时 `mp-api` 的测试报错。

真实镜像的全流程验收在 `docker/acceptance/`，运行方法与结果见 [`docs/p9-acceptance.md`](docs/p9-acceptance.md)。
用生产库副本演练的步骤见 [`docs/drill.md`](docs/drill.md)（脚本在 `docker/drill/`），正式切换的草稿见 [`docs/cutover.md`](docs/cutover.md)。

`mp-api` 的认证、只读、存储、整理命名与二级分类接口测试、`mp-outbox` 的存储测试与 `mp-db` 一样需要数据库。

需要数据库的测试读取 `MOVIEPILOT_TEST_PG_URL`（可建库的管理连接串，只连一次性实例），未设置时直接失败、不跳过。
每个测试建一个临时库并在结束时删除，库名前缀取 `MOVIEPILOT_TEST_PG_PREFIX`（默认 `mprstest`）。
`cargo test -p mp-db -- --ignored` 另跑一个老库用例，需要 `MOVIEPILOT_TEST_PG_LEGACY_TEMPLATE` 指定停在旧 revision 的 Python 版库作模板（只读复制）。

目前不用 sqlx 的查询宏；以后用到时提交 `cargo sqlx prepare --workspace` 生成的 `.sqlx/`，CI 已设 `SQLX_OFFLINE=true`。

`mp-sitebridge` 的测试用系统 `python3`（或 `MP_SITEBRIDGE_TEST_PYTHON`）运行辅助脚本，只用标准库。

## 用 FlareSolverr 打开站点

没有内置浏览器。站点编辑里的「用 FlareSolverr 打开」（数据库里的 `render`，Python 版叫“浏览器仿真”）打开后，测试站点、签到和生成
RSS 时把页面交给外接的 [FlareSolverr](https://github.com/FlareSolverr/FlareSolverr) 打开，地址在「设定 → 站点」填写（`FLARESOLVERR_URL`）。
没有填写时这几处都会说明原因，不改用普通请求。`BROWSER_EMULATION` 与 `CLOAKBROWSER_*` 仍能读写、原样留在 `app.env` 里，但不再使用。

不能再用账号密码登录取 Cookie。Cookie 失效时用 CookieCloud 同步，或在站点编辑里手动更新。

## 重启

`GET /system/restart` 不自己拉起新进程：主程序走与停止相同的停机流程，然后以退出码 75 退出，由外层重新启动。只在确认外层会这样做时
受理，否则返回“当前运行环境不支持重启操作！”（聊天命令 `/restart` 用同一套判断，不受理时把原因回复给用户）：

| 部署方式 | 要求 |
|---|---|
| 镜像 `moviepilot-rs`（[`docs/image.md`](docs/image.md)） | 无需设置：入口脚本在同一个容器里重新启动主程序，不依赖重启策略 |
| Docker，主程序是容器的主进程 | 重启策略为 `unless-stopped`、`always` 或 `on-failure`，并设置环境变量 `MOVIEPILOT_RESTART_MANAGED=true` |
| supervisord（如现有 Python 镜像的布局） | 程序的 `autorestart` 为 `true` 或 `unexpected`（75 不在 `exitcodes` 里）；自动识别，不用设置变量 |
| systemd | `Restart=on-failure` 或 `always`，并设置 `MOVIEPILOT_RESTART_MANAGED=true` |

没有重启策略时不要设置该变量，否则点重启之后服务不会回来。停机最长可能接近两分钟，外层的停止时限（如 `stop_grace_period`、`stopwaitsecs`）
应留足。

SIGTERM 与 SIGINT 走同一套停机流程，正常停止时退出码为 0。停机期间再次收到信号只记日志，不会缩短等待。

## 数据库接管

启动时（`mp_db::prepare_database`）在一个事务里、持 advisory lock 判断库的状态，失败整体回滚，库不留半成品：

| 库的状态 | 处理 |
|---|---|
| 空库 | 全新安装：执行全部迁移，写 `alembic_version` = 基线 revision，写入与官方版全新安装对应的初始数据（`crates/mp-db/sql/fresh_install_seed.sql`） |
| `alembic_version` = 基线 revision（`contracts/schema/baseline.revision`），sqlx 未登记 | 只登记 `0001_baseline`，不执行它的 SQL；再执行之后的迁移 |
| sqlx 已登记 | 执行之后的迁移，并要求 `alembic_version` 仍为基线 revision |
| 其他 revision、多条版本记录、有业务表却没有版本记录 | 拒绝启动，说明版本相差多少、该怎么办 |

基线是官方版 v3.3.7–v3.3.9 的数据库结构（`f3a7c1d9e2b4`，工单 #120）。官方版以后的发布可能再改结构，那时要重新核对并更换基线，在此之前拒绝接管。
`0002_rust_additions` 补上官方版没有、Rust 版自己要用的 `transferaiqueue` 表和 `mcpapikey.operations` 列。两个查询用的索引（`crates/mp-db/sql/lookup_indexes.sql`）每次启动补建，不登记为迁移；库里有不认识的迁移记录时照常启动，方便换回旧镜像。接管之后的迁移**只允许新增**表、索引和可空（或有默认值）的列，
不改动官方版已有的表、列和数据：`alembic_version` 一直保留，官方版仍可在同一个库上启动（可回退切换）。`crates/mp-db/migrations/0001_baseline.sql`
必须与 `contracts/schema/baseline.sql` 逐字节一致（编译期校验）；已经用它接管过正式库之后不能再改，否则那些库校验和不符、拒绝启动。

本地运行（配置目录默认是可执行文件旁的 `config/`，secrets 目录默认 `/run/secrets`，本地建议显式指定）：

```bash
CONFIG_DIR=/tmp/moviepilot-config MOVIEPILOT_SECRETS_DIR=false HOST=127.0.0.1 PORT=3001 cargo run -p moviepilot
```

## 许可

GPL-3.0，与上游 MoviePilot 及复用的 moviepilot-rust 代码一致。
