//! 统一响应：Python `ResponseAPIRoute` 的 `{success, message, data}` 包装、`HTTPException` 与
//! 请求校验错误（422）的输出格式，以及集合接口的兼容分页与数量响应头（[`collection`]）。
//!
//! 正文一律按 pydantic 的 JSON 输出格式写出（见 [`mod@crate::json`]），浮点数与 Python 版逐字节一致。

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::json as pyjson_out;
use crate::query::Query;

/// 集合精确总数响应头。
pub const COLLECTION_TOTAL_HEADER: &str = "X-Total-Count";
/// 本次返回条数响应头。
pub const COLLECTION_RESULT_HEADER: &str = "X-Result-Count";
/// 页码响应头。
pub const COLLECTION_PAGE_HEADER: &str = "X-Page";
/// 每页条数响应头。
pub const COLLECTION_PAGE_SIZE_HEADER: &str = "X-Page-Size";
/// 兼容分页的默认每页条数。
pub const COLLECTION_DEFAULT_PAGE_SIZE: i64 = 50;
/// 兼容分页的每页条数上限。
pub const COLLECTION_MAX_PAGE_SIZE: i64 = 200;

/// Python `public_error_message`：折叠空白，空串时用兜底文案。
#[must_use]
pub fn public_message(message: &str) -> String {
    let collapsed = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "操作失败，请稍后重试".to_owned()
    } else {
        collapsed
    }
}

/// `{success, message, data}`；`message` 按 Python `Response.sanitize_message` 处理。
#[must_use]
pub fn envelope(success: bool, message: &str, data: Value) -> Value {
    let message = if message.trim().is_empty() {
        String::new()
    } else {
        public_message(message)
    };
    let mut object = Map::new();
    object.insert("success".to_owned(), Value::Bool(success));
    object.insert("message".to_owned(), Value::String(message));
    object.insert("data".to_owned(), data);
    Value::Object(object)
}

/// 指定状态码的 JSON 响应（pydantic 输出格式）。
#[must_use]
pub fn json_response(status: StatusCode, body: &Value) -> Response {
    bytes_response(status, pyjson_out::to_pydantic(body))
}

fn bytes_response(status: StatusCode, bytes: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// 200 + 统一包装。
#[must_use]
pub fn ok(data: Value) -> Response {
    json_response(StatusCode::OK, &envelope(true, "", data))
}

/// 200 + 指定 `success`、提示与数据。
#[must_use]
pub fn reply(success: bool, message: &str, data: Value) -> Response {
    json_response(StatusCode::OK, &envelope(success, message, data))
}

/// 200 + `success=false` 与提示（Python 端点直接返回 `Response(success=False, message=...)`）。
#[must_use]
pub fn fail(message: &str) -> Response {
    json_response(StatusCode::OK, &envelope(false, message, Value::Null))
}

/// 200 + 原样 JSON（`x-moviepilot-raw-response` 路由）。
#[must_use]
pub fn raw(body: &Value) -> Response {
    json_response(StatusCode::OK, body)
}

/// 集合接口的分页语义（Python `ResponseAPIRoute` 按端点签名推导）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionMode {
    /// 兼容分页：GET 列表接口带 `page`、`count` 且默认值都为 `None`。请求里出现任一参数时按
    /// 窗口切片并用 `json.dumps` 重写正文；`X-Total-Count` 为切片前条数。
    Optional,
    /// 普通列表：只写 `X-Result-Count`，`X-Page`/`X-Page-Size` 取请求值，没有时取端点默认值。
    Plain {
        /// `page` 参数的端点默认值。
        page: Option<i64>,
        /// `count` 参数的端点默认值。
        count: Option<i64>,
    },
}

