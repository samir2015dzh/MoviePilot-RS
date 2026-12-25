"""随程序提供的 Skill 与文档相对 Python 原文的改动，逐条列在这里。

每条改动都要求原文中恰好出现一次；原文变化时导出会失败，由人重新核对。
"""

import re
import textwrap
from collections.abc import Callable

Edit = Callable[[str], str]

DOWNLOADER, MEDIASERVER = "skills/downloader-operation/SKILL.md", "skills/mediaserver-operation/SKILL.md"
DATABASE, API = "skills/database-operation/SKILL.md", "skills/moviepilot-api/SKILL.md"
GUIDE, MCP = "docs/external-agent-guide.md", "docs/mcp-api.md"

# 随程序提供的文档：外部 Agent 接入与业务语义；其余文档面向开发、部署、插件或 Python 运行环境，不提供。
DOCS = ("channel-authorization", "external-agent-guide", "mcp-api", "media-server-query", "subscribe-lifecycle", "subscription-refresh")


# 数据库工具的凭据表，与 `crates/mp-mcp/src/database/sql.rs` 的 `SECRET_TABLES` 相同（测试核对）。
SECRET_TABLES = (
    "systemconfig", "site", "user", "userconfig", "passkey", "mcpapikey", "channelbinding", "plugindata", "plugininstance",
    "outboxmessage", "message", "downloadfailure", "subscriptionsearchtask", "subscriptionsearchbatch", "subscriptionsitebudget",
    "webpushsubscription", "widgetregistration", "agentchat", "agenttask", "agenttaskrun", "agentinvocation",
    "channelinboundreceipt", "channelruletaskgrant", "workflow",
)


# 官方版（v3.3.9，结构基线 f3a7c1d9e2b4）比导出文档时的 Python 仓多出来的列与表（工单 #120）。
OFFICIAL_COLUMNS = {
    "channelauthorization": "aliases",
    "downloadhistory": "music_type owner_identity task_reference",
    "mediaserveritem": "title_initial",
    "outboxmessage": "notification_progress",
    "passkey": "rp_id platform user_handle",
    "subscribe": (
        "music_type total_tracks downloaded_tracks audio_quality audio_format min_bitrate min_bit_depth min_sample_rate "
        "current_audio_format current_bitrate current_bit_depth current_sample_rate owner_identity"
    ),
    "subscribehistory": (
        "music_type total_tracks audio_quality audio_format min_bitrate min_bit_depth min_sample_rate current_audio_format "
        "current_bitrate current_bit_depth current_sample_rate owner_identity"
    ),
    "transferhistory": (
        "music_type total_tracks audio_format audio_lossless bit_depth sample_rate bitrate episode_format episode_detail "
        "episode_offset episode_part"
    ),
}
OFFICIAL_TABLES = {
    "agentchat": ("agent conversations", (
        "id session_id client_session_id user_id username channel source original_chat_id title preview agent_messages "
        "display_messages message_count created_at updated_at display_epoch display_revision history_key history_protected "
        "history_turns history_pending_count"
    )),
    "agentinvocation": ("agent invocation receipts", "id principal_id session_id invocation_id tool_name arguments_digest claim_token status summary created_at updated_at"),
    "agenttask": ("agent task definitions", (
        "id name content trigger_type cron_expression run_at enabled user_id username session_id channel source original_chat_id "
        "last_status last_run_at last_result last_run_id run_count created_at updated_at execution_user_id "
        "execution_user_identity execution_authorization_id"
    )),
    "agenttaskrun": ("agent task runs", (
        "id run_id task_id trigger_source name content trigger_type cron_expression run_at user_id username session_id channel "
        "message_source original_chat_id status started_at finished_at result execution_user_id execution_user_identity "
        "execution_authorization_id"
    )),
    "channelinboundreceipt": ("inbound channel message receipts", "id expires_at"),
    "channelruletaskgrant": ("temporary channel grants", "id member_id member_version policy_revision scopes"),
    "downloadtask": ("download task bindings", "id downloader download_hash owner_identity history_id"),
    "musicartistalias": ("music artist aliases", "id musicbrainz_artist_id canonical_name alias_name alias_key alias_locale alias_type alias_primary display_name"),
    "webpushsubscription": ("Web Push subscriptions", "id endpoint_digest endpoint p256dh auth user_id owner revision"),
    "widgetregistration": ("home screen widget credentials", "id registration_id installation_id user_id owner secret_digest expires_at"),
    "workflow": ("workflows", (
        "id name description timer trigger_type event_type event_conditions state current_action result run_count actions flows "
        "context execution_config execution_state add_time last_time definition_revision"
    )),
}


