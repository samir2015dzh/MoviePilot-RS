---
name: mediaserver-operation
version: 8
description: >-
  Use this skill when the user asks to inspect, diagnose, or directly operate a
  configured Emby server. It discovers provider capabilities on demand and
  supports libraries,
  native movie search, episode coverage, recent media, resume state,
  playback sessions, statistics, scans, and metadata refreshes without adding
  permanent tools. It does not produce links that open the provider's own UI.
allowed-tools: mediaserver_operation
---

# Media Server Operation

Use the admin-only `mediaserver_operation` tool. MoviePilot reads the configured connection
settings itself. Never request, print, or pass a host, username, password, API
key, token, Cookie, or arbitrary URL.

## Boundary

- Keep `library.exists` in `moviepilot-api` for canonical duplicate checks. It
  aggregates configured servers and applies MoviePilot media identity
  matching rules.
- Use this Skill for server-native exploration, diagnostics, playback state,
  library browsing, scans, and metadata refreshes.
- The separate REST `library.latest` operation returns nullable `item_type`,
  `played`, and `unplayed_count` for the querying account. Emby
  Series/Season counts mean existing unwatched episodes, never missing episodes.
  Unsupported or absent fields stay unknown; never infer watched state from
  library membership or replace unknown counts with zero. MoviePilot queries
  with the configured API key and the Emby user whose name matches the
  MoviePilot account, falling back to the configured user or an administrator.
  These fields do not extend this skill's provider-native action arguments.
- A provider result is not automatically a MoviePilot transfer, subscription,
  or history fact. Use the appropriate MoviePilot API for those workflows.

## Instance And Provider Discovery

### Fast path: call directly

Do not routinely call `instances.list` or `capabilities.list` before an operation.
This Skill already contains the full action contract, and one tool call performs
instance resolution, provider support checks, complete argument validation, and
the action.

- If the user or prior context provides the exact server name, pass it as `server`
  and call the action immediately.
- If no server name is known, omit `server`. The tool automatically uses the
  only enabled media server.
- If multiple instances remain ambiguous, the failed call lists every valid
  server name. Reuse that list for the next direct call; do not add a separate
  `instances.list` call unless the user explicitly asks to inspect instances.
- Do not probe an action with empty or guessed arguments. Compose the complete
  JSON object from the contract below before calling.

The tool rejects unknown fields and reports all detectable argument errors in
one response before connecting to the provider, so correct every reported field
together instead of retrying one field at a time.

### Optional discovery

`instances.list` lists configured instances without secrets. `capabilities.list`
returns the actions and argument contract; pass `action_name` to read one action.
Both are optional: use them only when the configured instance is unknown or
support must be diagnosed, and do not guess a provider-specific action.

## Call Shape

The `mediaserver_operation` `inputSchema` returned by `tools/list` contains one `oneOf` branch
for every action below, including the description, effect, field types,
required/default values, enums, and cross-field rules. Select the matching branch
and make one `tools/call`; a separate discovery call is not needed. Large reads
default to 50 items and cap at 200.

The default schema mode is `full`. Clients explicitly sending
`X-MCP-Schema-Mode: compact` receive a best-effort projection for oversized
schemas, without action-specific branches. Use this contract or the full
`GET /api/v1/mcp/tools/{tool_name}/schema` response for exact arguments;
call-time validation and authorization are unchanged.

Example `arguments` of a `mediaserver_operation` call:

```json
{
  "server": "living-room",
  "action": "items.season_episodes",
  "arguments": {
    "item_id": "exact-series-id",
    "season": 2
  }
}
```

`server` may be omitted when only one media server is enabled. If multiple
instances remain ambiguous, the result lists the valid server names.

## Complete Action Contract

This is the complete Media Server Operation action contract. It matches the MCP `tools/list` oneOf branches.
A field name ending in `*` is required. Put every action parameter in the `arguments` object.

| action | Purpose and argument summary |
| :--- | :--- |
| `activity.latest` | 读取服务最近添加的媒体条目。; arguments: `limit`, `username`, `query` |
| `activity.resume` | 读取服务中正在观看或可继续播放的媒体条目。; arguments: `limit`, `username`, `query` |
| `capabilities.list` | 列出支持的媒体服务器动作及完整参数契约。; arguments: `action_name` |
| `instances.list` | 列出已配置的媒体服务器实例，不返回连接凭据。; no arguments |
| `items.count` | 统计指定媒体库或父条目下的内容数量。; arguments: `parent` |
| `items.detail` | 按服务原生标识读取单个媒体条目。; arguments: `item_id*`, `query` |
| `items.list` | 分页读取指定媒体库或父条目下的内容。; arguments: `parent`, `offset`, `limit`, `query` |
| `items.movies.search` | 按标题及可选年份搜索服务中的电影条目。; arguments: `title*`, `year`, `query` |
| `items.season_episodes` | 读取指定剧集及可选季的现有分集信息。; arguments: `item_id`, `title`, `year`, `season`, `query` |
| `libraries.list` | 列出可见媒体库。; arguments: `hidden`, `username`, `query` |
| `library.scan` | 触发媒体库扫描。; no arguments |
| `metadata.refresh` | 刷新匹配条目的服务端元数据。; arguments: `items*` |
| `playback.sessions` | 读取正在进行的播放会话。; no arguments |
| `server.statistics` | 读取媒体数量及服务统计。; no arguments |
| `server.user.library_folders` | 读取当前用户可见的媒体库目录。; no arguments |
| `server.users.count` | 读取服务用户数量。; no arguments |

