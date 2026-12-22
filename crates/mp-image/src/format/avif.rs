//! AVIF（Pillow 用 libavif）：检查品牌、`meta` 盒、主图像的尺寸与数据范围。

use super::{Reader, be16, be32, index};

struct Atom<'a> {
    kind: [u8; 4],
    data: &'a [u8],
}

/// 读一个 ISO BMFF 盒；长度超出时为 `None`。
fn atom<'a>(reader: &mut Reader<'a>) -> Option<Atom<'a>> {
    let size = u32::from_be_bytes(reader.array()?);
    let kind = reader.array()?;
    let data = match size {
        // 一直到末尾。
        0 => reader.take_up_to(usize::MAX),
        1 => {
            let size = u64::from_be_bytes(reader.array()?);
            reader.take(usize::try_from(size).ok()?.checked_sub(16)?)?
        }
        size => reader.take(index(size).checked_sub(8)?)?,
    };
    Some(Atom { kind, data })
}

/// 依次读出全部子盒。
fn atoms(data: &[u8]) -> Option<Vec<Atom<'_>>> {
    let mut reader = Reader::new(data);
    let mut out = Vec::new();
    while reader.pos < data.len() {
        out.push(atom(&mut reader)?);
    }
    Some(out)
}

fn find<'a>(atoms: &[Atom<'a>], kind: [u8; 4]) -> Option<&'a [u8]> {
    atoms.iter().find(|a| a.kind == kind).map(|a| a.data)
}

/// 按字节宽度读大端整数。
fn uint(reader: &mut Reader<'_>, width: u8) -> Option<u64> {
    reader
        .take(usize::from(width))
        .map(|b| b.iter().fold(0, |value, b| (value << 8) | u64::from(*b)))
}

/// `iloc`：主图像的数据必须全部在文件内。
fn located(data: &[u8], item: u32, content: &[u8], idat: &[u8]) -> Option<()> {
    let version = *data.first()?;
    let mut reader = Reader::new(data.get(4..)?);
    let sizes: [u8; 2] = reader.array()?;
    let (offset_size, length_size) = (sizes[0] >> 4, sizes[0] & 15);
    let (base_size, index_size) = (sizes[1] >> 4, if version == 0 { 0 } else { sizes[1] & 15 });
    let id_width = if version < 2 { 2 } else { 4 };
    for _ in 0..uint(&mut reader, id_width)? {
        let id = uint(&mut reader, id_width)?;
        let method = if version == 0 {
            0
        } else {
            uint(&mut reader, 2)? & 15
        };
        reader.take(2)?;
        let base = uint(&mut reader, base_size)?;
        let extents = uint(&mut reader, 2)?;
        let source = if method == 0 { content } else { idat };
        for _ in 0..extents {
            uint(&mut reader, index_size)?;
            let offset = base.checked_add(uint(&mut reader, offset_size)?)?;
            let length = uint(&mut reader, length_size)?;
            let end = offset.checked_add(length)?;
            if id == u64::from(item) && end > source.len() as u64 {
                return None;
            }
        }
        if id == u64::from(item) {
            return (extents > 0).then_some(());
        }
    }
    None
}

/// `ipma`：主图像关联的属性序号（从 1 开始）。
fn associations(data: &[u8], item: u32) -> Option<Vec<usize>> {
    let (version, wide) = (*data.first()?, data.get(3)? & 1 == 1);
    let mut reader = Reader::new(data.get(4..)?);
    for _ in 0..u32::from_be_bytes(reader.array()?) {
        let id = uint(&mut reader, if version == 0 { 2 } else { 4 })?;
        let count = reader.byte()?;
        let mut found = Vec::new();
        for _ in 0..count {
            let value = if wide {
                u16::from_be_bytes(reader.array()?) & 0x7fff
            } else {
                u16::from(reader.byte()? & 0x7f)
            };
            found.push(usize::from(value));
        }
        if id == u64::from(item) {
            return Some(found);
        }
    }
    None
}

pub(super) fn check(content: &[u8]) -> Option<(u32, u32)> {
    // 顶层只取完整的盒，末尾的多余数据忽略。
    let mut reader = Reader::new(content);
    let boxes: Vec<Atom<'_>> = std::iter::from_fn(|| atom(&mut reader)).collect();
    let brands = boxes.first().filter(|b| &b.kind == b"ftyp")?.data;
    let container = matches!(brands.get(..4)?, b"avif" | b"avis" | b"mif1" | b"msf1");
    // 主品牌、四字节版本，其后都是兼容品牌。
    let avif = brands
        .chunks_exact(4)
        .enumerate()
        .any(|(i, brand)| i != 1 && matches!(brand, b"avif" | b"avis"));
    let meta = find(&boxes, *b"meta").filter(|m| container && avif && m.first() == Some(&0))?;
    let meta = atoms(meta.get(4..)?)?;
    let handler = find(&meta, *b"hdlr")?;
    if handler.first() != Some(&0) || handler.get(4..12)? != b"\0\0\0\0pict" {
        return None;
    }
    let primary = find(&meta, *b"pitm")?;
    let item = if *primary.first()? == 0 {
        u32::from(be16(primary, 4)?)
    } else {
        be32(primary, 4)?
    };
    let idat = find(&meta, *b"idat").unwrap_or_default();
    located(find(&meta, *b"iloc")?, item, content, idat)?;
    find(&meta, *b"iinf")?;
    let properties = atoms(find(&meta, *b"iprp")?)?;
    let values = atoms(find(&properties, *b"ipco")?)?;
    associations(find(&properties, *b"ipma")?, item)?
        .into_iter()
        .filter_map(|i| values.get(i.checked_sub(1)?))
        .find(|p| &p.kind == b"ispe")
        .and_then(|p| Some((be32(p.data, 4)?, be32(p.data, 8)?)))
}