def _names(columns: str) -> str:
    return ", ".join(f"`{name}`" for name in columns.split())


def official_schema(text: str) -> str:
    """各表的列名补上官方版多出来的，末尾列出只有官方版使用的表。"""
    for table, columns in OFFICIAL_COLUMNS.items():
        text, count = re.subn(rf"(### `{table}`\n(?:- .*\n)*?- Columns: .*)\n", lambda found, added=columns: f"{found[1]}, {_names(added)}\n", text)
        assert count == 1, (count, table)
    tables = "".join(f"- `{table}` ({purpose}): {_names(columns)}\n" for table, (purpose, columns) in OFFICIAL_TABLES.items())
    return text.rstrip("\n") + (
        "\n\n## Tables of the Official Release\n\n"
        "These tables belong to features this version does not have. It neither reads nor writes them and keeps the rows,\n"
        "so the official release still finds them after switching back. Do not modify them.\n\n" + tables
    )


def _wrapped(names: tuple[str, ...]) -> str:
    """逗号分隔的名单，按 88 列折行。"""
    return textwrap.fill(", ".join(f"`{name}`" for name in names), 88)


def swap(old: str, new: str) -> Edit:
    """替换一处文字。"""

    def edit(text: str) -> str:
        assert text.count(old) == 1, (text.count(old), old)
        return text.replace(old, new)

    return edit


def between(start: str, end: str, new: str = "") -> Edit:
    """把从 start 到 end（不含）的内容换成 new。"""

    def edit(text: str) -> str:
        assert text.count(start) == 1, (text.count(start), start)
        first = text.index(start)
        last = text.index(end, first + len(start))
        return text[:first] + new + text[last:]

    return edit


def section(heading: str) -> Edit:
    """删除一节，直到同级或更高级的下一个标题。"""

    def edit(text: str) -> str:
        lines = text.split("\n")
        assert lines.count(heading) == 1, (lines.count(heading), heading)
        level = len(heading) - len(heading.lstrip("#"))
        first = lines.index(heading)
        last = first + 1
        fenced = False
        while last < len(lines):
            line = lines[last]
            fenced ^= line.startswith("```")
            depth = len(line) - len(line.lstrip("#"))
            if not fenced and 0 < depth <= level and line[depth : depth + 1] == " ":
                break
            last += 1
        return "\n".join(lines[:first] + lines[last:])

    return edit


