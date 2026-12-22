//! 图片代理地址签名（Python `SecurityUtils.sign_url`，用途固定为 `image-proxy`），实现在 `mp-image`。
//!
//! 签名写在 URL 片段里，对相同的地址与密钥结果固定，浏览器缓存才能命中；密钥轮换后旧签名全部失效。

pub use mp_image::sign::IMAGE_PROXY;

/// 给 `http`/`https` 地址加上签名片段，原有片段丢弃；空地址、其他协议与没有主机的地址原样返回。
#[must_use]
pub fn sign_url(url: &str, secret: &str) -> String {
    mp_image::sign::sign_url(url, secret, IMAGE_PROXY)
}
