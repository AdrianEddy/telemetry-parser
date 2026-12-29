// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright © 2026 Adrian <adrian.eddy at gmail>

// Lens breathing tables, stored as the "Lens profile" item of the MP4 `meta` box: an 'LPIF' KLV local set
// with one profile per lens. Every array starts with a key element and the rest is XOR-masked with it.
// Sony's reader byte-swaps the values twice and keeps them that way, the RTMD focus positions refer to that form.

use std::io::*;
use crate::segment_table::find_box;
use crate::util::read_data;

const UL: [u8; 16] = [0x06, 0x0e, 0x2b, 0x34, 0x02, 0x53, 0x01, 0x01, 0x0e, 0x06, 0x0c, 0x02, 0x01, 0x02, 0x02, 0x41];
const MASK: [u32; 16] = [
    0xabababab, 0xbcbcbcbc, 0xcdcdcdcd, 0xdededede, 0xeaeaeaea, 0xacacacac, 0xbdbdbdbd, 0xcececece,
    0xdadadada, 0xebebebeb, 0xadadadad, 0xbebebebe, 0xcacacaca, 0xdbdbdbdb, 0xecececec, 0xaeaeaeae,
];

pub fn read<T: Read + Seek>(stream: &mut T, size: u64) -> Option<serde_json::Value> {
    parse(&read_item(stream, size)?)
}

/// The 'LPIF' item of the file's `meta` box, whose `iloc` box says where in its `idat` box each item is. It isn't always
/// the first one: a clip recorded with an embedded LUT has that ('ELUT', the "Look Control data" item) before it. Nor is
/// the `meta` box always at the end of the file, where the camera writes it: a remuxed clip can have it before `mdat`
fn read_item<T: Read + Seek>(stream: &mut T, size: u64) -> Option<Vec<u8>> {
    let (meta, meta_len) = find_box(stream, 0, size, b"meta", true).ok()??;
    let (start, end) = (meta + 4, meta + meta_len); // After its version and flags
    let (idat, idat_len) = find_box(stream, start, end, b"idat", false).ok()??;
    let (iloc, iloc_len) = find_box(stream, start, end, b"iloc", false).ok()??;
    stream.seek(SeekFrom::Start(iloc)).ok()?;
    let iloc = read_data(stream, iloc_len).ok()?;
    for (offset, len) in idat_extents(&iloc) {
        if len < 8 || offset.checked_add(len).is_none_or(|end| end > idat_len) { continue; }
        // Each item starts with its size and its type
        let mut head = [0u8; 8];
        stream.seek(SeekFrom::Start(idat + offset)).ok()?;
        stream.read_exact(&mut head).ok()?;
        if &head[4..] == b"LPIF" {
            stream.seek(SeekFrom::Start(idat + offset)).ok()?;
            return read_data(stream, len).ok();
        }
    }
    None
}

/// The extents of an `iloc` box (ISO/IEC 14496-12 §8.11.3) that are in the `idat` box (construction method 1), as their
/// offset in it and length: those before the end of a table cut short
fn idat_extents(iloc: &[u8]) -> Vec<(u64, u64)> {
    let mut extents = Vec::new();
    let mut d = iloc;
    let mut next = |bytes: u8| -> Option<u64> {
        let (value, rest) = d.split_at_checked(bytes as usize)?;
        d = rest;
        Some(value.iter().fold(0, |acc, &x| acc << 8 | x as u64))
    };
    crate::try_block!({
        let version = next(1)?;
        next(3)?; // Flags
        let (sizes, base_sizes) = (next(1)? as u8, next(1)? as u8);
        let (offset_size, len_size, base_size) = (sizes >> 4, sizes & 15, base_sizes >> 4);
        let index_size = if version > 0 { base_sizes & 15 } else { 0 };
        let id_size = if version < 2 { 2 } else { 4 };
        // A length of no bytes would be an item's that is all of `idat`, and the extents of a damaged table would cost nothing
        if len_size == 0 || offset_size.max(len_size).max(base_size).max(index_size) > 8 { return None; }
        for _ in 0..next(id_size)? {
            next(id_size)?; // The item's ID
            let method = if version > 0 { next(2)? & 15 } else { 0 };
            next(2)?; // Data reference
            let base = next(base_size)?;
            for _ in 0..next(2)? {
                next(index_size)?;
                let (offset, len) = (next(offset_size)?, next(len_size)?);
                if method == 1 {
                    extents.push((base.checked_add(offset)?, len));
                }
            }
        }
    });
    extents
}

