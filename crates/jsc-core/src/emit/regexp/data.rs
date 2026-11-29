//! The `RegExp` tables as passive data segments (design/regexp.md §3.8).
//!
//! Each table is one passive segment with a loader that, on first use,
//! copies it into a `TYPE_RAW` block, stores the block in a collector-root
//! global and `data.drop`s the segment. The data section is written after
//! the shake, so the segment of a shaken loader is empty; the segment count
//! never changes. X1 has one segment (`0`, global `$__rx_fold`): `FOLD`,
//! then the parser's `ID_START` and `ID_CONTINUE` ranges, loaded together.

use wasm_encoder::{Function, Instruction};

use super::super::regexp_data::{FOLD, ID_CONTINUE, ID_START};
use super::super::{Helpers, LeafSet, RAW_I32, RX_FOLD_GLOBAL, helper_builder};
use super::{Asm, alloc_raw};

/// The data-segment index of `FOLD`: the passive segments come first.
pub(super) const FOLD_SEGMENT: u32 = 0;

/// Bytes of a fold run `(start: u24, len: u8, delta: i32, stride: u8)`.
pub(super) const FOLD_RECORD: i32 = 9;

/// Bytes of an identifier range `(start: u24, end: u24)`.
const RANGE_RECORD: i32 = 6;

/// The number of fold runs.
pub(super) fn fold_runs() -> i32 {
    i32::try_from(FOLD.len()).unwrap_or(0) / FOLD_RECORD
}

/// The offset of `ID_START` in the loaded block's data, and its range count.
pub(super) fn id_start() -> (i32, i32) {
    let offset = i32::try_from(FOLD.len()).unwrap_or(0);
    (
        offset,
        i32::try_from(ID_START.len()).unwrap_or(0) / RANGE_RECORD,
    )
}

/// The offset of `ID_CONTINUE` in the loaded block's data, and its range
/// count.
pub(super) fn id_continue() -> (i32, i32) {
    let offset = i32::try_from(FOLD.len() + ID_START.len()).unwrap_or(0);
    (
        offset,
        i32::try_from(ID_CONTINUE.len()).unwrap_or(0) / RANGE_RECORD,
    )
}

/// The tables of segment `0`, in load order.
const TABLES: [&[u8]; 3] = [FOLD, ID_START, ID_CONTINUE];

/// The bytes of segment `0`: the tables when their loader is kept.
pub(super) fn fold_segment(kept: bool) -> Vec<u8> {
    if kept { TABLES.concat() } else { Vec::new() }
}

/// `__rx_load_fold() -> base | 0`: the `FOLD` block, loaded into
/// `$__rx_fold` on first use; `0` (out of memory) leaves the `RangeError`
/// pending.
pub(super) fn emit_load_fold(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut a = Asm::new(helper_builder(leaves, &[], &[RAW_I32]));
    let block = 0;
    let size = i32::try_from(TABLES.iter().map(|table| table.len()).sum::<usize>()).unwrap_or(0);
    wasm!(a;
        GlobalGet(RX_FOLD_GLOBAL), If(wasm_encoder::BlockType::Empty),
        GlobalGet(RX_FOLD_GLOBAL), Return,
        End,
        Block(wasm_encoder::BlockType::Empty),
    );
    let oom = a.label();
    alloc_raw(&mut a, helpers, block, |a| wasm!(a; I32Const(size)), oom);
    wasm!(a;
        LocalGet(block), I32Const(super::RAW_DATA), I32Add, I32Const(0), I32Const(size),
        MemoryInit { mem: 0, data_index: FOLD_SEGMENT },
        DataDrop(FOLD_SEGMENT),
        LocalGet(block), GlobalSet(RX_FOLD_GLOBAL),
        LocalGet(block), Return,
        End,
        I32Const(0),
        End,
    );
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// design §5.8 Q11: every regexp table together stays within 112 KiB.
    #[test]
    fn regexp_tables_within_budget() {
        assert!(
            FOLD.len() <= 112 * 1024,
            "tables total {} bytes",
            FOLD.len()
        );
        assert_eq!(FOLD.len() % 9, 0, "whole fold runs");
        assert!(fold_runs() > 100, "the fold table has its runs");
    }
}
