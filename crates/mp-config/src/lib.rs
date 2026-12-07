//! MoviePilot 部署配置：与 Python 版 `app/runtime/config.py` 行为一致的加载、转换与回写。
//!
//! # 来源与优先级
//!
//! 从高到低：初始化参数、环境变量、`app.env`、secrets 目录、默认值（[`Settings::load_with`]）。
//!
//! - `app.env` 位于环境变量 `CONFIG_DIR` 指定的目录，未设置时容器内为 `/config`，
//!   否则为可执行文件目录下的 `config`；语法与 python-dotenv 一致（见 [`dotenv`]）。
//! - secrets 目录取 `MOVIEPILOT_SECRETS_DIR`，未设置时 `SECRETS_DIR`，缺省 `/run/secrets`，
//!   取值为空或 `false`/`off`/`0` 时关闭；按字段名读取同名文件。
//! - 列表、字典字段在环境变量和 `app.env` 中必须是 JSON，否则加载失败；字典在三个来源间递归合并。
//! - 加载前检查遗留的 `DB_TYPE`（[`reject_unsupported_database_type`]）。
//!
//! # 类型转换
//!
//! [`generic_convert`] 复刻 `generic_type_converter`：布尔接受 `true/yes/1/on` 与
//! `false/no/0/off`，整数按 Python `int()`，浮点按 `float()`；非法值回退默认值并写回 `app.env`
//! （字段在环境变量中时只告警不写）。`Optional` 字段、列表、字典的非法值以及 `ge`/`le`
//! 约束违例与 pydantic 一样直接让加载失败（[`ConfigError::Validation`]）。
//!
//! # 与 Python 版的差异
//!
//! - 只支持 ASCII 数字；Python 的 `int()`/`float()` 还接受其他 Unicode 十进制数字。
//!   整数字段为 `i64`，超出范围按非法值处理。JSON 中的 `NaN`/`Infinity` 字面量不支持。
//! - `update_setting` 在转换后的值不符合字段类型或约束时直接失败、不写回；Python 版会写进
//!   `app.env`（例如把 `".a,.b"` 写进列表字段），导致下次启动失败。
//! - `update_setting` 给列表、字典字段传 `None` 时恢复为真正的默认值；Python 版会写入字符串
//!   `PydanticUndefined`。
//! - `SECRET_KEY`、`RESOURCE_SECRET_KEY` 的随机默认值在每次加载时生成（Python 在导入模块时生成一次，
//!   进程内只构造一次配置时两者等价）。
//! - 不在 free-threaded Python 上运行，`RUST_ACCEL` 的运行时约束不适用。
//! - 派生属性 `PROXY` 读取的是加载时的环境变量快照，Python 读取当时的 `os.environ`。
//! - `CONFIG_DIR` 不展开 `~`（Python 读 `app.env` 时展开、建目录与写回时不展开，前后不一致）。
//! - `TMDB_API_KEY`、`FANART_API_KEY` 的默认值在 Python 版是上游内置的公共接口密钥，本仓库不收录
//!   密钥原文，默认留空；部署时需在 `app.env` 或环境变量中配置（是否内置待所有者决定）。
//! - 未实现 `MP_DOMAIN`（依赖 `UrlUtils.combine_url`，随 URL 工具移植）；二进制部署不会从内置
//!   目录复制 `app.env` 模板。

mod convert;
mod derived;
pub mod dotenv;
mod env;
mod error;
mod fields;
mod load;
mod settings;
mod url;
mod value;

pub use convert::{generic_convert, validate};
pub use derived::{NORMAL_USER_AGENT, Proxy, ProxyServer, RenameKind, SystemConf};
pub use env::{Environment, token_urlsafe};
pub use error::{ConfigError, FieldError, SourceKind};
pub use fields::{
    BoolMap, Converter, FIELDS, FieldKind, FieldSpec, FieldType, JsonMap, Policy, SettingValues,
    Validator, field,
};
pub use load::reject_unsupported_database_type;
pub use settings::{Settings, UpdateResult};
pub use value::{PyValue, float_repr, parse_py_float, parse_py_int, py_strip, str_repr};