fn u16_at(d: &[u8], p: usize) -> Option<u16> { Some(u16::from_be_bytes(d.get(p..p + 2)?.try_into().ok()?)) }
fn u32_at(d: &[u8], p: usize) -> Option<u32> { Some(u32::from_be_bytes(d.get(p..p + 4)?.try_into().ok()?)) }

fn parse(d: &[u8]) -> Option<serde_json::Value> {
    let d = d.get(..u32_at(d, 0)? as usize)?;
    if d.get(12..28)? != UL { return None; }
    let (mut p, len) = match d.get(28)? {
        b if b & 0x80 == 0 => (29, *b as usize),
        b => {
            let n = (b & 0x7f) as usize;
            (29 + n, d.get(29..29 + n)?.iter().fold(0usize, |acc, &x| acc << 8 | x as usize))
        }
    };
    let end = (p + len).min(d.len());
    let mut lenses = Vec::new();
    while p + 4 <= end {
        let (tag, len) = (u16_at(d, p)?, u16_at(d, p + 2)? as usize);
        let item = d.get(p + 4..p + 4 + len)?;
        p += 4 + len;
        if (0xff01..=0xff07).contains(&tag) {
            lenses.push(parse_lens(item)?);
        }
    }
    if lenses.is_empty() { None } else { Some(serde_json::Value::Array(lenses)) }
}

fn parse_lens(v: &[u8]) -> Option<serde_json::Value> {
    let (mut lens_id, mut zoom_positions, mut entries) = (0u16, 0u16, 0u16);
    let (mut focus_scale, mut focus_curve, mut magnification) = (Vec::new(), Vec::new(), Vec::new());
    let mut q = 0;
    while q + 4 <= v.len() {
        let (tag, len) = (u16_at(v, q)?, u16_at(v, q + 2)? as usize);
        let item = v.get(q + 4..q + 4 + len)?;
        q += 4 + len;
        match tag {
            0 => lens_id        = u16_at(item, 0)?,
            1 => zoom_positions = u16_at(item, 0)?,
            2 => entries        = u16_at(item, 0)?,
            3 => focus_scale    = unmask32(&array(item, 4)?.map(|x| u32::from_be_bytes(x.try_into().unwrap())).collect::<Vec<_>>()),
            4 => focus_curve    = unmask16(&array(item, 2)?.map(|x| u16::from_be_bytes(x.try_into().unwrap())).collect::<Vec<_>>()),
            5 => magnification  = unmask16(&array(item, 2)?.map(|x| u16::from_be_bytes(x.try_into().unwrap())).collect::<Vec<_>>()),
            _ => { }
        }
    }
    Some(serde_json::json!({
        "lens_id": lens_id,
        "zoom_positions": zoom_positions,
        "entries": entries,
        "focus_scale": focus_scale,
        "focus_curve": focus_curve,
        "magnification": magnification
    }))
}

// base_Array: count, element bits, then the elements
fn array(item: &[u8], elem_size: usize) -> Option<std::slice::ChunksExact<'_, u8>> {
    let count = u32_at(item, 0)? as usize;
    Some(item.get(8..8 + count * elem_size)?.chunks_exact(elem_size))
}

fn unmask16(raw: &[u16]) -> Vec<u16> {
    let Some(key) = raw.first().map(|x| x.swap_bytes()) else { return Vec::new() };
    raw[1..].iter().enumerate().map(|(j, e)| (MASK[((key >> ((j & 3) * 4)) & 15) as usize] as u16 & !key) ^ e.swap_bytes()).collect()
}