### `activity.latest`
读取服务最近添加的媒体条目。 Effect: `safe_read`. Providers: `emby`.
- `limit` (integer; default `50`): 返回条目数量，范围为 1 至 200。
- `username` (string): 按该用户名读取。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。

### `activity.resume`
读取服务中正在观看或可继续播放的媒体条目。 Effect: `safe_read`. Providers: `emby`.
- `limit` (integer; default `50`): 返回条目数量，范围为 1 至 200。
- `username` (string): 按该用户名读取。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。

### `capabilities.list`
列出支持的媒体服务器动作及完整参数契约。 Effect: `safe_read`. Providers: `emby`.
- `action_name` (string): 可选的精确动作名称，填写时只返回该动作的能力契约。

### `instances.list`
列出已配置的媒体服务器实例，不返回连接凭据。 Effect: `safe_read`. Providers: `emby`.
- `arguments`: `{}`

### `items.count`
统计指定媒体库或父条目下的内容数量。 Effect: `safe_read`. Providers: `emby`.
- `parent` (string|integer): 媒体库或父条目标识。
- Rule: 必须提供 parent。

### `items.detail`
按服务原生标识读取单个媒体条目。 Effect: `safe_read`. Providers: `emby`.
- `item_id*` (string): 所选媒体服务器返回的原生条目标识。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。

### `items.list`
分页读取指定媒体库或父条目下的内容。 Effect: `safe_read`. Providers: `emby`.
- `parent` (string|integer): 媒体库或父条目标识。
- `offset` (integer; default `0`): 列表偏移量，从 0 开始。
- `limit` (integer; default `50`): 返回条目数量，范围为 1 至 200。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。
- Rule: 必须提供 parent。

### `items.movies.search`
按标题及可选年份搜索服务中的电影条目。 Effect: `safe_read`. Providers: `emby`.
- `title*` (string): 电影标题。
- `year` (string|integer): 可选的发行年份。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。

### `items.season_episodes`
读取指定剧集及可选季的现有分集信息。 Effect: `safe_read`. Providers: `emby`.
- `item_id` (string): 所选媒体服务器返回的原生条目标识。
- `title` (string): 剧集标题；须提供本字段或 item_id。
- `year` (string|integer): 可选的首播年份。
- `season` (integer): 可选的季编号。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。
- Rule: Provide at least one of item_id and title.

### `libraries.list`
列出可见媒体库。 Effect: `safe_read`. Providers: `emby`.
- `hidden` (boolean; default `False`): 只返回已配置为同步的媒体库。
- `username` (string): 读取该用户名可见的媒体库。
- `query` (object): 统一内容投影，如 {"fields":["identity","path"]}；省略或 fields=null 保留原内容，fields=[] 仅取基础信息。

### `library.scan`
触发媒体库扫描。 Effect: `external_side_effect`. Providers: `emby`.
- `arguments`: `{}`

### `metadata.refresh`
刷新匹配条目的服务端元数据。 Effect: `external_side_effect`. Providers: `emby`.
- `items*` (object[]): 待刷新的条目。每项支持 title 字符串、year 字符串或整数、type 精确 MoviePilot 媒体类型值、category 字符串及 target_path 字符串。

### `playback.sessions`
读取正在进行的播放会话。 Effect: `safe_read`. Providers: `emby`.
- `arguments`: `{}`

### `server.statistics`
读取媒体数量及服务统计。 Effect: `safe_read`. Providers: `emby`.
- `arguments`: `{}`

### `server.user.library_folders`
读取当前用户可见的媒体库目录。 Effect: `safe_read`. Providers: `emby`.
- `arguments`: `{}`

### `server.users.count`
读取服务用户数量。 Effect: `safe_read`. Providers: `emby`.
- `arguments`: `{}`

## Safety And Verification

- Before `library.scan`, confirm the exact server.
- Before `metadata.refresh`, confirm the exact item list because providers may
  perform a broad library refresh when a precise item cannot be mapped.
- After a scan or refresh, verify with `activity.latest`, `items.detail`, or the
  smallest relevant library query.
- If a provider does not advertise an action, report it as unsupported. Never
  fall back to raw HTTP, arbitrary SDK methods, or credentials copied from
  MoviePilot settings.

## Query Content Projection

Emby read actions accept an optional `query` object. Omitting `query` or setting `fields` to null preserves the existing content;
`fields: []` requests only the information required by the operation.

```json
{"parent":"movies","limit":50,"query":{"fields":["identity","path","year"]}}
```

The field groups are `library`, `original_title`, `year`, `identity`, `path`,
`user_state`, `images` and `counts`. Matching and scope checks
retain their required dependencies.
Adapters translate supported options into remote request parameters. Servers may
still return default attributes when their protocol cannot select those fields.
See `docs/media-server-query.md` for the mappings and compatibility limits.