/// 集合响应：统一包装列表数据并按 [`CollectionMode`] 写数量响应头。`total` 为端点自报的精确总数
/// （`x-moviepilot-exact-total` 路由，写入 `X-Total-Count`）。
#[must_use]
pub fn collection(
    query: &Query,
    mode: CollectionMode,
    items: Vec<Value>,
    total: Option<u64>,
) -> Response {
    match mode {
        CollectionMode::Optional => {
            let total = items.len();
            let window = query
                .present_any(&["page", "count"])
                .then(|| resolve_pagination(query.int("page"), query.int("count")))
                .flatten();
            let (mut response, shown) = if let Some((page, count)) = window {
                let start = usize::try_from((page - 1).saturating_mul(count)).unwrap_or(usize::MAX);
                let size = usize::try_from(count).unwrap_or(usize::MAX);
                let items: Vec<Value> = items.into_iter().skip(start).take(size).collect();
                let shown = items.len();
                let body = envelope(true, "", Value::Array(items));
                (
                    bytes_response(StatusCode::OK, pyjson_out::to_python(&body)),
                    shown,
                )
            } else {
                let shown = items.len();
                (ok(Value::Array(items)), shown)
            };
            set_header(&mut response, COLLECTION_TOTAL_HEADER, total.to_string());
            set_header(&mut response, COLLECTION_RESULT_HEADER, shown.to_string());
            if let Some((page, count)) = window {
                set_header(&mut response, COLLECTION_PAGE_HEADER, page.to_string());
                set_header(
                    &mut response,
                    COLLECTION_PAGE_SIZE_HEADER,
                    count.to_string(),
                );
            }
            response
        }
        CollectionMode::Plain { page, count } => {
            let shown = items.len();
            let mut response = ok(Value::Array(items));
            if let Some(total) = total {
                set_header(&mut response, COLLECTION_TOTAL_HEADER, total.to_string());
            }
            set_header(&mut response, COLLECTION_RESULT_HEADER, shown.to_string());
            if let Some(page) = query.raw_int("page").or(page) {
                set_header(&mut response, COLLECTION_PAGE_HEADER, page.to_string());
            }
            if let Some(count) = query.raw_int("count").or(count) {
                set_header(
                    &mut response,
                    COLLECTION_PAGE_SIZE_HEADER,
                    count.to_string(),
                );
            }
            response
        }
    }
}

/// 接口错误（Python `HTTPException`）：状态码、提示与附加响应头，正文为统一包装。
#[derive(Debug, Clone)]
pub struct ApiError {
    /// 状态码。
    pub status: StatusCode,
    /// 提示。
    pub message: String,
    /// `data` 字段（校验错误时为问题列表）。
    pub data: Box<Value>,
    /// 附加响应头。
    pub headers: Vec<(HeaderName, String)>,
}

impl ApiError {
    /// 指定状态码与提示。
    #[must_use]
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            data: Box::new(Value::Null),
            headers: Vec::new(),
        }
    }

    /// 请求里的媒体类型无法识别。
    #[must_use]
    pub fn unsupported_media_type() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "不支持的媒体类型")
    }

    /// 401 + `WWW-Authenticate: Bearer`。
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message).with_header("www-authenticate", "Bearer")
    }

    /// 403。
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    /// 500 未知错误（Python 未捕获异常处理器），记录原因。
    #[must_use]
    pub fn internal(error: &dyn std::fmt::Display) -> Self {
        tracing::error!("API 请求发生未捕获异常: {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "未知错误")
    }

    /// 404。
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// 400。
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// 503 认证服务未就绪。
    #[must_use]
    pub fn not_ready() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "认证服务尚未初始化")
    }

    /// 追加响应头。
    #[must_use]
    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers
            .push((HeaderName::from_static(name), value.into()));
        self
    }

    /// 422 请求参数错误。
    #[must_use]
    pub fn validation(issues: Vec<ValidationIssue>) -> Self {
        let data = issues.into_iter().map(ValidationIssue::into_json).collect();
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "请求参数不正确".to_owned(),
            data: Box::new(Value::Array(data)),
            headers: Vec::new(),
        }
    }
}

/// 由 [`ApiError`] 产生的响应附带的提示，供 `/mcp` 换成 JSON-RPC 的错误格式。
#[derive(Debug, Clone)]
pub(crate) struct ErrorMessage(pub std::sync::Arc<str>);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let message = public_message(&self.message);
        let body = envelope(false, &message, *self.data);
        let mut response = json_response(self.status, &body);
        append_headers(response.headers_mut(), &self.headers);
        response
            .extensions_mut()
            .insert(ErrorMessage(message.into()));
        response
    }
}

/// 追加响应头（同名头可多次出现，如 `Set-Cookie`）。
pub fn append_headers(target: &mut HeaderMap, headers: &[(HeaderName, String)]) {
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            target.append(name.clone(), value);
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::internal(&error)
    }
}

/// 请求校验问题（Python `ValidationIssue`，内容取自 pydantic 的 `loc`/`msg`/`type`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationIssue {
    /// 位置，如 `["body", "username"]`。
    pub location: Vec<Value>,
    /// 说明（与 pydantic 英文文案对齐）。
    pub message: String,
    /// 错误类型。
    pub error_type: &'static str,
}

impl ValidationIssue {
    /// 构造。
    #[must_use]
    pub fn new(location: &[&str], message: impl Into<String>, error_type: &'static str) -> Self {
        Self {
            location: location
                .iter()
                .map(|s| Value::String((*s).to_owned()))
                .collect(),
            message: message.into(),
            error_type,
        }
    }

    pub(crate) fn into_json(self) -> Value {
        json!({ "location": self.location, "message": self.message, "error_type": self.error_type })
    }
}

