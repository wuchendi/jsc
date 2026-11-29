//! The `RegExp` tables (design/regexp.md §5.6), written to
//! `crates/jsc-core/src/emit/regexp_data.rs`.
//!
//! `FOLD` is simple case folding (statuses `C` and `S`) from the vendored
//! `data/CaseFolding.txt`, checked against the file over all code points
//! before it is written.

use std::collections::HashMap;

use crate::Table;
use crate::case::u24;

/// The vendored Unicode Character Database file the fold table comes from.
const CASE_FOLDING: &str = include_str!("../data/CaseFolding.txt");

/// The Unicode version of [`CASE_FOLDING`], checked against its first line.
pub(crate) const UNICODE_VERSION: &str = "17.0.0";

/// `(start: u24, len: u8, delta: i32, stride: u8)`.
const RUN_SIZE: usize = 9;

/// The highest code point.
const MAX_CP: u32 = 0x10_FFFF;

/// A maximal run of `len` folded code points `stride` apart sharing `delta`.
struct Run {
    start: u32,
    len: u32,
    delta: i64,
    stride: u32,
}

impl Run {
    /// Absorb the folded code point `cp`, if it continues this run.
    fn extend(&mut self, cp: u32, delta: i64) -> bool {
        let gap = cp - (self.start + (self.len - 1) * self.stride);
        let fits = delta == self.delta
            && self.len < u32::from(u8::MAX)
            && (gap == self.stride || (self.len == 1 && gap <= 2));
        if fits {
            self.stride = gap;
            self.len += 1;
        }
        fits
    }

    /// The image of `cp` when this run folds it.
    fn map(&self, cp: u32) -> Option<u32> {
        let offset = cp.checked_sub(self.start)?;
        let mapped = offset <= (self.len - 1) * self.stride && offset % self.stride == 0;
        mapped.then(|| u32::try_from(i64::from(cp) + self.delta).unwrap_or(0))
    }
}

/// The simple case folding of [`CASE_FOLDING`]: `cp -> folded` for every
/// `C` and `S` line.
fn simple_folding() -> Result<HashMap<u32, u32>, String> {
    let first = CASE_FOLDING.lines().next().unwrap_or_default();
    if first != format!("# CaseFolding-{UNICODE_VERSION}.txt") {
        return Err(format!("CaseFolding.txt is not {UNICODE_VERSION}: {first}"));
    }
    let hex =
        |field: &str| u32::from_str_radix(field.trim(), 16).map_err(|e| format!("{field:?}: {e}"));
    let mut folding = HashMap::new();
    for line in CASE_FOLDING.lines() {
        let data = line.split('#').next().unwrap_or_default();
        if data.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = data.split(';').collect();
        let [code, status, mapping, ..] = fields.as_slice() else {
            return Err(format!("malformed line {line:?}"));
        };
        if matches!(status.trim(), "C" | "S") {
            let (cp, target) = (hex(code)?, hex(mapping)?);
            if cp > MAX_CP || target > MAX_CP || folding.insert(cp, target).is_some() {
                return Err(format!("bad simple folding {line:?}"));
            }
        }
    }
    Ok(folding)
}

/// The folding as runs, in code point order.
fn runs(folding: &HashMap<u32, u32>) -> Vec<Run> {
    let mut sources: Vec<u32> = folding.keys().copied().collect();
    sources.sort_unstable();
    let mut runs: Vec<Run> = Vec::new();
    for cp in sources {
        let delta = i64::from(folding[&cp]) - i64::from(cp);
        if !runs.last_mut().is_some_and(|run| run.extend(cp, delta)) {
            runs.push(Run {
                start: cp,
                len: 1,
                delta,
                stride: 1,
            });
        }
    }
    runs
}

/// The runs reconstructed must equal the file on every code point.
fn verify(folding: &HashMap<u32, u32>, runs: &[Run]) -> Result<(), String> {
    for cp in 0..=MAX_CP {
        let at = runs.partition_point(|run| run.start <= cp);
        let table = at
            .checked_sub(1)
            .and_then(|last| runs[last].map(cp))
            .unwrap_or(cp);
        let file = folding.get(&cp).copied().unwrap_or(cp);
        if table != file {
            return Err(format!("U+{cp:04X}: table {table:#x}, file {file:#x}"));
        }
    }
    Ok(())
}

fn encode(runs: &[Run]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(runs.len() * RUN_SIZE);
    for run in runs {
        let delta = i32::try_from(run.delta).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(&u24(run.start));
        bytes.push(u8::try_from(run.len).map_err(|e| e.to_string())?);
        bytes.extend_from_slice(&delta.to_le_bytes());
        bytes.push(u8::try_from(run.stride).map_err(|e| e.to_string())?);
    }
    Ok(bytes)
}

/// The `RegExp` tables.
pub(crate) fn tables() -> Result<Vec<Table>, String> {
    let folding = simple_folding()?;
    let runs = runs(&folding);
    verify(&folding, &runs)?;
    Ok(vec![Table {
        name: "FOLD",
        doc: "Simple case folding runs `(start: u24, len: u8, delta: i32, stride: u8)`.",
        bytes: encode(&runs)?,
    }])
}
