# 闭源站点资源扩展对替身模块的调用（工单 #61）

计划 D1 要求记录扩展对替身模块的确切调用方式。以下是 2026-12-21 在一次性环境里用真资源包确认的结果：

- 资源包：公开仓 `jxxghp/MoviePilot-Resources` 的 `resources.v3/`，清单版本 52；`sites.cpython-314-x86_64-linux-gnu.so`
  （认证资源 3.0.11）与 `user.sites.v3.bin`（站点资源 3.0.42）。资源包与解出的站点定义不进本仓。
- 环境：Python 3.14.6，装 `pycryptodome`、`cryptography`、`requests`、`ruamel.yaml`（扩展直接导入这四个库）。
- 方法：先用记录型替身逐项记下扩展访问的模块属性、方法与参数，再用 `mp-sitebridge` 拉起真实辅助进程逐个接口调用
  （`tests/bridge.rs` 的 `real_resource_package`，`--ignored`）。HTTP 回调一律返回固定响应，不联网，不做真实站点认证。

## 导入阶段

| 模块 | 导入的名称 | 使用 |
|---|---|---|
| `app.runtime.config` | `settings` | 导入时 `getattr(settings, "_runtime_defaults", …)` 探测，缺失按 `AttributeError` 处理即可 |
| `app.db.models.site` | `Site` | 只作类型；读站点行的属性 |
| `app.db.site_oper` | `SiteOper` | 见下 |
| `app.runtime.log` | `logger` | `info`、`error` |
| `app.adapters.network.http` | `RequestUtils` | 认证请求 |
| `app.domain.string` | `StringUtils` | `get_url_domain` |

## `SitesHelper()`（进程内单例）

1. `SiteOper()`（无参数）→ `.list_active()`，逐个读 `limit_interval`、`limit_count`、`limit_seconds`、`domain`，作为 `check(domain)` 的流控规则。
2. `logger.info("认证资源版本：3.0.11")`。
3. 读 `settings.VERSION_FLAG`、`settings.RESOURCE_VERSION_FLAG`（都为 `"v3"`；后者决定读 `user.sites.v3.bin`，文件与扩展同目录）。
4. 对每个站点定义的地址调 `StringUtils.get_url_domain(url)`（203 次），结果作站点键；`logger.info("站点资源版本：3.0.42")`。

## 9 个接口

| 接口 | 回调 | 结果（未认证） |
|---|---|---|
| `auth_version` / `indexer_version` | 无 | `"3.0.11"` / `"3.0.42"` |
| `auth_level` | 无 | `1`（认证成功后为 2 及以上） |
| `get_indexsites` | 无 | 203 个 `{规范域名: {id, name, url, public}}` |
| `get_authsites` | 无 | 42 个 `{站点: {name, icon, params: {字段: {name, type, placeholder, tooltip}}}}` |
| `get_indexers` | `logger.error("用户未认证，无法使用站点功能！")` | `[]` |
| `get_indexer(domain)` | 同上 | `{}`（空字典，不是 `None`） |
| `check(domain)` | 无（用构造时的流控规则） | `(False, "")`；间隔内第二次 `(True, "触发流控规则，访问间隔不得小于 5 秒，上次访问时间：…")` |
| `check_user()` | `settings.AUTH_SITE`；认证参数读**进程环境变量** `站点_字段`（如 `AUDIENCES_UID`），不读 `settings` | 未配置 `AUTH_SITE` 时扩展吞掉 `AttributeError`，返回 `(False, "用户认证出错（AttributeError）")` |
| `check_user(site, params)` | `params` 的键是 `站点_字段` 大写（Python `normalize_site_auth_params` 先规范）；`SiteOper().get_by_domain(站点域名)`、`settings.SITE_USER_AGENT`、`settings.USER_AGENT`；`RequestUtils(content_type=None, accept_type="application/json", ua=…, proxies=None).post_res(url=…, data={…}, raise_exception=True)`，部分站点（如 mteam）用 `RequestUtils(headers={Accept, User-Agent, x-api-key}, proxies=None).post_res(url=…, raise_exception=True)`；读响应 JSON | 假响应下返回 `(False, 原因)` |

由此得到的约束：

- 辅助进程继承主进程的环境变量（`AUTH_SITE` 模式的认证参数从这里读）。
- `RequestUtils` 只用到构造参数、`post_res` 与 `raise_exception=True`；替身按 Python 版完整实现了常用方法，
  请求准备与 Python 逐字节对拍（`contracts/sitebridge/http.json`）。
- `get_url_domain` 必须带多级域名例外（u2.dmhy.org 等），否则站点键与 #60 的站点表对不上（`contracts/sitebridge/string.json`）。

## 没能确认的部分

- 认证成功后的分支（`auth_level` 升级、`get_indexers` 返回内容及其中合并站点配置的调用）：需要真实认证，按约定不在测试里做，
  由所有者在切换前于本机确认。替身对未实现的 `SiteOper` 方法会报 `NotImplementedError` 并在主进程留警告日志，
  `StringUtils` 缺的方法同样留日志，届时据此补齐。