/// 按 pydantic 宽松规则从 JSON 请求体取字段，累积校验问题。
#[derive(Debug, Default)]
pub struct Fields {
    object: Map<String, Value>,
    body_error: bool,
    /// 已发现的问题。
    pub issues: Vec<ValidationIssue>,
}

impl Fields {
    /// 解析 JSON 请求体（FastAPI 单个模型参数）：空体为缺失、非法 JSON 为 `json_invalid`、
    /// 非对象或非 JSON 媒体类型为 `model_attributes_type`。
    #[must_use]
    pub fn parse_json_body(body: &[u8], content_type: Option<&str>) -> Self {
        let mut fields = Self {
            body_error: true,
            ..Self::default()
        };
        match json_body(body, content_type) {
            Ok(Value::Object(object)) => {
                fields.object = object;
                fields.body_error = false;
            }
            Ok(_) => fields.issues.push(model_attributes_issue()),
            Err(issue) => fields.issues.push(issue),
        }
        fields
    }

    /// 请求体本身是否可用（没有整体错误）。
    #[must_use]
    pub fn body_ok(&self) -> bool {
        !self.body_error
    }

    /// 请求体对象（整体错误时为空）。
    #[must_use]
    pub fn object(&self) -> &Map<String, Value> {
        &self.object
    }

    fn missing(&mut self, name: &str) {
        self.issues.push(ValidationIssue::new(
            &["body", name],
            "Field required",
            "missing",
        ));
    }

    /// 原始值。
    #[must_use]
    pub fn raw(&self, name: &str) -> Option<&Value> {
        self.object.get(name)
    }

    /// 必填字符串。
    pub fn required_str(&mut self, name: &str) -> Option<String> {
        if !self.body_ok() {
            return None;
        }
        match self.object.get(name) {
            None => {
                self.missing(name);
                None
            }
            Some(value) => self.as_str(name, value.clone()),
        }
    }

    /// 可选字符串（缺失或 `null` 时用默认值）。
    pub fn optional_str(&mut self, name: &str) -> Option<Option<String>> {
        match self.object.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(value) => self.as_str(name, value.clone()).map(Some),
        }
    }

    /// 有默认值的非可选字符串：缺失时 `Some(None)`，`null` 与非字符串报 `string_type`。
    pub fn defaulted_str(&mut self, name: &str) -> Option<Option<String>> {
        match self.object.get(name) {
            None => Some(None),
            Some(value) => self.as_str(name, value.clone()).map(Some),
        }
    }

    fn as_str(&mut self, name: &str, value: Value) -> Option<String> {
        if let Value::String(s) = value {
            Some(s)
        } else {
            self.issues.push(ValidationIssue::new(
                &["body", name],
                "Input should be a valid string",
                "string_type",
            ));
            None
        }
    }

    /// 必填整数（pydantic 宽松整数）。
    pub fn required_int(&mut self, name: &str) -> Option<i64> {
        if !self.body_ok() {
            return None;
        }
        let Some(value) = self.object.get(name).cloned() else {
            self.missing(name);
            return None;
        };
        match mp_auth::lax::optional_int(Some(&value)) {
            Ok(Some(n)) if !value.is_null() => Some(n),
            Ok(_) => {
                self.issues.push(ValidationIssue::new(
                    &["body", name],
                    "Input should be a valid integer",
                    "int_type",
                ));
                None
            }
            Err(e) => {
                self.issues
                    .push(ValidationIssue::new(&["body", name], int_message(e.0), e.0));
                None
            }
        }
    }

    /// 必填布尔（pydantic 宽松布尔）。
    pub fn required_bool(&mut self, name: &str) -> Option<bool> {
        if !self.body_ok() {
            return None;
        }
        let Some(value) = self.object.get(name) else {
            self.missing(name);
            return None;
        };
        match mp_auth::lax::lax_bool(value) {
            Ok(value) => Some(value),
            Err(error) => {
                let message = if error.0 == "bool_parsing" {
                    "Input should be a valid boolean, unable to interpret input"
                } else {
                    "Input should be a valid boolean"
                };
                self.issues
                    .push(ValidationIssue::new(&["body", name], message, error.0));
                None
            }
        }
    }

    /// 必填对象。
    pub fn required_object(&mut self, name: &str) -> Option<Value> {
        if !self.body_ok() {
            return None;
        }
        match self.object.get(name) {
            None => {
                self.missing(name);
                None
            }
            Some(value @ Value::Object(_)) => Some(value.clone()),
            Some(_) => {
                self.issues.push(ValidationIssue::new(
                    &["body", name],
                    "Input should be a valid dictionary",
                    "dict_type",
                ));
                None
            }
        }
    }

    /// 有问题时返回 422。
    pub fn finish(self) -> Result<(), ApiError> {
        if self.issues.is_empty() {
            Ok(())
        } else {
            Err(ApiError::validation(self.issues))
        }
    }
}

