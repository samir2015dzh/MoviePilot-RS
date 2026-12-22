//! BMP（Pillow `BmpImagePlugin`）：文件头、位深、压缩方式与颜色掩码。

use super::{Reader, le16, le32};

/// 32 位图支持的颜色掩码。
const MASKS_32: [[u32; 4]; 8] = [
    [0xff_0000, 0xff00, 0xff, 0],
    [0xff00_0000, 0xff_0000, 0xff00, 0],
    [0xff00_0000, 0xff00, 0xff, 0],
    [0xff00_0000, 0xff_0000, 0xff00, 0xff],
    [0xff, 0xff00, 0xff_0000, 0xff00_0000],
    [0xff_0000, 0xff00, 0xff, 0xff00_0000],
    [0xff00_0000, 0xff00, 0xff, 0xff_0000],
    [0, 0, 0, 0],
];

/// 位图信息头之后得到的内容。
pub(super) struct Bitmap {
    pub(super) size: (u32, u32),
    pub(super) bits: u16,
    /// 头、掩码与调色板占用的字节数
    pub(super) header: usize,
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    content.get(..14)?;
    bitmap(&content[14..]).map(|b| b.size)
}

/// 从信息头开始读（ICO 里的位图没有文件头）。
pub(super) fn bitmap(content: &[u8]) -> Option<Bitmap> {
    let mut reader = Reader::new(content);
    let header_size = u32::from_le_bytes(reader.array()?);
    if !matches!(header_size, 12 | 40 | 52 | 56 | 64 | 108 | 124) {
        return None;
    }
    let data = reader.take(super::index(header_size) - 4)?;
    let (size, bits, compression, colors, padding) = if header_size == 12 {
        let size = (u32::from(le16(data, 0)?), u32::from(le16(data, 2)?));
        (size, le16(data, 6)?, 0, 0, 3)
    } else {
        let height = le32(data, 4)?;
        // 高度为负表示自上而下。
        let height = if data[7] == 0xff {
            height.wrapping_neg()
        } else {
            height
        };
        let size = (le32(data, 0)?, height);
        (size, le16(data, 10)?, le32(data, 12)?, le32(data, 28)?, 4)
    };
    if !matches!(bits, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    match compression {
        0..=2 => {}
        3 => {
            let mut masks = [0; 4];
            if data.len() >= 48 {
                let count = if data.len() >= 52 { 4 } else { 3 };
                for (i, mask) in masks.iter_mut().take(count).enumerate() {
                    *mask = le32(data, 36 + i * 4)?;
                }
            } else {
                for mask in masks.iter_mut().take(3) {
                    *mask = u32::from_le_bytes(reader.array()?);
                }
            }
            let rgb = [masks[0], masks[1], masks[2]];
            let supported = match bits {
                32 => MASKS_32.contains(&masks),
                24 => rgb == [0xff_0000, 0xff00, 0xff],
                16 => rgb == [0xf800, 0x7e0, 0x1f] || rgb == [0x7c00, 0x3e0, 0x1f],
                _ => false,
            };
            if !supported {
                return None;
            }
        }
        _ => return None,
    }
    if bits <= 8 {
        let colors = if colors == 0 { 1 << bits } else { colors };
        if colors > 65536 {
            return None;
        }
        reader.take_up_to(padding * super::index(colors));
    }
    Some(Bitmap {
        size,
        bits,
        header: reader.pos,
    })
}
