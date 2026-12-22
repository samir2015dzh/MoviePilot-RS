//! 按内容识别图片并校验结构（Python 用 Pillow 的 `Image.open` 与 `verify`）。
//!
//! 只读文件结构，不解码像素：标记、块长度、校验和、尺寸与帧必须合理。支持 PNG、JPEG、GIF、WebP、BMP、ICO、AVIF，判断
//! 依据是 Pillow 13 对应插件的读取代码。
//!
//! 与 Pillow 的差异：
//!
//! - 其他格式（TIFF、JPEG 2000、PCX、PPM、TGA、PSD、ICNS、DDS 等）一律拒绝，浏览器大多不能显示，图片站点也不提供；
//! - 多图 JPEG（MPO）按 `image/jpeg` 返回，Pillow 给出浏览器不认识的 `image/mpo`；
//! - PNG 文本块不解压，Pillow 解压后超过 1 MiB 时拒绝；
//! - 要求 WebP 动画的每一帧、ICO 里的 PNG 与 AVIF 的图像数据完整，Pillow 打开时不检查这些；反过来，AVIF 的编码参数与动画轨
//!   这里不检查。逐条的差异数量固定在 `tests/contract.rs`。

mod avif;
mod bmp;
mod gif;
mod ico;
mod jpeg;
mod png;
mod webp;

/// 像素数上限，超过即视为解压炸弹（Pillow 的 `2 * MAX_IMAGE_PIXELS`）。
const MAX_PIXELS: u64 = 2 * 89_478_485;

/// 识别图片类型；不是支持的图片或结构不完整时为 `None`。
///
/// `verify` 为假时只读格式头，用于已经校验过的缓存。
#[must_use]
pub fn identify(content: &[u8], verify: bool) -> Option<&'static str> {
    let (size, mime) = if content.starts_with(png::MAGIC) {
        (png::check(content, verify)?, "image/png")
    } else if content.starts_with(b"\xff\xd8\xff") {
        (jpeg::check(content)?, "image/jpeg")
    } else if content.starts_with(b"GIF87a") || content.starts_with(b"GIF89a") {
        (gif::check(content)?, "image/gif")
    } else if content.starts_with(b"RIFF") {
        (webp::check(content)?, "image/webp")
    } else if content.starts_with(b"BM") {
        (bmp::check(content)?, "image/bmp")
    } else if content.starts_with(b"\0\0\x01\0") {
        (ico::check(content)?, "image/x-icon")
    } else if content.get(4..8) == Some(b"ftyp") {
        (avif::check(content)?, "image/avif")
    } else {
        return None;
    };
    size_ok(size).then_some(mime)
}

/// 尺寸为正且不超过像素上限。
fn size_ok((width, height): (u32, u32)) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    pixels > 0 && pixels <= MAX_PIXELS
}

/// 顺序读取；越界时为 `None`。
#[derive(Clone)]
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(length)?;
        let out = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    /// 最多读 `length` 字节，到末尾时变短。
    fn take_up_to(&mut self, length: usize) -> &'a [u8] {
        let rest = self.data.get(self.pos..).unwrap_or_default();
        let out = &rest[..length.min(rest.len())];
        self.pos += out.len();
        out
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn byte(&mut self) -> Option<u8> {
        self.array::<1>().map(|[b]| b)
    }
}

fn array_at<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset.checked_add(N)?)?.try_into().ok()
}

fn be16(data: &[u8], offset: usize) -> Option<u16> {
    array_at(data, offset).map(u16::from_be_bytes)
}

fn be32(data: &[u8], offset: usize) -> Option<u32> {
    array_at(data, offset).map(u32::from_be_bytes)
}

fn le16(data: &[u8], offset: usize) -> Option<u16> {
    array_at(data, offset).map(u16::from_le_bytes)
}

fn le32(data: &[u8], offset: usize) -> Option<u32> {
    array_at(data, offset).map(u32::from_le_bytes)
}

/// 三字节小端整数。
fn le24(data: &[u8], offset: usize) -> Option<u32> {
    array_at::<3>(data, offset).map(|[a, b, c]| u32::from_le_bytes([a, b, c, 0]))
}

/// 32 位长度转成下标。
fn index(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}
