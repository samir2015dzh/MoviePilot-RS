//! 下载图片的校验与落盘格式（Python `app/domain/artwork.py` 的 `normalize_artwork`）。
//!
//! - SVG：去掉开头的 BOM 与空白后以 `<?xml`、`<!--` 或 `<svg` 开头时按 SVG 检查；含 `DOCTYPE`/`ENTITY`
//!   声明直接拒绝；能解析且根元素是无命名空间或 SVG 命名空间的 `svg` 时原样保留（`.svg`），否则按位图继续。
//! - JPEG、PNG 原样保留（`.jpg`/`.png`），校验规则对齐 Pillow 的 `Image.open` + `verify()`：JPEG 逐个读取
//!   标记段直到扫描开始（段长度不足、精度不是 8 位、分量数不是 1/3/4、尺寸为 0 都无效）；PNG 逐块检查块名
//!   与 CRC，IHDR 的位深/颜色类型组合必须可识别，再从 IDAT 起校验到 IEND。
//! - WebP 解码后转成 PNG（有透明通道为 RGBA，否则 RGB），像素与 Pillow 输出一致，压缩字节不同。
//! - GIF、BMP、TIFF、ICO 等按文件头识别为“不支持的格式”；其他内容都视为无效图片。
//!
//! 错误都是 Python `ValueError`（超大尺寸图片为 Pillow 的 `DecompressionBombError`），消息与 Python 相同。

use std::io::Cursor;
use std::sync::LazyLock;

use crate::error::PyError;

/// 无效图片的消息。
pub const INVALID_IMAGE: &str = "下载内容不是有效的媒体图片";
/// 带 DTD 或实体声明的 SVG 的消息。
pub const SVG_DECLARATION: &str = "不支持包含文档类型或实体声明的 SVG 图片";
const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";

static DECLARATION: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i-u)<!\s*(?:DOCTYPE|ENTITY)\b").unwrap_or_else(|_| unreachable!())
});

fn invalid() -> PyError {
    PyError::value(INVALID_IMAGE)
}

