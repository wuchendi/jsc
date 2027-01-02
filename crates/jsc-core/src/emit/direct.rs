//! Direct entries (DESIGN.md §4.2): a top-level function called by name takes
//! exactly its own parameters.
//!
//! [`split`] moves the body of each such function behind the boxed functions
//! and leaves a boxed entry in its place, which the function value reaches
//! through the funcref table and which only calls the direct one.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use super::sections::{function_any, program_any};
use super::{ARG_SLOTS, IrFunction, IrNode, IrProgram, IrStmt};
use crate::ir::FnInfo;

/// `program` with its direct functions appended after the boxed ones, and the
/// number of the boxed ones. A direct function's [`IrFunction::params`] is its
/// own parameter count, and a call of one passes exactly that many arguments.
pub(super) fn split(program: &IrProgram) -> (IrProgram, usize) {
    let boxed = program.functions.len();
    let mut program = program.clone();
    let called = called_by_name(&program);
    let mut entries: HashMap<u32, (u32, u32)> = HashMap::new();
    for position in 0..boxed {
        let function = &program.functions[position];
        let index = function_index(position);
        if !called.contains(&index) || needs_boxed_frame(function) {
            continue;
        }
        let entry = function_index(program.functions.len());
        let arity = function.arity;
        let wrapper = IrFunction {
            params: function.params,
            arity,
            locals: function.params,
            body: vec![IrStmt::Return(Some(IrNode::Call {
                func: entry,
                args: (0..arity).map(IrNode::Local).collect(),
            }))],
            machine: None,
            info: function.info.clone(),
        };
        let direct = std::mem::replace(&mut program.functions[position], wrapper);
        program.functions.push(IrFunction {
            params: arity,
            info: FnInfo::default(),
            ..direct
        });
        entries.insert(index, (entry, arity));
    }
    program.rewrite_nodes(&mut |node| {
        if let IrNode::Call { func, args } = node
            && let Some((entry, arity)) = entries.get(func)
            && args.len() <= *arity as usize
        {
            *func = *entry;
            args.resize(*arity as usize, IrNode::Undefined);
        }
    });
    (program, boxed)
}

/// The number of user functions [`super::emit`] writes for `program`, the
/// direct entries included; the runtime helpers follow them.
#[must_use]
pub fn user_function_count(program: &IrProgram) -> usize {
    split(program).0.functions.len()
}

/// The [`IrNode::Call`] index of the function at `position` of
/// [`IrProgram::functions`].
fn function_index(position: usize) -> u32 {
    u32::try_from(position + 1).unwrap_or(u32::MAX)
}

/// The functions some call that fits their parameters names.
fn called_by_name(program: &IrProgram) -> HashSet<u32> {
    let called = RefCell::new(HashSet::new());
    program_any(program, |node| {
        if let IrNode::Call { func, args } = node
            && let Some(callee) = program.functions.get(*func as usize - 1)
            && args.len() <= callee.arity as usize
        {
            called.borrow_mut().insert(*func);
        }
        false
    });
    called.into_inner()
}

/// Whether `function` reads something only a boxed call passes: the receiver,
/// `new.target`, the environment, the argument count, or an argument past the
/// slots.
fn needs_boxed_frame(function: &IrFunction) -> bool {
    function.arity > ARG_SLOTS
        || function.machine.is_some()
        || function_any(function, |node| {
            matches!(
                node,
                IrNode::ThisGlobal
                    | IrNode::NewTargetGlobal
                    | IrNode::IsConstructCall(_)
                    | IrNode::EnvLoad(_)
                    | IrNode::EnvStore { .. }
                    | IrNode::ArgCount(_)
                    | IrNode::SpreadArgsGlobal
            )
        })
}