/// 按 `FastAPI` 的规则取出整个 JSON 请求体：空体与 `null` 为缺失，非法 JSON 为 `json_invalid`；其他媒体类型的
/// 正文不解析，以字符串给出（交给后续的类型校验报错）。
pub(crate) fn json_body(body: &[u8], content_type: Option<&str>) -> Result<Value, ValidationIssue> {
    let missing = || ValidationIssue::new(&["body"], "Field required", "missing");
    if body.is_empty() {
        return Err(missing());
    }
    if !is_json_content_type(content_type) {
        return Ok(Value::from(String::from_utf8_lossy(body)));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Null) => Err(missing()),
        Ok(value) => Ok(value),
        Err(error) => Err(ValidationIssue {
            location: vec![
                json!("body"),
                // 输入提前结束时 Python `json` 报在输入末尾，serde 报在最后一个字符上。
                json!(if error.is_eof() {
                    String::from_utf8_lossy(body).chars().count()
                } else {
                    char_offset(body, error.line(), error.column())
                }),
            ],
            message: "JSON decode error".to_owned(),
            error_type: "json_invalid",
        }),
    }
}

fn model_attributes_issue() -> ValidationIssue {
    ValidationIssue::new(
        &["body"],
        "Input should be a valid dictionary or object to extract fields from",
        "model_attributes_type",
    )
}

/// `FastAPI` 只在没有 `Content-Type` 或其为 `application/json`、`application/*+json` 时按 JSON 解析。
pub(crate) fn is_json_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return true;
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.split_once('/') {
        Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
        // email.message 对无法解析的类型回退为 text/plain。
        _ => false,
    }
}

/// serde 的行列号（从 1 开始）换算成 Python `JSONDecodeError.pos` 式的字符偏移（近似）。
fn char_offset(body: &[u8], line: usize, column: usize) -> usize {
    let text = String::from_utf8_lossy(body);
    let mut offset = 0;
    for (index, content) in text.split('\n').enumerate() {
        if index + 1 == line {
            return offset + column.saturating_sub(1);
        }
        offset += content.chars().count() + 1;
    }
    offset
}

/// pydantic 整数错误类型对应的文案。
#[must_use]
pub fn int_message(error_type: &str) -> &'static str {
    match error_type {
        "int_parsing" => "Input should be a valid integer, unable to parse string as an integer",
        "int_from_float" => "Input should be a valid integer, got a number with a fractional part",
        _ => "Input should be a valid integer",
    }
}

/// 解析可选的兼容分页查询参数（`page >= 1`、`1 <= count <= 200`）。
pub fn pagination_params(
    query: &[(String, String)],
) -> Result<(Option<i64>, Option<i64>), ApiError> {
    let mut issues = Vec::new();
    let mut read = |name: &str, max: Option<i64>| -> Option<i64> {
        let raw = query
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)?;
        match mp_auth::lax::optional_int(Some(&Value::String(raw.clone()))) {
            Ok(Some(n)) if n < 1 => {
                issues.push(ValidationIssue::new(
                    &["query", name],
                    "Input should be greater than or equal to 1",
                    "greater_than_equal",
                ));
                None
            }
            Ok(Some(n)) if max.is_some_and(|m| n > m) => {
                issues.push(ValidationIssue::new(
                    &["query", name],
                    format!(
                        "Input should be less than or equal to {}",
                        max.unwrap_or_default()
                    ),
                    "less_than_equal",
                ));
                None
            }
            Ok(n) => n,
            Err(e) => {
                issues.push(ValidationIssue::new(
                    &["query", name],
                    int_message(e.0),
                    e.0,
                ));
                None
            }
        }
    };
    let page = read("page", None);
    let count = read("count", Some(COLLECTION_MAX_PAGE_SIZE));
    if issues.is_empty() {
        Ok((page, count))
    } else {
        Err(ApiError::validation(issues))
    }
}

/// Python `resolve_compatible_pagination`。
#[must_use]
pub fn resolve_pagination(page: Option<i64>, count: Option<i64>) -> Option<(i64, i64)> {
    if page.is_none() && count.is_none() {
        return None;
    }
    Some((
        page.unwrap_or(1),
        count.unwrap_or(COLLECTION_DEFAULT_PAGE_SIZE),
    ))
}

/// 设置数量类响应头（覆盖同名头）。
pub fn set_header(response: &mut Response, name: &'static str, value: String) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::try_from(value),
    ) {
        response.headers_mut().insert(name, value);
    }
}
