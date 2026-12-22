//! WebP（Pillow 用 libwebp 的 `WebPAnimDecoder`）：检查 RIFF 容器、画布与首帧的码流头。

use super::{Reader, index, le16, le24, le32, size_ok};

struct Chunk<'a> {
    kind: [u8; 4],
    data: &'a [u8],
}

/// 读一块，数据按偶数对齐；长度超出时为 `None`。
fn chunk<'a>(reader: &mut Reader<'a>) -> Option<Chunk<'a>> {
    let kind = reader.array()?;
    let length = index(u32::from_le_bytes(reader.array()?));
    let data = reader.take(length)?;
    if length % 2 == 1 {
        reader.take(1)?;
    }
    Some(Chunk { kind, data })
}

/// 有损码流头。
fn vp8(data: &[u8]) -> Option<(u32, u32)> {
    let bits = le24(data, 0)?;
    let key_frame = bits & 1 == 0;
    let profile_ok = (bits >> 1) & 7 <= 3;
    let shown = (bits >> 4) & 1 == 1;
    let partition_ok = index(bits >> 5) < data.len();
    if !(key_frame && profile_ok && shown && partition_ok) || data.get(3..6)? != b"\x9d\x01\x2a" {
        return None;
    }
    let width = u32::from(le16(data, 6)? & 0x3fff);
    let height = u32::from(le16(data, 8)? & 0x3fff);
    Some((width, height))
}

/// 无损码流头。
fn vp8l(data: &[u8]) -> Option<(u32, u32)> {
    let bits = le32(data, 1)?;
    (data[0] == 0x2f && bits >> 29 == 0)
        .then_some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
}

/// 一帧：可选的透明通道，后跟码流。
fn frame(reader: &mut Reader<'_>) -> Option<(u32, u32)> {
    let mut alpha = false;
    loop {
        let part = chunk(reader)?;
        match &part.kind {
            b"ALPH" if !alpha => alpha = true,
            b"VP8 " => return vp8(part.data).filter(|s| s.0 > 0 && s.1 > 0),
            b"VP8L" if !alpha => return vp8l(part.data),
            _ => return None,
        }
    }
}

/// 扩展格式：画布之后是静态图片，或若干动画帧。
fn extended(header: &[u8], reader: &mut Reader<'_>) -> Option<(u32, u32)> {
    let flags = *header.first()?;
    // 动画、XMP、EXIF、透明、色彩配置以外的标志位 libwebp 不接受。
    if flags & !0x3e != 0 {
        return None;
    }
    let animated = flags & 2 != 0;
    let canvas = (le24(header, 4)? + 1, le24(header, 7)? + 1);
    let mut frames = 0;
    let mut loops = false;
    while reader.pos < reader.data.len() {
        let mut ahead = reader.clone();
        let part = chunk(&mut ahead)?;
        match &part.kind {
            b"ALPH" | b"VP8 " | b"VP8L" => {
                if animated || frames > 0 || frame(reader)? != canvas {
                    return None;
                }
                frames += 1;
                continue;
            }
            b"ANIM" => {
                loops = part.data.len() >= 6;
                if !loops {
                    return None;
                }
            }
            b"ANMF" if animated => {
                let data = part.data;
                let (x, y) = (le24(data, 0)? * 2, le24(data, 3)? * 2);
                let size = (le24(data, 6)? + 1, le24(data, 9)? + 1);
                let inside = x + size.0 <= canvas.0 && y + size.1 <= canvas.1;
                if !loops || !inside || frame(&mut Reader::new(data.get(16..)?))? != size {
                    return None;
                }
                frames += 1;
            }
            // 静态图片里的动画帧，以及元数据与未知块，一概跳过。
            _ => {}
        }
        *reader = ahead;
    }
    (frames > 0).then_some(canvas)
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    if content.get(8..12)? != b"WEBP" {
        return None;
    }
    // 容器之后的多余数据忽略，不足则是截断。
    let end = index(le32(content, 4)?).checked_add(8)?;
    let mut reader = Reader::new(content.get(..end)?);
    reader.take(12)?;
    let mut ahead = reader.clone();
    let first = chunk(&mut ahead)?;
    let size = match &first.kind {
        b"VP8X" => {
            reader = ahead;
            extended(first.data, &mut reader)?
        }
        b"VP8 " | b"VP8L" => frame(&mut reader)?,
        _ => return None,
    };
    size_ok(size).then_some(size)
}
