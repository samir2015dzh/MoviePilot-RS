//! 生成 ZIP 归档（Python `zipfile.ZipFile(mode="w", compression=ZIP_DEFLATED)` 与 `writestr`）。
//!
//! [`Archive`] 逐块生成，不把文件整个读进内存；[`archive`] 用于少量小文件。不支持 ZIP64，归档不超过 4 GiB。

use std::io::{self, Read, Write as _};

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use jiff::civil::DateTime;

/// 解压所需版本 2.0。
const VERSION: u16 = 20;
/// 长度与校验值写在内容之后。
const DATA_DESCRIPTOR: u16 = 0x0008;
/// 文件名为 UTF-8。
const UTF8_NAME: u16 = 0x0800;
const DEFLATED: u16 = 8;
/// 由 Unix 生成，文件权限 0600。
const MADE_BY_UNIX: u16 = (3 << 8) | VERSION;
const MODE: u32 = 0o600 << 16;
/// 每次读入的字节数。
const BLOCK_BYTES: u64 = 256 * 1024;

fn flags(name: &str) -> u16 {
    DATA_DESCRIPTOR | if name.is_ascii() { 0 } else { UTF8_NAME }
}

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

/// 正在写入的条目。
struct Current<R> {
    name: String,
    content: R,
    encoder: DeflateEncoder<Vec<u8>>,
    crc: Crc,
    /// 压缩前后的字节数
    sizes: [u64; 2],
    offset: u32,
}

/// 逐块生成的归档：每次最多读入 [`BLOCK_BYTES`]，长度与校验值写在条目内容之后。
pub(crate) struct Archive<R> {
    entries: std::vec::IntoIter<(String, R)>,
    current: Option<Current<R>>,
    time: [u16; 2],
    directory: Vec<u8>,
    count: u16,
    written: u64,
    finished: bool,
}

impl<R: Read> Archive<R> {
    pub(crate) fn new(entries: Vec<(String, R)>, modified: DateTime) -> Self {
        Self {
            entries: entries.into_iter(),
            current: None,
            time: dos_time(modified),
            directory: Vec::new(),
            count: 0,
            written: 0,
            finished: false,
        }
    }

    fn begin(&mut self, name: String, content: R) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        put32(&mut out, &[0x0403_4b50]);
        put16(
            &mut out,
            &[VERSION, flags(&name), DEFLATED, self.time[0], self.time[1]],
        );
        // 校验值与长度见条目内容之后的数据描述符。
        put32(&mut out, &[0, 0, 0]);
        put16(
            &mut out,
            &[u16::try_from(name.len()).map_err(too_large)?, 0],
        );
        out.extend(name.as_bytes());
        self.current = Some(Current {
            name,
            content,
            encoder: DeflateEncoder::new(Vec::new(), Compression::default()),
            crc: Crc::new(),
            sizes: [0, 0],
            offset: u32::try_from(self.written).map_err(too_large)?,
        });
        Ok(out)
    }

    /// 压缩当前条目的下一块；读完时补上数据描述符，并记入目录。
    fn compress(&mut self, mut current: Current<R>) -> io::Result<Vec<u8>> {
        let mut block = Vec::new();
        let read = current
            .content
            .by_ref()
            .take(BLOCK_BYTES)
            .read_to_end(&mut block)?;
        if read > 0 {
            current.crc.update(&block);
            current.encoder.write_all(&block)?;
            let out = std::mem::take(current.encoder.get_mut());
            current.sizes[0] += out.len() as u64;
            current.sizes[1] += block.len() as u64;
            self.current = Some(current);
            return Ok(out);
        }
        let mut out = current.encoder.finish()?;
        current.sizes[0] += out.len() as u64;
        let sizes = [
            current.crc.sum(),
            u32::try_from(current.sizes[0]).map_err(too_large)?,
            u32::try_from(current.sizes[1]).map_err(too_large)?,
        ];
        put32(&mut out, &[0x0807_4b50]);
        put32(&mut out, &sizes);

        let name = current.name;
        put32(&mut self.directory, &[0x0201_4b50]);
        put16(
            &mut self.directory,
            &[
                MADE_BY_UNIX,
                VERSION,
                flags(&name),
                DEFLATED,
                self.time[0],
                self.time[1],
            ],
        );
        put32(&mut self.directory, &sizes);
        let length = u16::try_from(name.len()).map_err(too_large)?;
        // 附加字段长度、注释长度、分卷号与内部属性都为 0。
        put16(&mut self.directory, &[length, 0, 0, 0, 0]);
        put32(&mut self.directory, &[MODE, current.offset]);
        self.directory.extend(name.as_bytes());
        self.count = self.count.checked_add(1).ok_or_else(|| too_large(()))?;
        Ok(out)
    }

    fn end(&mut self) -> io::Result<Vec<u8>> {
        self.finished = true;
        let start = u32::try_from(self.written).map_err(too_large)?;
        let mut out = std::mem::take(&mut self.directory);
        let size = u32::try_from(out.len()).map_err(too_large)?;
        put32(&mut out, &[0x0605_4b50]);
        put16(&mut out, &[0, 0, self.count, self.count]);
        put32(&mut out, &[size, start]);
        put16(&mut out, &[0]);
        Ok(out)
    }

    fn step(&mut self) -> io::Result<Vec<u8>> {
        let out = if let Some(current) = self.current.take() {
            self.compress(current)?
        } else if let Some((name, content)) = self.entries.next() {
            self.begin(name, content)?
        } else {
            self.end()?
        };
        self.written += out.len() as u64;
        Ok(out)
    }
}

impl<R: Read> Iterator for Archive<R> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let out = self.step();
        self.finished |= out.is_err();
        Some(out)
    }
}

/// 把若干小文件压缩成一个归档，全部内容在内存里。
///
/// # Errors
///
/// 归档超过 4 GiB、条目超过 65535 个或文件名过长。
pub(crate) fn archive<'a>(
    entries: impl IntoIterator<Item = (String, &'a [u8])>,
    modified: DateTime,
) -> io::Result<Vec<u8>> {
    let parts: Vec<Vec<u8>> =
        Archive::new(entries.into_iter().collect(), modified).collect::<io::Result<_>>()?;
    Ok(parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无穷无尽的内容也只按块读取。
    #[test]
    fn content_is_read_block_by_block() {
        let modified = jiff::civil::date(2026, 12, 22).at(1, 2, 4, 0);
        let mut archive = Archive::new(vec![("a".to_owned(), io::repeat(7))], modified);
        let header = archive.next().unwrap().unwrap();
        assert_eq!(header.len(), 31);
        for _ in 0..8 {
            assert!(archive.next().unwrap().unwrap().len() < 4096);
        }
        assert_eq!(archive.current.as_ref().unwrap().sizes[1], BLOCK_BYTES * 8);
    }

    #[test]
    fn failure_ends_the_archive() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("坏"))
            }
        }
        let modified = jiff::civil::date(1970, 1, 1).at(0, 0, 0, 0);
        let mut archive = Archive::new(vec![("a".to_owned(), Broken)], modified);
        assert!(archive.next().unwrap().is_ok());
        assert!(archive.next().unwrap().is_err());
        assert!(archive.next().is_none());
    }
}
