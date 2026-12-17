//! 手动整理、目的路径、集数定位推荐与完整整理队列的纯逻辑（工单 #51；Python
//! `app/api/endpoints/transfer.py`、`app/application/formatting.py`、`app/chain/transfer/format.py`）。
//!
//! HTTP 校验、整理记录查询与对整理工作流（`mp-transfer-flow`）的调用在 `mp-api` 的
//! `routes::transfer_manual`/`routes::transfer_queue` 中完成；这里是与数据库无关的部分。
//!
//! # 模块
//! - [`manual`]：手动整理的请求整理（媒体类型、集数定位、历史还原的季集）与响应组装（提交回执、单项与批量预览）；
//! - [`target`]：目的路径匹配（`match_manual_transfer_target_path`）；
//! - [`recommend`]：集数定位模板推荐（自定义规则优先，否则智能分析）；
//! - [`anitopy`]：Python `anitopy` 2.1 的逐行移植（MPL-2.0，推荐的集数第一候选）；
//! - [`feedback`]：对外文案（公开化、失败预览项、批量消息合并）；多行失败文案复用 `mp-transfer-followup`；
//! - [`schema`]：响应模型投影（`FileItem`、`MediaInfo`、`MetaInfo`、`TransferJob`、预览项与提交回执）；
//! - [`py`]：Python 字符串与整数语义的小工具。
//!
//! 契约基准：`contracts/transfer_api/{anitopy,recommend,api}.json` 由 `scripts/export_transfer_api_contract.py`
//! 驱动 Python 实现导出；本 crate 的 `tests/contract.rs` 回放前两个，`mp-api` 的 `tests/transfer_manual_http.rs`
//! 回放接口契约。
//!
//! # 与 Python 版的有意差异
//! - `anitopy` 在少数输入上死循环（例如 `[G] Title 01 -.mkv`，契约记为 `<hang>`），这里检测到后返回
//!   [`anitopy::Error::NonTerminating`]，推荐按“未解析出集数”继续；Python 接口在这些输入上一直不返回；
//! - 字符属性（`isdigit`/`isalnum`/`unicodedata.name`）按 Rust 的 Unicode 表判定，Python 3.14 为 Unicode 16.0，
//!   两者 Unicode 版本不同时新分配的字符可能结果不同；正则用 `regex`/`fancy-regex`，与 Python `re` 在
//!   本模块用到的写法上一致（契约覆盖），超出 `i64` 的集数按十进制文本比较（[`py::BigInt`]）；
//! - 集数定位推荐只读取本地存储（与整理工作流一致，其他存储尚未移植），非本地目录按“目录不存在”回复；
//! - 响应模型投影只覆盖本工单接口返回的模型，宽松数值转换之外的无效值原样保留（Python 会 500）。
//!
//! 与 Python 一致但值得注意：显式多选的影视主文件批次（`_selected_media_fileitems`）在 Python 版中从不成立
//! （按 API 运行配置快照中不存在的 `video_extensions` 判定主视频），显式多选总是逐个整理，这里保持一致。

pub mod anitopy;
pub mod feedback;
pub mod manual;
pub mod py;
pub mod recommend;
pub mod schema;
pub mod target;
