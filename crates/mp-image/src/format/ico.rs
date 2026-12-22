//! ICO（Pillow `IcoImagePlugin`）：取尺寸最大的一项，检查其中的 PNG 或位图。

use super::{Reader, bmp, index, le16, le32, png, size_ok};

struct Entry {
    size: (u32, u32),
    bits: u16,
    colors: u8,
    offset: usize,
}

impl Entry {
    /// 色深，用来在同尺寸的条目中排序：没有写时按颜色数推算。
    fn depth(&self) -> u32 {
        match (self.bits, self.colors) {
            (0, 0 | 1) => 256,
            (0, colors) => u32::from(colors).next_power_of_two().trailing_zeros(),
            (bits, _) => u32::from(bits),
        }
    }
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    let mut reader = Reader::new(content);
    let count = le16(reader.take(6)?, 4)?;
    let mut largest: Option<Entry> = None;
    for _ in 0..count {
        let data = reader.take(16)?;
        let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        let entry = Entry {
            size: (side(data[0]), side(data[1])),
            colors: data[2],
            bits: le16(data, 6)?,
            offset: index(le32(data, 12)?),
        };
        // 面积相同时取色深小的，再相同时取靠前的。
        let rank = |e: &Entry| (std::cmp::Reverse(e.size.0 * e.size.1), e.depth());
        if largest.as_ref().is_none_or(|e| rank(&entry) < rank(e)) {
            largest = Some(entry);
        }
    }
    let entry = largest?;
    let data = content.get(entry.offset..)?;
    if data.starts_with(png::MAGIC) {
        return png::check(data, true);
    }
    let bitmap = bmp::bitmap(data)?;
    // 高度包含等高的透明掩码。
    let (width, height) = (bitmap.size.0, bitmap.size.1 / 2);
    if !size_ok(bitmap.size) || !size_ok((width, height)) {
        return None;
    }
    let row = (u64::from(width) * u64::from(bitmap.bits)).div_ceil(32) * 4;
    let needed = usize::try_from(row * u64::from(height)).ok()?;
    data.get(bitmap.header..)?.get(..needed)?;
    Some((width, height))
}
