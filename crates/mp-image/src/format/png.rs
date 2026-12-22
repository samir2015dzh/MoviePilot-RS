//! PNG（Pillow `PngImagePlugin`）：打开时读到第一个图像数据块，校验时核对全部块的 CRC。

use super::{Reader, be32, index};

pub(super) const MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// 位深与颜色类型的合法组合（`_MODES`），值为 `tRNS` 的最短长度。
const fn trns_length(depth: u8, color: u8) -> Option<usize> {
    Some(match (depth, color) {
        (1 | 2 | 4 | 8 | 16, 0) => 2,
        (8 | 16, 2) => 6,
        (1 | 2 | 4 | 8, 3) | (8 | 16, 4 | 6) => 0,
        _ => return None,
    })
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut n = 0;
    while n < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let mut value = n as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[n] = value;
        n += 1;
    }
    table
};

fn crc32(parts: [&[u8]; 2]) -> u32 {
    let crc = parts.into_iter().flatten().fold(u32::MAX, |crc, byte| {
        CRC_TABLE[usize::from(crc.to_le_bytes()[0] ^ byte)] ^ (crc >> 8)
    });
    !crc
}

struct Chunk<'a> {
    kind: [u8; 4],
    length: usize,
    start: usize,
    data: &'a [u8],
}

/// 读块头；数据按长度截取，可能不足。
fn header<'a>(reader: &mut Reader<'a>) -> Option<Chunk<'a>> {
    let start = reader.pos;
    let length = index(u32::from_be_bytes(reader.array()?));
    let kind: [u8; 4] = reader.array()?;
    if !kind.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return None;
    }
    let data = reader.clone().take_up_to(length);
    Some(Chunk {
        kind,
        length,
        start,
        data,
    })
}

/// 跳过数据并核对 CRC。
fn finish(reader: &mut Reader<'_>, chunk: &Chunk<'_>) -> Option<()> {
    let data = reader.take(chunk.length)?;
    let expected = u32::from_be_bytes(reader.array()?);
    (crc32([&chunk.kind, data]) == expected).then_some(())
}

/// 逐帧动画（APNG）的顺序号与范围检查。
fn frame_control(data: &[u8], size: (u32, u32), sequence: &mut Option<u32>) -> Option<()> {
    if data.len() < 26 {
        return None;
    }
    next_sequence(be32(data, 0)?, sequence)?;
    let field = |offset| be32(data, offset).map(u64::from);
    let inside =
        field(12)? + field(4)? <= u64::from(size.0) && field(16)? + field(8)? <= u64::from(size.1);
    inside.then_some(())
}

fn next_sequence(value: u32, sequence: &mut Option<u32>) -> Option<()> {
    let expected = sequence.map_or(Some(0), |s| s.checked_add(1))?;
    *sequence = Some(value);
    (value == expected).then_some(())
}

pub(super) fn check(content: &[u8], verify: bool) -> Option<(u32, u32)> {
    let mut reader = Reader::new(content);
    reader.take(MAGIC.len())?;
    let mut size = (0, 0);
    let mut transparency = None;
    let mut sequence = None;
    let first_data = loop {
        let chunk = header(&mut reader)?;
        // 声明的长度够用而数据不足时，`finish` 会拒绝。
        let data = chunk.data;
        let at_least = |length: usize| (data.len() >= length).then_some(());
        match &chunk.kind {
            b"IDAT" => break Some(chunk.start),
            b"IEND" => break None,
            b"IHDR" => {
                at_least(13)?;
                size = (be32(data, 0)?, be32(data, 4)?);
                transparency = trns_length(data[8], data[9]).or(transparency);
                if data[11] != 0 {
                    return None;
                }
            }
            b"tRNS" => at_least(transparency.unwrap_or(0))?,
            b"gAMA" => at_least(4)?,
            b"cHRM" => at_least(32)?,
            b"sRGB" => at_least(1)?,
            b"pHYs" => at_least(9)?,
            b"acTL" => at_least(8)?,
            b"fcTL" => frame_control(data, size, &mut sequence)?,
            b"fdAT" => {
                let value = be32(data, 0)?;
                // 没有 fcTL 就出现帧数据。
                sequence?;
                next_sequence(value, &mut sequence)?;
                break Some(chunk.start);
            }
            // 压缩方式只有 0。
            b"iCCP" => {
                let end = data.iter().position(|b| *b == 0).map_or(0, |i| i + 1);
                if *data.get(end)? != 0 {
                    return None;
                }
            }
            b"zTXt" => {
                let method = data
                    .iter()
                    .position(|b| *b == 0)
                    .and_then(|i| data.get(i + 1));
                if method.is_some_and(|m| *m != 0) {
                    return None;
                }
            }
            _ => {}
        }
        finish(&mut reader, &chunk)?;
    };
    // 颜色类型不合法。
    transparency?;
    if verify {
        reader.pos = first_data?;
        loop {
            let chunk = header(&mut reader)?;
            if &chunk.kind == b"IEND" {
                break;
            }
            finish(&mut reader, &chunk)?;
        }
    }
    Some(size)
}
