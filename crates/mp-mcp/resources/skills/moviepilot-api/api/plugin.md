# Plugin APIs

Installed plugins, configuration, enabling, runtime data, and log levels.

## Operations

### `plugin.capabilities`
`GET /api/v1/plugin/runtime/capabilities`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 查看已安装插件公开的运行时能力。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: none
- `query`: `plugin_id` (string|null): 精确的已安装插件或市场插件标识。
- `body`: none

### `plugin.config.get`
`GET /api/v1/plugin/form/{plugin_id}`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 读取已加载插件的配置表单，以及合并已保存值后的默认配置。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: none

### `plugin.config.update`
`PUT /api/v1/plugin/{plugin_id}`; policy effect: `reversible_write`; MCP tool: `moviepilot_api_write`.
Purpose: 替换已安装插件的完整配置并立即应用。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body*` (object): 完整的插件配置对象。先调用 plugin.config.get，复制返回的配置模型，仅修改目标键后提交完整对象；只有需要删除某个键时才省略该键。更新成功后会重新初始化插件，并刷新命令、任务和路由。

### `plugin.data`
`GET /api/v1/plugin/runtime/{plugin_id}/data`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 读取插件持久化数据的有界预览。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: `key` (string|null): 用于缩小预览范围的可选精确插件数据键。; `max_chars` (integer|null): 最多返回的序列化插件数据字符数。
- `body`: none

### `plugin.installed`
`GET /api/v1/plugin/`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 列出已安装插件及其运行状态。
Identity scope: `admin`; required role: `system_admin`.
- `response`: `data` remains a list; omitting both `page` and `count` keeps the complete legacy result. `collection.result_count` reports the returned items and `collection.total_count` reports the exact pre-pagination total. For counts or summaries, send `page=1,count=1`, read `collection.total_count`, and do not fall back to a database query because the item preview was truncated.
- `path_params`: none
- `query`: `count` (integer|null): 旧版完整列表接口的可选每页条数；提供 page 或 count 即启用分页，此时省略 count 使用 50 条。; `force` (boolean; default `False`): 为 true 时强制刷新市场或安装插件。; `max_results` (integer|null): 插件目录结果数上限，范围 1 至 200；省略时返回完整目录。; `page` (integer|null): 旧版完整列表接口的可选页码，从 1 开始；同时省略 page 和 count 时保留原有完整结果。; `query` (string|null): 可选关键词，匹配插件标识、名称、说明和作者，不区分大小写。; `state*` (string=installed): 固定为 installed，仅选择该状态的插件目录条目。
- `body`: none

### `plugin.instance.set_enabled`
`POST /api/v1/plugin/instance/{instance_id}/enabled`; policy effect: `reversible_write`; MCP tool: `moviepilot_api_write`.
Purpose: 启用或停用插件本体或分身；停用只停止运行，保留配置以便以后重新启用。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `instance_id*` (string): plugin.loglevel.get 返回的精确插件实例标识。
- `query`: none
- `body`: `enabled*` (boolean): 目标启用状态；置假即停用，业务参数与展示信息原样留存等待再次启用

### `plugin.loglevel.clear`
`DELETE /api/v1/plugin/loglevel/{plugin_id}/{instance_id}`; policy effect: `reversible_write`; MCP tool: `moviepilot_api_write`.
Purpose: 清除插件实例日志等级覆盖，立即恢复跟随全局等级。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `instance_id*` (string): plugin.loglevel.get 返回的精确插件实例标识。; `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: none

### `plugin.loglevel.get`
`GET /api/v1/plugin/loglevel/{plugin_id}`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 列出指定插件的本体与分身，以及各实例配置和实际生效的日志等级。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: none

