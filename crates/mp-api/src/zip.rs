//! 生成 ZIP 归档（Python `zipfile.ZipFile(mode="w", compression=ZIP_DEFLATED)` 与 `writestr`）。
//!
//! 只用于少量小文件：全部内容在内存里，不支持 ZIP64。

use std::io::{self, Write as _};

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use jiff::civil::DateTime;

/// 解压所需版本 2.0。
const VERSION: u16 = 20;
/// 文件名为 UTF-8。
const UTF8_NAME: u16 = 0x0800;
const DEFLATED: u16 = 8;
/// 由 Unix 生成，文件权限 0600。
const MADE_BY_UNIX: u16 = (3 << 8) | VERSION;
const MODE: u32 = 0o600 << 16;

fn too_large<E>(_: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "归档内容过大")
}

/// 修改时间的 DOS 表示：早于 1980 年时取 1980-01-01。
fn dos_time(modified: DateTime) -> [u16; 2] {
    let modified = modified.max(jiff::civil::date(1980, 1, 1).at(0, 0, 0, 0));
    let part = |value: i8| u16::from(value.unsigned_abs());
    let year = (modified.year() - 1980).unsigned_abs();
    [
        part(modified.hour()) << 11 | part(modified.minute()) << 5 | (part(modified.second()) / 2),
        year << 9 | part(modified.month()) << 5 | part(modified.day()),
    ]
}

fn put16(out: &mut Vec<u8>, values: &[u16]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn put32(out: &mut Vec<u8>, values: &[u32]) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

/// 把若干文件压缩成一个归档。
///
/// # Errors
///
/// 归档超过 4 GiB、条目超过 65535 个或文件名过长。
pub(crate) fn archive<'a>(
    entries: impl IntoIterator<Item = (String, &'a [u8])>,
    modified: DateTime,
) -> io::Result<Vec<u8>> {
    let time = dos_time(modified);
    let mut out = Vec::new();
    let mut directory = Vec::new();
    let mut count = 0_u16;
    for (name, content) in entries {
        let offset = u32::try_from(out.len()).map_err(too_large)?;
        let mut crc = Crc::new();
        crc.update(content);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(content)?;
        let compressed = encoder.finish()?;
        let flags = if name.is_ascii() { 0 } else { UTF8_NAME };
        let sizes = [
            crc.sum(),
            u32::try_from(compressed.len()).map_err(too_large)?,
            u32::try_from(content.len()).map_err(too_large)?,
        ];
        let name_length = u16::try_from(name.len()).map_err(too_large)?;

        put32(&mut out, &[0x0403_4b50]);
        put16(&mut out, &[VERSION, flags, DEFLATED, time[0], time[1]]);
        put32(&mut out, &sizes);
        put16(&mut out, &[name_length, 0]);
        out.extend(name.as_bytes());
        out.extend(compressed);

        put32(&mut directory, &[0x0201_4b50]);
        put16(
            &mut directory,
            &[MADE_BY_UNIX, VERSION, flags, DEFLATED, time[0], time[1]],
        );
        put32(&mut directory, &sizes);
        // 附加字段长度、注释长度、分卷号与内部属性都为 0。
        put16(&mut directory, &[name_length, 0, 0, 0, 0]);
        put32(&mut directory, &[MODE, offset]);
        directory.extend(name.as_bytes());
        count = count.checked_add(1).ok_or_else(|| too_large(()))?;
    }
    let start = u32::try_from(out.len()).map_err(too_large)?;
    let size = u32::try_from(directory.len()).map_err(too_large)?;
    out.extend(directory);
    put32(&mut out, &[0x0605_4b50]);
    put16(&mut out, &[0, 0, count, count]);
    put32(&mut out, &[size, start]);
    put16(&mut out, &[0]);
    Ok(out)
}