/// 校验图片并返回落盘字节与小写后缀（`.jpg`、`.png`、`.svg`）。
pub fn normalize_artwork(content: &[u8]) -> Result<(Vec<u8>, &'static str), PyError> {
    let probe_start = content
        .iter()
        .position(|b| !matches!(b, 0xEF | 0xBB | 0xBF | b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(content.len());
    let probe = &content[probe_start..];
    if probe.starts_with(b"<?xml") || probe.starts_with(b"<!--") || probe.starts_with(b"<svg") {
        if DECLARATION.is_match(content) {
            return Err(PyError::value(SVG_DECLARATION));
        }
        if is_svg_document(content) {
            return Ok((content.to_vec(), ".svg"));
        }
    }
    if content.starts_with(b"\xFF\xD8\xFF") {
        let size = jpeg::open(content)?;
        bomb_check(size)?;
        return Ok((content.to_vec(), ".jpg"));
    }
    if content.starts_with(png_check::SIGNATURE) {
        let (size, idat) = png_check::open(content)?;
        bomb_check(size)?;
        png_check::verify(content, idat)?;
        return Ok((content.to_vec(), ".png"));
    }
    if content.len() >= 12 && &content[..4] == b"RIFF" && &content[8..12] == b"WEBP" {
        return webp_to_png(content).map(|png| (png, ".png"));
    }
    if let Some(format) = other_format(content) {
        return Err(PyError::value(format!("不支持的媒体图片格式：{format}")));
    }
    Err(invalid())
}

/// Pillow `MAX_IMAGE_PIXELS`。
const MAX_IMAGE_PIXELS: u64 = 1024 * 1024 * 1024 / 4 / 3;

/// `Image._decompression_bomb_check`：像素数超过上限两倍时报 `DecompressionBombError`（超过上限只告警）。
fn bomb_check((width, height): (u32, u32)) -> Result<(), PyError> {
    let pixels = u64::from(width.max(1)) * u64::from(height.max(1));
    if pixels > 2 * MAX_IMAGE_PIXELS {
        return Err(PyError {
            class: "DecompressionBombError",
            message: format!(
                "Image size ({pixels} pixels) exceeds limit of {} pixels, could be decompression bomb DOS attack.",
                2 * MAX_IMAGE_PIXELS
            ),
        });
    }
    Ok(())
}

/// `ElementTree.fromstring` 能解析且根元素为 `svg`（无命名空间或 SVG 命名空间）。只接受 UTF-8 文本
/// （可带 BOM）。
fn is_svg_document(content: &[u8]) -> bool {
    let body = content.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(content);
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let Ok(document) = roxmltree::Document::parse(text) else {
        return false;
    };
    let tag = document.root_element().tag_name();
    tag.name() == "svg" && tag.namespace().is_none_or(|ns| ns == SVG_NAMESPACE)
}

/// 其他常见位图格式的文件头（Pillow 能识别但不在支持范围内）。
fn other_format(content: &[u8]) -> Option<&'static str> {
    if content.starts_with(b"GIF87a") || content.starts_with(b"GIF89a") {
        return Some("GIF");
    }
    if content.starts_with(b"BM") && content.len() >= 26 {
        return Some("BMP");
    }
    if content.starts_with(b"II*\0") || content.starts_with(b"MM\0*") {
        return Some("TIFF");
    }
    if content.starts_with(b"\0\0\x01\0") {
        return Some("ICO");
    }
    None
}

/// WebP 解码后编码为 PNG（Pillow `image.save(output, format="PNG")`）。
fn webp_to_png(content: &[u8]) -> Result<Vec<u8>, PyError> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(content)).map_err(|_| invalid())?;
    let (width, height) = decoder.dimensions();
    bomb_check((width, height))?;
    let alpha = decoder.has_alpha();
    let size = decoder.output_buffer_size().ok_or_else(invalid)?;
    let mut pixels = vec![0u8; size];
    decoder.read_image(&mut pixels).map_err(|_| invalid())?;
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(if alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|_| invalid())?;
        writer.write_image_data(&pixels).map_err(|_| invalid())?;
        writer.finish().map_err(|_| invalid())?;
    }
    Ok(out)
}

/// 顺序读取器（越界即 Pillow 的 `struct.error`/截断读取，图片无效）。
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    /// `fp.read(n)`：可能不足 `n` 字节。
    fn read(&mut self, n: usize) -> &'a [u8] {
        let end = self.pos.saturating_add(n).min(self.data.len());
        let out = &self.data[self.pos..end];
        self.pos = end;
        out
    }

    /// `ImageFile._safe_read`：不足即截断错误。
    fn safe_read(&mut self, n: usize) -> Result<&'a [u8], PyError> {
        let out = self.read(n);
        if out.len() < n {
            return Err(invalid());
        }
        Ok(out)
    }
}

fn be16(data: &[u8], offset: usize) -> Result<u16, PyError> {
    data.get(offset..offset + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(invalid)
}

fn be32(data: &[u8], offset: usize) -> Result<u32, PyError> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(invalid)
}

mod jpeg {
    //! Pillow `JpegImagePlugin.JpegImageFile._open` 的标记段校验。

    use super::{PyError, Reader, be16, be32, invalid};

    #[derive(Clone, Copy)]
    enum Handler {
        None,
        Skip,
        App,
        Sof,
        Dqt,
    }

    fn handler(marker: u16) -> Option<Handler> {
        Some(match marker {
            0xFFC0..=0xFFC3 | 0xFFC5..=0xFFC7 | 0xFFC9..=0xFFCB | 0xFFCD..=0xFFCF | 0xFFDE => {
                Handler::Sof
            }
            0xFFC4 | 0xFFCC | 0xFFDA | 0xFFDC | 0xFFDD | 0xFFDF => Handler::Skip,
            0xFFDB => Handler::Dqt,
            0xFFE0..=0xFFEF | 0xFFFE => Handler::App,
            0xFFC8 | 0xFFD0..=0xFFD9 | 0xFFF0..=0xFFFD => Handler::None,
            _ => return None,
        })
    }