def _service(tool: str, selector: str, example: str, kind: str, automatic: str) -> list[Edit]:
    """下载器与媒体服务器共用的改动：命令行用法换成工具调用。"""
    return [
        swap("allowed-tools: execute_command", f"allowed-tools: {tool}"),
        between(
            "Use `scripts/mp-",
            "## Boundary",
            f"Use the admin-only `{tool}` tool. MoviePilot reads the configured connection\n"
            "settings itself. Never request, print, or pass a host, username, password, API\n"
            "key, token, Cookie, or arbitrary URL.\n\n",
        ),
        between(
            "Do not routinely call `instances`",
            "- Do not probe an action",
            "Do not routinely call `instances.list` or `capabilities.list` before an operation.\n"
            "This Skill already contains the full action contract, and one tool call performs\n"
            "instance resolution, provider support checks, complete argument validation, and\n"
            "the action.\n\n"
            f"- If the user or prior context provides the exact {kind} name, pass it as `{selector}`\n"
            "  and call the action immediately.\n"
            f"- If no {kind} name is known, omit `{selector}`. {automatic}\n"
            f"- If multiple instances remain ambiguous, the failed call lists every valid\n"
            f"  {kind} name. Reuse that list for the next direct call; do not add a separate\n"
            "  `instances.list` call unless the user explicitly asks to inspect instances.\n",
        ),
        swap("The helper rejects unknown fields", "The tool rejects unknown fields"),
        between(
            "### Optional discovery",
            "## External MCP Contract",
            "### Optional discovery\n\n"
            "`instances.list` lists configured instances without secrets. `capabilities.list`\n"
            "returns the actions and argument contract; pass `action_name` to read one action.\n"
            "Both are optional: use them only when the configured instance is unknown or\n"
            "support must be diagnosed, and do not guess a provider-specific action.\n\n",
        ),
        between(
            "## External MCP Contract",
            "The default schema mode is `full`.",
            "## Call Shape\n\n"
            f"The `{tool}` `inputSchema` returned by `tools/list` contains one `oneOf` branch\n"
            "for every action below, including the description, effect, field types,\n"
            "required/default values, enums, and cross-field rules. Select the matching branch\n"
            "and make one `tools/call`; a separate discovery call is not needed. Large reads\n"
            "default to 50 items and cap at 200.\n\n",
        ),
        swap("MCP call arguments use the same contract without shell quoting:", f"Example `arguments` of a `{tool}` call:"),
        swap(
            f"This is the complete {example} action contract. It comes directly from the script `ACTIONS` registry and matches the external MCP `tools/list` oneOf branches.",
            f"This is the complete {example} action contract. It matches the MCP `tools/list` oneOf branches.",
        ),
    ]


