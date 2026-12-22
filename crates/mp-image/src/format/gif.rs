//! GIF（Pillow `GifImagePlugin`）：读到第一帧的图像描述符。

use super::{Reader, le16, size_ok};

/// 一个数据子块；长度为 0 或已到末尾时为 `None`，数据不足时变短。
fn block<'a>(reader: &mut Reader<'a>) -> Option<&'a [u8]> {
    let length = reader.byte().filter(|n| *n != 0)?;
    Some(reader.take_up_to(usize::from(length)))
}

fn skip_blocks(reader: &mut Reader<'_>) {
    // Pillow 以“读到空数据”为结束，长度非零但已到末尾时同样停下。
    while block(reader).is_some_and(|b| !b.is_empty()) {}
}

/// 读调色板；中途截断且前面全是灰阶时 Pillow 会越界报错。
fn palette(reader: &mut Reader<'_>, flags: u8) -> Option<()> {
    if flags & 0x80 == 0 {
        return Some(());
    }
    let data = reader.take_up_to(3 << ((flags & 7) + 1));
    for (i, entry) in data.chunks(3).enumerate() {
        let gray = |b: &u8| usize::from(*b) == i;
        if entry.iter().any(|b| !gray(b)) {
            return Some(());
        }
        if entry.len() < 3 {
            return None;
        }
    }
    Some(())
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    let mut reader = Reader::new(content);
    let screen = reader.take_up_to(13);
    let flags = *screen.get(10)?;
    let mut size = (u32::from(le16(screen, 6)?), u32::from(le16(screen, 8)?));
    if flags & 0x80 != 0 {
        screen.get(11)?;
    }
    palette(&mut reader, flags)?;
    loop {
        match reader.byte()? {
            b';' => return None,
            b'!' => {
                let label = reader.byte()?;
                let data = block(&mut reader);
                match (label, data) {
                    (0xf9, Some(data)) => {
                        // 有透明色时要读到第 4 个字节，否则到第 3 个。
                        data.get(if data.first()? & 1 == 1 { 3 } else { 2 })?;
                    }
                    (0xfe, data) => {
                        if data.is_some_and(|d| !d.is_empty()) {
                            skip_blocks(&mut reader);
                        }
                        continue;
                    }
                    _ => {}
                }
                skip_blocks(&mut reader);
            }
            b',' => {
                let frame = reader.take(9)?;
                let field = |offset| le16(frame, offset).map(u32::from);
                // 画面超出屏幕时按画面扩大。
                size.0 = size.0.max(field(0)? + field(4)?);
                size.1 = size.1.max(field(2)? + field(6)?);
                palette(&mut reader, frame[8])?;
                reader.byte()?;
                return size_ok(size).then_some(size);
            }
            _ => {}
        }
    }
}