    /// 段内容（长度字段减 2；不足两字节的长度字段无效，负长度读空）。
    fn segment<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], PyError> {
        let length = reader.read(2);
        if length.len() < 2 {
            return Err(invalid());
        }
        let n = i64::from(u16::from_be_bytes([length[0], length[1]])) - 2;
        if n <= 0 {
            return Ok(&[]);
        }
        reader.safe_read(usize::try_from(n).map_err(|_| invalid())?)
    }

    /// `APP` 段中会在打开时解析的头部（JFIF、Adobe、Photoshop）。
    fn app(marker: u16, data: &[u8]) -> Result<(), PyError> {
        if (marker == 0xFFE0 && data.starts_with(b"JFIF"))
            || (marker == 0xFFEE && data.starts_with(b"Adobe"))
        {
            be16(data, 5)?;
        } else if marker == 0xFFED && data.starts_with(b"Photoshop 3.0\0") {
            photoshop(data)?;
        }
        Ok(())
    }

    /// Photoshop 资源块：数据不足（`struct.error`）时停止，名称长度越界（`IndexError`）时无效。
    fn photoshop(data: &[u8]) -> Result<(), PyError> {
        let mut offset = 14usize;
        while offset.checked_add(4).and_then(|end| data.get(offset..end))
            == Some(b"8BIM".as_slice())
        {
            offset += 4;
            let Ok(code) = be16(data, offset) else {
                break;
            };
            offset += 2;
            let name_len = usize::from(*data.get(offset).ok_or_else(invalid)?);
            offset += 1 + name_len;
            offset += offset & 1;
            let Ok(size) = be32(data, offset) else {
                break;
            };
            offset += 4;
            let size = usize::try_from(size).map_err(|_| invalid())?;
            let available = data.len().saturating_sub(offset).min(size);
            if code == 0x03ED && available < 14 {
                break;
            }
            let Some(next) = offset.checked_add(size) else {
                break;
            };
            offset = next;
            offset += offset & 1;
        }
        Ok(())
    }

    fn sof(data: &[u8], mode: &mut bool, size: &mut (u32, u32)) -> Result<(), PyError> {
        *size = (u32::from(be16(data, 3)?), u32::from(be16(data, 1)?));
        let bits = *data.first().ok_or_else(invalid)?;
        if bits != 8 {
            return Err(invalid());
        }
        let layers = *data.get(5).ok_or_else(invalid)?;
        if !matches!(layers, 1 | 3 | 4) {
            return Err(invalid());
        }
        *mode = true;
        Ok(())
    }

    fn dqt(mut data: &[u8]) -> Result<(), PyError> {
        while let Some(&v) = data.first() {
            let precision = if v / 16 == 0 { 1 } else { 2 };
            let length = 1 + precision * 64;
            if data.len() < length {
                return Err(invalid());
            }
            data = &data[length..];
        }
        Ok(())
    }

    /// 打开并返回尺寸（宽, 高）。
    pub(super) fn open(content: &[u8]) -> Result<(u32, u32), PyError> {
        let mut reader = Reader::new(content, 3);
        let mut s: Vec<u8> = vec![0xFF];
        let mut has_mode = false;
        let mut size = (0u32, 0u32);
        while !s.is_empty() {
            if s[0] != 0xFF {
                s = reader.read(1).to_vec();
                continue;
            }
            s.extend_from_slice(reader.read(1));
            if s.len() < 2 {
                break;
            }
            let marker = u16::from_be_bytes([s[0], s[1]]);
            if let Some(kind) = handler(marker) {
                match kind {
                    Handler::None => {}
                    Handler::Skip => {
                        segment(&mut reader)?;
                    }
                    Handler::App => {
                        let data = segment(&mut reader)?;
                        app(marker, data)?;
                    }
                    Handler::Sof => {
                        let data = segment(&mut reader)?;
                        sof(data, &mut has_mode, &mut size)?;
                    }
                    Handler::Dqt => {
                        let data = segment(&mut reader)?;
                        dqt(data)?;
                    }
                }
                if marker == 0xFFDA {
                    break;
                }
                s = reader.read(1).to_vec();
            } else if marker == 0xFFFF {
                s = vec![0xFF];
            } else if marker == 0xFF00 {
                s = reader.read(1).to_vec();
            } else {
                return Err(invalid());
            }
        }
        if !has_mode || size.0 == 0 || size.1 == 0 {
            return Err(invalid());
        }
        Ok(size)
    }
}