fn unmask32(raw: &[u32]) -> Vec<u32> {
    let Some(key) = raw.first().map(|x| x.swap_bytes()) else { return Vec::new() };
    raw[1..].iter().enumerate().map(|(j, e)| (MASK[((key >> ((j & 7) * 4)) & 15) as usize] & !key) ^ e.swap_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(typ: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        [&(body.len() as u32 + 8).to_be_bytes()[..], typ, &body].concat()
    }

    /// A lens profile item of one lens, of which it has the ID and one magnification (the key, then the value masked with it)
    fn lpif(lens_id: u16) -> Vec<u8> {
        let item = |tag: u16, data: &[u8]| [&tag.to_be_bytes()[..], &(data.len() as u16).to_be_bytes(), data].concat();
        let lens = item(0xff01, &[item(0, &lens_id.to_be_bytes()), item(5, &[0, 0, 0, 2, 0, 0, 0, 16, 0, 0, 0xab, 0xbb])].concat());
        atom(b"LPIF", &[&[0; 4], &UL, &[lens.len() as u8], &lens])
    }

    /// Where Sony's cameras write it: a `meta` box of the file with the items in `idat`, and their places in `iloc`
    fn meta(items: &[Vec<u8>]) -> Vec<u8> {
        let mut iloc = [&[1, 0, 0, 0, 0x44, 0][..], &(items.len() as u16).to_be_bytes()].concat();
        let mut offset = 0;
        for (i, item) in items.iter().enumerate() {
            iloc.extend([&(i as u16 + 1).to_be_bytes()[..], &[0, 1, 0, 0, 0, 1], &(offset as u32).to_be_bytes(), &(item.len() as u32).to_be_bytes()].concat());
            offset += item.len();
        }
        atom(b"meta", &[&[0; 4], &atom(b"hdlr", &[&[0; 8], b"nrtm"]), &atom(b"iloc", &[&iloc]), &atom(b"idat", &[&items.concat()]), &atom(b"xml ", &[&[0; 4]])])
    }

    fn lens_of(boxes: &[Vec<u8>]) -> Option<(u64, serde_json::Value)> {
        let file = [atom(b"ftyp", &[b"XAVC"]), boxes.concat()].concat();
        let profile = read(&mut Cursor::new(&file), file.len() as u64)?;
        Some((profile[0]["lens_id"].as_u64()?, profile[0]["magnification"].clone()))
    }

    #[test]
    fn the_profile_is_found_wherever_the_file_has_it() {
        let (lut, mdat) = (atom(b"ELUT", &[&[7; 3 << 20]]), atom(b"mdat", &[&[0; 3 << 20]]));
        let expected = Some((0x8025, serde_json::json!([0x1000])));
        assert_eq!(lens_of(&[mdat.clone(), meta(&[lpif(0x8025)])]), expected, "the only item");
        assert_eq!(lens_of(&[mdat.clone(), meta(&[lut.clone(), lpif(0x8025)])]), expected, "after an embedded LUT");
        assert_eq!(lens_of(&[mdat.clone(), meta(&[lpif(0x8025), lut.clone()])]), expected, "before an embedded LUT");
        assert_eq!(lens_of(&[meta(&[lpif(0x8025)]), mdat.clone()]), expected, "`meta` before `mdat`");
        assert_eq!(lens_of(&[mdat, meta(&[lut])]), None, "no lens profile");
    }

    #[test]
    fn a_damaged_item_table_has_no_profile() {
        let good = meta(&[lpif(0x8025)]);
        assert!(lens_of(&[good.clone()]).is_some());
        let iloc = memchr::memmem::find(&good, b"iloc").unwrap() + 4;
        // An item outside of `idat` (its construction method), and an offset and a length past the end of it
        for (at, value) in [(11, 0), (16, 0xff), (20, 0xff)] {
            let mut bad = good.clone();
            bad[iloc + at] = value;
            assert_eq!(lens_of(&[bad]), None, "byte {at}");
        }
        assert!(idat_extents(&[1, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0xff, 0xff]).is_empty());
        // Cut short, a table has the items before its end
        for len in 0..=24 {
            assert_eq!(idat_extents(&good[iloc..iloc + len]).len(), (len == 24) as usize);
        }
    }
}
