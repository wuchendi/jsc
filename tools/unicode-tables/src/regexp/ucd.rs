//! Reading the vendored Unicode Character Database files and the
//! variable-length codes of the property tables.

use super::UNICODE_VERSION;

/// The Unicode Emoji version of the vendored emoji files, checked against
/// their `# Version:` header line.
pub(crate) const EMOJI_VERSION: &str = "17.0";

/// The highest code point.
pub(super) const MAX_CP: u32 = 0x10_FFFF;

/// Code points in the code space, `0 ..= MAX_CP`.
pub(super) const CODE_SPACE: usize = MAX_CP as usize + 1;

/// `text`, after checking that the UCD file `name` (a file of `data/`) is
/// Unicode [`UNICODE_VERSION`]: its first line is `# <stem>-17.0.0.txt`.
pub(super) fn ucd(name: &str, text: &'static str) -> Result<&'static str, String> {
    let stem = name.trim_end_matches(".txt");
    let first = text.lines().next().unwrap_or_default();
    if first == format!("# {stem}-{UNICODE_VERSION}.txt") {
        Ok(text)
    } else {
        Err(format!(
            "data/{name} must be Unicode {UNICODE_VERSION}, its header is {first:?}"
        ))
    }
}

/// `text`, after checking that the emoji file `name` is Unicode Emoji
/// [`EMOJI_VERSION`]: its first line is `# <name>` and its header has the
/// line `# Version: 17.0`.
pub(super) fn emoji(name: &str, text: &'static str) -> Result<&'static str, String> {
    let mut header = text.lines().take_while(|line| line.starts_with('#'));
    let named = header.next() == Some(format!("# {name}").as_str());
    let version = format!("# Version: {EMOJI_VERSION}");
    if named && header.any(|line| line == version) {
        Ok(text)
    } else {
        Err(format!(
            "data/{name} must be Unicode Emoji {EMOJI_VERSION} (header `# {name}` and `{version}`)"
        ))
    }
}

/// The trimmed `;`-separated fields of every data line of `text` (comments
/// and blank lines dropped).
pub(super) fn records(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines().filter_map(|line| {
        let data = line.split('#').next().unwrap_or_default();
        (!data.trim().is_empty()).then(|| data.split(';').map(str::trim).collect())
    })
}

/// A hexadecimal code point.
pub(super) fn hex(field: &str) -> Result<u32, String> {
    let cp = u32::from_str_radix(field.trim(), 16).map_err(|e| format!("{field:?}: {e}"))?;
    if cp > MAX_CP {
        return Err(format!("{field:?} is past U+10FFFF"));
    }
    Ok(cp)
}

/// The inclusive range `XXXX` or `XXXX..YYYY`.
pub(super) fn range(field: &str) -> Result<(u32, u32), String> {
    let (start, end) = if let Some((start, end)) = field.split_once("..") {
        (hex(start)?, hex(end)?)
    } else {
        let cp = hex(field)?;
        (cp, cp)
    };
    if start > end {
        return Err(format!("empty range {field:?}"));
    }
    Ok((start, end))
}

/// Append `value` as an unsigned LEB128 varint.
pub(super) fn varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7F).unwrap_or(0) | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap_or(0));
}

/// The sorted, disjoint, non-adjacent inclusive ranges of the code points
/// `member` holds.
pub(super) fn ranges_of(member: impl Fn(u32) -> bool) -> Vec<(u32, u32)> {
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for cp in (0..=MAX_CP).filter(|&cp| member(cp)) {
        match spans.last_mut() {
            Some((_, end)) if *end + 1 == cp => *end = cp,
            _ => spans.push((cp, cp)),
        }
    }
    spans
}

/// Append `spans` as an inversion list `(gap: varint, len: varint)…`: `gap`
/// is the distance from the end (exclusive) of the previous range (`0` for
/// the first) to the range's start, `len` its length.
pub(super) fn inversion_list(out: &mut Vec<u8>, spans: &[(u32, u32)]) {
    let mut next = 0;
    for &(start, end) in spans {
        varint(out, start - next);
        varint(out, end - start + 1);
        next = end + 1;
    }
}

/// A cursor over encoded bytes, to decode a table back for verification.
pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    /// Whether every byte was read.
    pub(super) fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    pub(super) fn u8(&mut self) -> Result<u8, String> {
        let byte = *self.bytes.get(self.at).ok_or("table truncated")?;
        self.at += 1;
        Ok(byte)
    }

    pub(super) fn u32(&mut self) -> Result<u32, String> {
        let mut le = [0; 4];
        for byte in &mut le {
            *byte = self.u8()?;
        }
        Ok(u32::from_le_bytes(le))
    }

    pub(super) fn varint(&mut self) -> Result<u32, String> {
        let (mut value, mut shift) = (0u32, 0);
        loop {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7F) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
            shift += 7;
            if shift > 28 {
                return Err("varint too long".into());
            }
        }
    }

    /// An inversion list of [`inversion_list`] filling the rest of the
    /// bytes.
    pub(super) fn inversion_list(&mut self) -> Result<Vec<(u32, u32)>, String> {
        let mut spans = Vec::new();
        let mut next = 0;
        while !self.done() {
            let start = next + self.varint()?;
            let end = start + self.varint()? - 1;
            spans.push((start, end));
            next = end + 1;
        }
        Ok(spans)
    }
}

/// Append `value` as a little-endian `u32`.
pub(super) fn u32_le(out: &mut Vec<u8>, value: usize) -> Result<(), String> {
    let value = u32::try_from(value).map_err(|e| e.to_string())?;
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Tables made of `parts` behind a directory of `parts.len() + 1`
/// little-endian `u32` offsets (relative to the table's start; the last is
/// the table's length), so part `i` is `[offset[i], offset[i + 1])`.
pub(super) fn directory(parts: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut offset = (parts.len() + 1) * 4;
    for part in parts {
        u32_le(&mut out, offset)?;
        offset += part.len();
    }
    u32_le(&mut out, offset)?;
    for part in parts {
        out.extend_from_slice(part);
    }
    Ok(out)
}

/// Part `index` of a [`directory`] table.
pub(super) fn part(table: &[u8], index: usize) -> Result<&[u8], String> {
    let mut reader = Reader::new(table.get(index * 4..).ok_or("bad part index")?);
    let (start, end) = (reader.u32()? as usize, reader.u32()? as usize);
    table.get(start..end).ok_or_else(|| "bad directory".into())
}