mod png_check {
    //! Pillow `PngImagePlugin` 的打开与 `verify()` 校验。

    use super::{PyError, Reader, be32, invalid};

    pub(super) const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

    /// `ChunkStream.read`：块长度与块名（名字必须是四个 `\w` 字节）。
    fn chunk_header<'a>(reader: &mut Reader<'a>) -> Result<(&'a [u8], usize), PyError> {
        let head = reader.read(8);
        let cid = head.get(4..).unwrap_or(&[]);
        if cid.len() < 4 || !cid.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return Err(invalid());
        }
        let length = be32(head, 0)?;
        Ok((cid, usize::try_from(length).map_err(|_| invalid())?))
    }

    fn check_crc(reader: &mut Reader<'_>, cid: &[u8], data: &[u8]) -> Result<(), PyError> {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(cid);
        hasher.update(data);
        let expected = be32(reader.read(4), 0)?;
        if hasher.finalize() != expected {
            return Err(invalid());
        }
        Ok(())
    }

    /// `_MODES` 中可识别的（位深, 颜色类型）。
    fn known_mode(depth: u8, color: u8) -> bool {
        matches!(
            (depth, color),
            (1 | 2 | 4 | 8 | 16, 0) | (8 | 16, 2 | 4 | 6) | (1 | 2 | 4 | 8, 3)
        )
    }

    /// 打开：读取 IDAT 之前的块，返回尺寸与首个 IDAT 块头位置。
    pub(super) fn open(content: &[u8]) -> Result<((u32, u32), usize), PyError> {
        let mut reader = Reader::new(content, SIGNATURE.len());
        let mut mode = false;
        let mut size = (0u32, 0u32);
        let idat_header;
        loop {
            let header_pos = reader.pos;
            let (cid, length) = chunk_header(&mut reader)?;
            if cid == b"IDAT" || cid == b"fdAT" || cid == b"IEND" {
                idat_header = (cid == b"IDAT").then_some(header_pos);
                break;
            }
            let data = reader.safe_read(length)?;
            if cid == b"IHDR" {
                if length < 13 {
                    return Err(PyError::value("Truncated IHDR chunk"));
                }
                size = (be32(data, 0)?, be32(data, 4)?);
                mode = known_mode(data[8], data[9]);
                if data[11] != 0 {
                    return Err(invalid());
                }
            }
            check_crc(&mut reader, cid, data)?;
        }
        if !mode || size.0 == 0 || size.1 == 0 {
            return Err(invalid());
        }
        let start = idat_header.ok_or_else(invalid)?;
        Ok((size, start))
    }

    /// `verify()`：从首个 IDAT 起校验每块 CRC，直到 IEND（IEND 本身不校验）。
    pub(super) fn verify(content: &[u8], start: usize) -> Result<(), PyError> {
        let mut reader = Reader::new(content, start);
        loop {
            let (cid, length) = chunk_header(&mut reader)?;
            if cid == b"IEND" {
                return Ok(());
            }
            let data = reader.safe_read(length)?;
            check_crc(&mut reader, cid, data)?;
        }
    }
}