EDITS: dict[str, list[Edit]] = {
    DOWNLOADER: _service(
        "downloader_operation",
        "client",
        "Downloader Operation",
        "client",
        "The tool automatically uses the\n  single default downloader, or the only enabled downloader.",
    )
    + [swap("provider capabilities on demand without adding permanent Agent tools, and is", "provider capabilities through one tool, and is")],
    MEDIASERVER: _service(
        "mediaserver_operation",
        "server",
        "Media Server Operation",
        "server",
        "The tool automatically uses the\n  only enabled media server.",
    ),
    DATABASE: [
        between(
            "  the MoviePilot database. This skill uses",
            "Applicable scenarios",
            "  the MoviePilot database through the admin-only database_operation tool, which\n"
            "  connects with MoviePilot's own settings and never needs database passwords or\n"
            "  connection strings in the prompt. ",
        ),
        swap("allowed-tools: execute_command", "allowed-tools: database_operation"),
        between(
            "> All script paths are relative",
            "Prefer safer product surfaces first:",
            "Use the `database_operation` tool for all database access. It is hidden unless an\n"
            "administrator enables `MCP_DATABASE_TOOL_ENABLE`, and only unrestricted\n"
            "administrator keys can call it. Do not extract database passwords, API tokens, or\n"
            "full PostgreSQL DSNs from the prompt.\n\n"
            "## Scope And Boundaries\n\n"
            "This skill is the direct SQL boundary. It is appropriate when the agent must\n"
            "inspect records, run data statistics, repair stuck state, or perform an\n"
            "explicitly requested database update.\n\n",
        ),
        swap("the bundled script, but broad", "the tool, but broad"),
        swap("keys, plugin mutation admission, value normalization,", "keys, value normalization,"),
        swap(
            "when the managed API cannot complete the operation. The script blocks any\n"
            "statement that references `systemconfig` until you pass `--show-secrets`, so",
            "when the managed API cannot complete the operation. The tool blocks any\n"
            "statement that reads or writes `systemconfig` until you pass `show_secrets=true`, so",
        ),
        between(
            "## Commands",
            "## Workflow",
            "## Calls\n\n"
            "```json\n"
            '{"action": "tables", "arguments": {}}\n'
            '{"action": "schema", "arguments": {"table_name": "downloadhistory"}}\n'
            '{"action": "query", "arguments": {"sql": "SELECT COUNT(*) AS total FROM downloadhistory"}}\n'
            "{\"action\": \"write\", \"arguments\": {\"sql\": \"UPDATE subscribe SET state = 'S' WHERE id = 123\"}}\n"
            "```\n\n"
            "`query` with `write=true` is also supported for compatibility, but prefer `write` for\n"
            "`INSERT`, `UPDATE`, `DELETE`, and schema changes. Both require confirmation.\n\n"
            "Statements that touch a credential table are rejected until you add\n"
            "`show_secrets=true` and confirm, in read and write mode alike. The credential tables are\n"
            f"{_wrapped(SECRET_TABLES)}.\n"
            "The gate is per table, not per column, so even a count over one of them needs the flag.\n"
            "Prefer `moviepilot-api` operations for settings, sites, and users: they redact secrets\n"
            "for you. Pass the flag only for an explicitly authorized inspection or repair.\n\n",
        ),
        between(
            "- `query` defaults to read-only mode.",
            "- Multiple SQL statements",
            "- `query` runs in a read-only database transaction that is always rolled back.\n"
            "- `write` executes data updates and schema-changing statements directly.\n"
            "- `query` with `write=true` remains available as a compatibility alias for write statements.\n",
        ),
        between(
            "- `systemconfig` aggregates every instance-level API key",
            "- Results are returned exactly",
            "- The credential tables listed above stay unreadable and unwritable until you pass\n"
            "  `show_secrets=true` and confirm. The check follows the tables a statement really\n"
            "  touches, through views, functions, partitions, and quoted identifiers, so spelling the\n"
            "  name differently does not avoid the gate. All other tables stay directly readable.\n"
            "- Functions that reach server files, other databases or server control, and\n"
            "  `COPY` to or from files or programs, are rejected.\n",
        ),
        swap("Never add `--show-secrets` to widen", "Never add `show_secrets=true` to widen"),
        swap("is a local SQL path readable by the MoviePilot process.", "is a local SQL path readable by the MoviePilot process, up to 1 MiB."),
        swap("- Missing dependency: run inside the MoviePilot project environment so SQLAlchemy and database drivers are available.\n", ""),
        swap("verify MoviePilot config with `moviepilot doctor`.", "run `system.doctor` on `moviepilot_api_read`."),
        swap("run `python scripts/mp-db.py tables`, then inspect", "call `tables`, then inspect"),
        official_schema,
    ],
    "skills/organize-files/SKILL.md": [
        swap("moviepilot_api_dangerous execute_command ask_user_choice send_message", "moviepilot_api_dangerous downloader_operation send_message"),
        swap(
            "downloader task, use `downloader-operation` and its fixed\n   `scripts/mp-downloader.py` helper to discover the instance and call\n   `tasks.list`.",
            "downloader task, call `tasks.list` on the `downloader_operation` tool\n   (see the `downloader-operation` skill).",
        ),
        swap("if several exact candidates remain, use\n   `ask_user_choice`.", "if several exact candidates remain, ask\n   the user to choose."),
    ],
    "skills/generate-identifiers/SKILL.md": [
        swap("The `WordsMatcher.prepare()` method (in `app/domain/meta/words.py`) processes", "The recognition engine processes"),
    ],
    API: [
        between("For a historical invalid plugin instance ID", "Unhandled exceptions outside"),
        swap("Repair or disable\nthe failing plugin and inspect the files", "Find\nthe cause and inspect the files"),
        between("The gateway connects directly to the local backend listener", "`subscription.add`, `subscription.update`"),
        swap("| Plugin | [api/plugin.md](api/plugin.md) | `plugin.*` | plugin market, install/runtime, configuration, source, ratings, releases, and statistics |", "| Plugin | [api/plugin.md](api/plugin.md) | `plugin.*` | installed plugins, configuration, enabling, runtime, data, and log levels |"),
        swap("| `system.*` | versions, update, restart, modules, and network |", "| `system.*` | update, restart, modules, and network |"),
        between("`GET /api/v1/plugin/history/{plugin_id}?force=false`", "Operations declare an identity scope:"),
        between("callbacks, compatibility endpoints, and GitHub", "Those routes are deliberately", "callbacks, and compatibility endpoints.\n"),
        swap("[image proxy contract](../../docs/mcp-api.md)", "[image proxy contract](moviepilot://docs/mcp-api.md)"),
        swap("See `docs/channel-authorization.md` for", "See `moviepilot://docs/channel-authorization.md` for"),
        between("The maintained route-by-route inventory is the fixed registry", "The management recovery route"),
        swap("Do not pass a\nlogfile path or try to call them through `call_api`.", "Do not pass a\nlogfile path or try to call them through the gateway."),
    ],
    "skills/moviepilot-api/api/config.md": [
        swap("configuration service with plugin admission and change events", "configuration service with change events"),
    ],
    "skills/moviepilot-api/api/plugin.md": [
        swap(
            "Installed and marketplace plugins, configuration, lifecycle, sources, folders, ratings, releases, and statistics.",
            "Installed plugins, configuration, enabling, runtime data, and log levels.",
        ),
    ],
    "skills/moviepilot-api/api/system.md": [
        swap("Version, update, restart, module, network, and usage operations.", "Update, restart, module, network, and usage operations."),
    ],
    "skills/moviepilot-api/api/transfer.md": [
        between("## Durable AI recognition correction", "Use `transfer.history.replan` only", "## Durable recognition correction\n\n"),
    ],
    "docs/channel-authorization.md": [
        between("外部渠道中以标点或符号开头的纯文本", "只使用机器人无需创建网页登录账号。"),
        section("## 开发边界"),
    ],
    GUIDE: [
        between("接收方校验示例（Python）：", "签名必须基于收到的原始字节计算"),
    ],
    MCP: [
        section("### 插件安装前说明入口"),
        swap("### 插件静态资源与指标缓存", "### 插件静态资源"),
        swap("返回私有浏览器缓存、\n`ETag` 和 `Last-Modified`；", "返回私有浏览器缓存和 `ETag`；"),
        between("插件批量评分和安装统计的非空结果", "### 媒体服务器图片缩略"),
        between(
            "插件变更竞争共享执行权时在副作用前明确拒绝；",
            "遇到执行结果未知时",
            "同一时刻只做一个插件变更，忙时在副作用前明确拒绝。初始化最多两分钟，超时按加载失败处理。\n",
        ),
        between("插件统一通过 `post_message(image=", "`POST /api/v1/notification/config` 保存通知渠道时"),
        between("`/skills` 安装和删除按展示时的条目身份操作", "### 文件整理与恢复"),
        swap("Web 会话沿用当前用户；无渠道调用不携带收件人，插件回执按既有管理员通知目标路由，\n没有可用目标时不发送。", "Web 会话沿用当前用户；无渠道调用不携带收件人。"),
        swap("升级时数据库迁移会将存量不符合 Python/Rust 语法的自定义 ID", "升级时数据库迁移会将存量不符合语法的自定义 ID"),
        swap("数据库原生工具、宿主机工具和未声明非管理员权限的插件工具不可见且不可调用。", "数据库原生工具不可见且不可调用。"),
        between("工具目录可能随插件安装、启停或卸载而改变。", "不要将本文中的示例当成完整工具清单。", "工具目录可能随设置改变。当前 `capabilities.tools.listChanged=false`，不会主动推送目录变更通知；重连或遇到工具不存在时重新发现。"),
        swap("| 插件或其它运行时扩展能力 | `tools/list` 中对应工具 | 按返回的精确名称、说明和 Schema 调用 |\n", ""),
        between("MoviePilot 不再内置 LLM 编排，`execute_command`", "### 4.1", "Skill 文档用[只读资源](#44-只读资源skill-与文档)读取。\n\n"),
        swap("[MoviePilot API Skill](../skills/moviepilot-api/SKILL.md) 和其 [API 分类目录](../skills/moviepilot-api/api/)", "[MoviePilot API Skill](moviepilot://skills/moviepilot-api/SKILL.md) 和其中列出的 API 分类文件"),
        swap("完整动作参考：[下载器](../skills/downloader-operation/SKILL.md)、[媒体服务器](../skills/mediaserver-operation/SKILL.md)。", "完整动作参考：[下载器](moviepilot://skills/downloader-operation/SKILL.md)、[媒体服务器](moviepilot://skills/mediaserver-operation/SKILL.md)。"),
        swap("引用 `systemconfig` 时同样需要 `show_secrets=true`", "读写凭据表时同样需要 `show_secrets=true`"),
        between(
            "`systemconfig` 集中存放实例级 API Key",
            "该门禁按表生效",
            "以下表存有凭据：" + "、".join(f"`{table}`" for table in SECRET_TABLES) + "。\n"
            "语句只要读写其中任何一张（含引号标识符、视图、函数和 CTE 写法）就被拒绝，除非显式传 `show_secrets=true` 并确认；其余表可直接查询。",
        ),
        swap("更多约束见[数据库操作参考](../skills/database-operation/SKILL.md)。", "更多约束见[数据库操作参考](moviepilot://skills/database-operation/SKILL.md)。"),
        swap("`resources/list` 返回仓库内领域 Skill 与公开文档的只读资源", "`resources/list` 返回随程序提供的领域 Skill 与公开文档的只读资源"),
        swap("只公开白名单扩展名的普通文件，拒绝隐藏文件、符号链接逃逸和超过 512 KiB 的文件；\n", "资源内容编译在程序里，不读取服务器文件；\n"),
        swap("资源不随插件变化，也不包含实例配置或密钥。", "资源不包含实例配置或密钥。"),
        swap("`plugin.installed` / `plugin.capabilities` 或当前工具目录 → 明确插件实例 → 对应业务 operation 或动态工具 → 查询结果", "`plugin.installed` / `plugin.capabilities` → 明确插件实例 → 对应业务 operation → 查询结果"),
        swap("显式选择目标实例或使用已经配置的默认目标。遇到实例歧义、停用目标或插件门禁拒绝时", "显式选择目标实例。遇到停用目标或插件门禁拒绝时"),
        swap("检查是否误用旧 SSE、resources 或 prompts 接口", "检查是否误用旧 SSE 或 prompts 接口"),
        between("- [业务 API 操作参考](../skills", "本文维护连接方式", "- [业务 API 操作参考](moviepilot://skills/moviepilot-api/SKILL.md)：按领域查阅业务操作与约束。\n- [下载器操作参考](moviepilot://skills/downloader-operation/SKILL.md)、[媒体服务器操作参考](moviepilot://skills/mediaserver-operation/SKILL.md)、[数据库操作参考](moviepilot://skills/database-operation/SKILL.md)：原生服务与 SQL 操作合同。\n\n"),
    ],
    "docs/media-server-query.md": [
        between("链和模块使用同一个可选", "同一查询的递归、分页"),
        between("验证必须覆盖：默认请求及结果兼容", "## 主程序调用需求"),
        between("主要入口与调用位置：", "## 已确认的协议映射与限制"),
        swap("调用方通过 `MediaServerQueryOptions` 的 `fields` 选择", "调用方通过 `query` 的 `fields` 选择"),
    ],
    "docs/subscribe-lifecycle.md": [
        swap("供维护订阅搜索、下载、进度刷新、重置和插件协同时参考。", "供理解订阅搜索、下载、进度刷新和重置时参考。"),
        swap("| 用户、API、Agent、插件 |", "| 用户、API、Agent |"),
        swap("| 用户操作、插件、维护工具 |", "| 用户操作、维护工具 |"),
        swap("| 手动入库或插件扫描到已有集 |", "| 手动入库的已有集 |"),
        section("### 活动归属与清理"),
        swap("下载成功后插件可以根据关联订阅的下载事件恢复订阅，已经完成的订阅仍按正常完成规则收口。\n", ""),
        swap("目标范围变化，以及插件回滚或显式完成入口维护", "目标范围变化，以及显式完成入口维护"),
        between("- 插件可以调用主程序公开入口", "## 智能分页搜索的生命周期", "\n"),
    ],
    "docs/subscription-refresh.md": [
        swap("回归入口见[测试说明](testing.md#自动订阅刷新排程)。验证使用虚拟时间、合成站点、临时缓存和真实\n线程屏障，覆盖夜间、时区、冷却、慢站、缓存合并、匹配恢复以及停止所有权，不访问真实账号。", ""),
        swap("## 诊断和验证", "## 诊断"),
    ],
}
