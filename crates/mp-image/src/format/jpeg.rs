//! JPEG（Pillow `JpegImagePlugin`）：逐个标记读到扫描数据开始处。

use super::{Reader, be16};

/// 读一段：两字节长度（含自身）加数据。长度小于 2 时 Pillow 当成空段。
fn segment<'a>(reader: &mut Reader<'a>) -> Option<&'a [u8]> {
    let length = usize::from(u16::from_be_bytes(reader.array()?));
    reader.take(length.saturating_sub(2))
}

/// 帧头：只支持 8 位、1/3/4 个分量。
fn frame(data: &[u8]) -> Option<(u32, u32)> {
    let height = be16(data, 1)?;
    let width = be16(data, 3)?;
    let layers = *data.get(5)?;
    let ok = data[0] == 8 && matches!(layers, 1 | 3 | 4) && (data.len() - 6).is_multiple_of(3);
    ok.then_some((u32::from(width), u32::from(height)))
}

fn quantization(mut data: &[u8]) -> Option<()> {
    while let Some(first) = data.first() {
        let precision = if first >> 4 == 0 { 1 } else { 2 };
        data = data.get(1 + precision * 64..)?;
    }
    Some(())
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    let mut reader = Reader::new(content);
    // Pillow 读掉前三个字节后把第三个 0xFF 当作下一个标记的开头。
    reader.take(3)?;
    let mut size = None;
    let mut icc = false;
    let mut short_icc = false;
    let mut pending = Some(0xff);
    while let Some(byte) = pending {
        if byte != 0xff {
            pending = reader.byte();
            continue;
        }
        let Some(marker) = reader.byte() else { break };
        match marker {
            // 填充。
            0xff => continue,
            // 转义的 0xFF，以及没有长度的标记。
            0x00 | 0xc8 | 0xd0..=0xd9 | 0xf0..=0xfd => {}
            // 扫描数据开始。
            0xda => {
                segment(&mut reader)?;
                break;
            }
            0xc4 | 0xcc | 0xdc | 0xdd | 0xdf | 0xfe => {
                segment(&mut reader)?;
            }
            0xdb => quantization(segment(&mut reader)?)?,
            0xc0..=0xcf | 0xde => {
                size = Some(frame(segment(&mut reader)?)?);
                if icc && short_icc {
                    return None;
                }
                icc = false;
            }
            0xe0..=0xef => {
                let data = segment(&mut reader)?;
                let short = (marker == 0xe0 && data.starts_with(b"JFIF"))
                    || (marker == 0xee && data.starts_with(b"Adobe"));
                if short && data.len() < 7 {
                    return None;
                }
                if marker == 0xe2 && data.starts_with(b"ICC_PROFILE\0") {
                    icc = true;
                    short_icc |= data.len() < 14;
                }
            }
            _ => return None,
        }
        pending = reader.byte();
    }
    size
}
