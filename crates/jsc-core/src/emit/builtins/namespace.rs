//! `Math` and `console` methods and the constructor statics
//! (`Object.keys/values/entries`, `Array.isArray`, `Date.now`): each wraps
//! the IR node its inline fast path lowers to (design 3.2), applied to the
//! argument slots, so a call through the function value computes exactly
//! what the inline code does. The constructors' bodies are
//! IR fragments too ([`super::ctor`]).

#[allow(clippy::wildcard_imports)]
use super::*;

/// The IR body of a namespace method over the argument slots, or
/// `None` for a builtin of another family.
pub(in crate::emit) fn fragment(builtin: Builtin) -> Option<IrNode> {
    let arg = |i: u32| {
        if i < ARG_SLOTS {
            IrNode::Local(i)
        } else {
            past_slots(i)
        }
    };
    Some(match builtin {
        Builtin::Math(op @ (MathOp::Min | MathOp::Max | MathOp::Hypot)) => variadic(
            IrNode::MathSpread {
                op,
                args: Box::new(IrNode::SpreadArgsGlobal),
            },
            |args| IrNode::MathCall { op, args },
        ),
        Builtin::Math(op @ (MathOp::Pow | MathOp::Atan2 | MathOp::Imul)) => IrNode::MathCall {
            op,
            args: vec![arg(0), arg(1)],
        },
        Builtin::Math(op @ MathOp::Random) => IrNode::MathCall {
            op,
            args: Vec::new(),
        },
        Builtin::Math(op) => IrNode::MathCall {
            op,
            args: vec![arg(0)],
        },
        Builtin::ConsoleLog => variadic(
            IrNode::ConsoleLogSpread {
                args: Box::new(IrNode::SpreadArgsGlobal),
            },
            |args| IrNode::ConsoleLog { args },
        ),
        Builtin::ObjectStatic(op) => IrNode::ObjectBuiltin {
            op,
            arg: Box::new(arg(0)),
        },
        Builtin::IsArray => IrNode::IsArray(Box::new(arg(0))),
        Builtin::DateNow => IrNode::DateNow,
        Builtin::Ctor(ctor) => super::ctor::fragment(ctor),
        _ => return None,
    })
}

/// Argument `i` past the slots: the element of the spread argument
/// array a call with more arguments than slots published, else `undefined`.
fn past_slots(i: u32) -> IrNode {
    IrNode::Ternary {
        cond: Box::new(argc_above(i)),
        then_branch: Box::new(IrNode::Index {
            obj: Box::new(IrNode::SpreadArgsGlobal),
            index: Box::new(IrNode::Num(f64::from(i))),
        }),
        else_branch: Box::new(IrNode::Undefined),
    }
}

/// Whether the decoded argument count exceeds `n`.
fn argc_above(n: u32) -> IrNode {
    IrNode::Binary {
        op: BinOp::Gt,
        lhs: Box::new(IrNode::ArgCount(ARGC_LOCAL)),
        rhs: Box::new(IrNode::Num(f64::from(n))),
    }
}

/// A variadic body: `spread` (over the published spread argument array,
/// which holds every argument) when the call passed more
/// arguments than slots, else [`by_argc`].
fn variadic(spread: IrNode, body: impl Fn(Vec<IrNode>) -> IrNode) -> IrNode {
    IrNode::Ternary {
        cond: Box::new(argc_above(ARG_SLOTS)),
        then_branch: Box::new(spread),
        else_branch: Box::new(by_argc(body)),
    }
}

/// A variadic body: `body` over the first `argc` argument slots,
/// selected by a test chain on the `argc` parameter.
fn by_argc(body: impl Fn(Vec<IrNode>) -> IrNode) -> IrNode {
    let args = |n: u32| (0..n).map(IrNode::Local).collect();
    (1..=ARG_SLOTS).fold(body(args(0)), |fewer, n| IrNode::Ternary {
        cond: Box::new(IrNode::Binary {
            op: BinOp::Ge,
            lhs: Box::new(IrNode::Local(ARGC_LOCAL)),
            rhs: Box::new(IrNode::Num(f64::from(n))),
        }),
        then_branch: Box::new(body(args(n))),
        else_branch: Box::new(fewer),
    })
}
