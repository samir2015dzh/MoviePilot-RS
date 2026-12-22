//! 图片代理（工单 #91；Python `app/api/endpoints/system.py` 的图片部分）。
//!
//! | 接口 | 依赖 | 说明 |
//! | --- | --- | --- |
//! | `GET /system/img/{proxy}` | 资源令牌 | 代理图片，可请求媒体服务器的缩略图 |
//! | `GET /system/cache/image` | 资源令牌 | 同上，按 `GLOBAL_IMAGE_CACHE` 读磁盘缓存 |
//! | `GET /system/notification-image` | 无登录，只接受通知签名地址 | 企业微信取图 |
//!
//! 地址检查、抓取与缓存见 [`mp_image`]。拒绝访问与抓取失败时前两个接口返回 200 与空正文，通知图片返回 404 或 502，
//! 与 Python 一致。

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use mp_image::notification::verify_wechat_image_url;
use mp_image::{Image, ImageRequest};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::ApiError;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    vec![
        route(
            Method::GET,
            "/system/img/{proxy}",
            Guard::ResourceToken,
            const {
                &[
                    Param::required_str("imgurl"),
                    Param::bool("cache"),
                    Param::int_range("maxWidth", Some(1), Some(2048)),
                    Param::int_range("quality", Some(0), Some(100)),
                ]
            },
            get(proxy_image),
        )
        .path_params(const { &[Param::bool("proxy").required()] }),
        route(
            Method::GET,
            "/system/cache/image",
            Guard::ResourceToken,
            const { &[Param::required_str("url")] },
            get(cache_image),
        ),
        route(
            Method::GET,
            "/system/notification-image",
            Guard::Public,
            const { &[Param::required_str("url")] },
            get(notification_image),
        ),
    ]
}

/// `GET /system/img/{proxy}`。
async fn proxy_image(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let number = |name| ctx.query.int(name).and_then(|n| u32::try_from(n).ok());
    let request = ImageRequest {
        url: ctx.query.str("imgurl").unwrap_or_default(),
        proxy: Some(ctx.path.bool("proxy").unwrap_or(false)),
        use_cache: ctx.query.bool("cache").unwrap_or(false),
        max_width: number("maxWidth"),
        quality: number("quality"),
    };
    let image = fetch(&state, request).await?;
    Ok(optional_image(image, &headers))
}

/// `GET /system/cache/image`。
async fn cache_image(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let url = ctx.query.str("url").unwrap_or_default();
    let image = fetch(&state, cached(&state, url)?).await?;
    Ok(optional_image(image, &headers))
}

/// `GET /system/notification-image`：签名只证明地址由本机签发，仍要通过同样的地址检查。
async fn notification_image(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let secret = state.auth()?.settings().resource_secret_key.clone();
    let url = verify_wechat_image_url(ctx.query.str("url").unwrap_or_default(), &secret)
        .ok_or_else(|| ApiError::not_found("Not Found"))?;
    match fetch(&state, cached(&state, &url)?).await? {
        Some(image) => Ok(image_response(image, &headers)),
        None => Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "Failed to fetch the image",
        )),
    }
}

/// 启用全局图片缓存时读取磁盘缓存。
fn cached<'a>(state: &AppState, url: &'a str) -> Result<ImageRequest<'a>, ApiError> {
    Ok(ImageRequest {
        url,
        use_cache: state.auth()?.settings().global_image_cache,
        ..ImageRequest::default()
    })
}

async fn fetch(state: &AppState, request: ImageRequest<'_>) -> Result<Option<Image>, ApiError> {
    let service = state.auth()?;
    let config = crate::image::config(state, &service).await?;
    Ok(state.images(&service).fetch(&config, request).await)
}

/// 没有图片时为 200 与空正文，不带类型。
fn optional_image(image: Option<Image>, headers: &HeaderMap) -> Response {
    image.map_or_else(
        || Body::empty().into_response(),
        |image| image_response(image, headers),
    )
}

/// 图片响应；`If-None-Match` 与 `ETag` 逐字相同时为 304。
fn image_response(image: Image, headers: &HeaderMap) -> Response {
    let etag = image.etag();
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes() == etag.as_bytes());
    let mut response = if unchanged {
        // 长度未知的空正文，避免框架补上 `Content-Length: 0`。
        let empty = futures_util::stream::empty::<Result<Vec<u8>, std::convert::Infallible>>();
        (StatusCode::NOT_MODIFIED, Body::from_stream(empty)).into_response()
    } else {
        Body::from(image.content).into_response()
    };
    let out = response.headers_mut();
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        out.insert(header::ETAG, etag);
    }
    for (name, value) in [
        (header::CACHE_CONTROL, "private, max-age=604800"),
        (header::VARY, "Cookie, Authorization"),
        (header::CONTENT_TYPE, image.mime),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        out.insert(name, HeaderValue::from_static(value));
    }
    response
}