### `plugin.loglevel.set`
`PUT /api/v1/plugin/loglevel/{plugin_id}/{instance_id}`; policy effect: `reversible_write`; MCP tool: `moviepilot_api_write`.
Purpose: 设置插件实例日志等级覆盖，立即生效且不再跟随全局等级。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `instance_id*` (string): plugin.loglevel.get 返回的精确插件实例标识。; `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: `expires_at` (string|null): 覆盖失效时间，None 表示不过期；不带时区时按 UTC 解读; `level*` (string): 目标日志等级，如 DEBUG、INFO、WARNING、ERROR、CRITICAL

### `plugin.reload`
`POST /api/v1/plugin/reload/{plugin_id}`; policy effect: `external_side_effect`; MCP tool: `moviepilot_api_write`.
Purpose: 将一个已安装插件重新加载到当前进程。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: none

### `plugin.reset`
`GET /api/v1/plugin/reset/{plugin_id}`; policy effect: `destructive_write`; MCP tool: `moviepilot_api_dangerous`.
Purpose: 删除插件已保存的配置与数据，并恢复默认运行状态。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: `plugin_id*` (string): 精确的已安装插件或市场插件标识。
- `query`: none
- `body`: none

### `plugin.runtime.status`
`GET /api/v1/plugin/runtime`; policy effect: `safe_read`; MCP tool: `moviepilot_api_read`.
Purpose: 读取插件运行时的收敛、加载和失败状态。
Identity scope: `admin`; required role: `system_admin`.
- `path_params`: none
- `query`: none
- `body`: none

## Body Models

This category document is self-contained: the shared models below are included so the Agent does not need a second Skill document before calling the API.

### `ClassificationFacts`
自动分类策略求值的规范化媒体事实。
- `extensions` (object): 按数据源命名空间隔离的插件扩展事实
- `field_sources` (object): 跨来源补充事实到实际 provider 的映射
- `identity*` (ClassificationIdentityFacts): 分类事实使用的稳定来源原生媒体身份。
- `media*` (ClassificationMediaFacts): 分类预览使用的媒体元数据输入。

### `ClassificationFactsPreviewInput`
直接提供给分类预览的规范化事实。
- `facts*` (ClassificationFacts): 分类预览时求值的规范化媒体事实。
- `kind` (string=facts; default `facts`): 预览输入类型

### `ClassificationIdentityFacts`
分类求值使用的稳定来源原生身份。
- `media_id*` (string): 当前数据源原生媒体 ID
- `media_source*` (string): 当前主身份数据源

### `ClassificationMediaFacts`
分类规则使用的规范化电影、电视剧或共用媒体事实。
- `adult` (boolean|null): 是否为成人内容
- `companies` (array<string>|null): 出品公司或工作室名称
- `content_rating` (string|null): 内容分级
- `countries` (array<string>|null): 标准国家或地区代码
- `genre_keys` (array<string>|null): MoviePilot 规范化类型键
- `genre_names` (array<string>|null): 数据源提供的类型名称
- `language` (string|null): 标准语言代码
- `networks` (array<string>|null): 电视台或播出平台名称
- `runtime` (integer|null): 影视时长，单位为分钟
- `title` (string|null): 标准媒体标题
- `type*` (string): 标准媒体类型
- `year` (integer|null): 标准发行或首播年份

### `ClassificationMediaPreviewInput`
提供给分类预览的选定媒体搜索结果。
- `kind` (string=media; default `media`): 预览输入类型
- `media*` (object): 从媒体搜索结果选择的媒体信息

### `ClassificationPolicy-Input`
完整且带版本的自动媒体分类策略。
- `categories` (array<ClassificationCategory>): 稳定分类定义列表
- `enrichment_mode` (string(primary_only,enrich_missing); default `primary_only`): 缺失标准事实的跨来源补充模式
- `fallbacks` (object): 各媒体类型的兜底分类 ID
- `field_aliases` (object): 字段值别名到规范值的映射
- `mode` (string=first_match; default `first_match`): 主分类规则求值模式
- `revision` (integer; default `0`; minimum `0.0`): 已发布策略修订号
- `rules` (array<ClassificationRule-Input>): 全局有序规则列表
- `schema_version` (integer=2; default `2`): 分类策略结构版本
- `updated_at` (string|null): 策略最后发布时间

### `FileItem-Input`
已配置存储提供方返回的一个文件或目录。
- `basename` (string|null): 不含扩展名的文件基本名称
- `change_time_ns` (integer|null): 本地状态变化时间的 Unix 纳秒值，JSON 使用十进制字符串；用于同路径清理核验，未提供时为 None
- `children` (array<FileItem-Input>|null): 子节点
- `drive_id` (string|null): 云盘驱动器标识
- `extension` (string|null): 文件后缀
- `fileid` (string|null): 存储服务分配的文件标识
- `modify_time` (number|null): 文件修改时间的 Unix 时间戳，单位为秒，未提供时为 None
- `modify_time_ns` (integer|null): 本地修改时间的 Unix 纳秒值，JSON 使用十进制字符串避免精度丢失；旧快照或远端未提供时为 None
- `name` (string|null): 文件名
- `parent_fileid` (string|null): 父ID
- `path` (string|null; default `/`): 文件路径
- `pickcode` (string|null): 115 文件下载提取码
- `size` (integer|null): 文件大小，单位为字节；目录或来源未提供时可为 None
- `storage` (string|null; default `local`): 存储实例 ID 或旧类型别名，默认 local 表示本地存储
- `thumbnail` (string|null): 缩略图
- `type` (string|null): 条目类型，dir 表示目录，file 表示文件
- `url` (string|null): 访问地址

### `JsonData-Input`
兼容 JSON 的任意辅助数据。
This runtime model has no directly writable fields.

### `MediaSource`
与来源原生媒体标识配对的规范元数据来源标识。
This runtime model has no directly writable fields.

### `MediaType`
MoviePilot 媒体类型。
This runtime model has no directly writable fields.

### `SubscriptionExecutionStatus`
订阅刷新执行状态和进度摘要。
- `batch_id` (string|null): 所属批次标识
- `can_cancel` (boolean; default `False`): 当前任务是否允许取消
- `current_site_id` (integer|null): 正在处理的站点标识
- `error` (string|null): 错误摘要
- `next_run_at` (string|null): 下次计划执行时间
- `phase*` (string): 当前执行阶段
- `source` (string|null): 触发本轮订阅执行的入口或来源
- `state*` (string): 当前业务状态
- `submitted_count` (integer; default `0`): 本次任务已添加的下载数量，用于区分已添加下载与暂无资源
- `task_id` (string|null): 任务标识
- `updated_at*` (string): 更新时间

### `TorrentInfo`
搜索返回的一个候选种子。
- `category` (string|null): 种子分类 电影/电视剧
- `date_elapsed` (string|null): 已过时间
- `description` (string|null): 种子副标题
- `downloadvolumefactor` (number|null): 下载统计倍率，例如 0 表示免费下载、0.5 表示按一半下载量计入统计
- `enclosure` (string|null): 种子链接
- `freedate` (string|null): 免费截止时间
- `freedate_diff` (string|null): 剩余免费时间
- `grabs` (integer|null; default `0`): 完成者
- `hit_and_run` (boolean|null; default `False`): 种子是否存在下载后做种义务
- `labels` (array<string>|null): 种子标签
- `media_id` (string|null): 数据源原生 ID
- `media_source` (MediaSource|null): 种子页面声明的媒体身份
- `page_url` (string|null): 详情页面
- `peers` (integer|null; default `0`): 下载者
- `pri_order` (integer|null; default `0`): 种子优先级
- `pubdate` (string|null): 发布时间
- `seeders` (integer|null; default `0`): 做种者
- `site` (integer|null): 站点ID
- `site_cookie` (string|null): 站点Cookie
- `site_downloader` (string|null): 站点下载器
- `site_name` (string|null): 站点名称
- `site_order` (integer|null; default `0`): 站点优先级
- `site_proxy` (boolean|null; default `False`): 站点是否使用代理
- `site_ua` (string|null): 站点UA
- `size` (number|null; default `0.0`): 种子包含的文件总大小，单位为字节
- `title` (string|null): 种子名称
- `uploadvolumefactor` (number|null): 上传统计倍率，例如 2 表示按实际上传量的两倍计入站点统计
- `volume_factor` (string|null): 促销

### `TransferRegistrationAudit`
服务器记录的外部登记操作者、UTC 时间和文件核验证据。
- `actor_id*` (integer; minimum `1.0`): 登记管理员的完整用户主键，身份以此字段为准
- `actor_name*` (string; minimum length `1`): 管理员名称显示快照，最多 128 字符；超长时取前 127 字符加省略号，空名称显示 #用户ID
- `registered_at*` (string): 服务器生成的 UTC ISO 登记时间
- `source_state*` (string(present,absent)): 核验时源文件存在或确认不存在
- `verification*` (string(matching_sizes,native_hardlink,destination_only)): 两端大小匹配、本地硬链接或仅目标存在；均不代表内容校验和
