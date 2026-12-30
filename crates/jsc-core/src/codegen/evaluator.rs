//! The program that evaluates a module graph with a top-level `await`
//! (DESIGN.md §7.11): it calls the module bodies, which are functions then.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::link::{Links, Target};
use crate::frontend::{Dialect, Goal, Program, parse};
use crate::modules::Module;

/// The hidden binding of a module holding its body function, which no source
/// code can name.
pub(super) const BODY_BINDING: &str = "*body*";

/// The evaluator of `modules`, whose last is the entry, and its imports: the
/// body functions. Its completion value is the promise of the evaluation.
/// `awaits` tells which modules have a top-level `await`.
pub(super) fn program(modules: &[Module], awaits: &[bool]) -> anyhow::Result<(Program, Links)> {
    let mut text = String::from("import {");
    let mut imports = HashMap::new();
    for module in 0..modules.len() {
        _ = write!(text, " body{module},");
        let target = Target::Binding {
            module,
            name: BODY_BINDING.to_owned(),
        };
        imports.insert(format!("body{module}"), target);
    }
    text.push_str(" } from 'bodies';\n");
    if modules.len() == 1 {
        text.push_str("body0();");
    } else {
        text.push_str(include_str!("evaluator.js"));
        for (module, awaits) in awaits.iter().enumerate() {
            _ = writeln!(text, "const m{module} = record(body{module}, {awaits});");
        }
        for (module, Module { requests, .. }) in modules.iter().enumerate() {
            for (_, request) in requests {
                _ = writeln!(text, "append(m{module}.requests, m{request});");
            }
        }
        _ = write!(text, "const entry = m{};\nevaluate();", modules.len() - 1);
    }
    let links = Links {
        imports,
        ..Links::default()
    };
    Ok((parse(&text, Dialect::Js, Goal::Module)?, links))
}
