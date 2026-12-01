//! Whether a module is checkpointable
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Checkpointable modules*), decided once, at load, from its code.
//!
//! A checkpoint holds a Block's linear memory and its mutable globals,
//! read through exports; a restore instantiates the module again. So a
//! module is checkpointable when:
//!
//! - it has one memory, exported as `memory`;
//! - every mutable global is exported (a host reads only exported ones);
//! - no instruction changes a table, and it neither exports nor imports
//!   one (table contents are not captured);
//! - it has no `data.drop` (dropped-segment state cannot be read);
//! - its start function, if any, calls no import (a restore instantiates
//!   the module, so the start function runs again).

use std::collections::{BTreeSet, VecDeque};

use wasmparser::{ExternalKind, Operator, Parser, Payload, TypeRef};

/// `Ok` when checkpointable; otherwise why not, as the spec's reasons read.
pub(crate) fn decide(bytes: &[u8]) -> Result<(), String> {
    let binary = wat::parse_bytes(bytes).map_err(|e| format!("its code does not parse: {e}"))?;
    analyse(&binary).map_err(|e| e.0)
}

/// Why a module is not checkpointable.
struct Refused(String);

impl From<wasmparser::BinaryReaderError> for Refused {
    fn from(error: wasmparser::BinaryReaderError) -> Self {
        Refused(format!("its code does not parse: {error}"))
    }
}

fn refuse<T>(reason: impl Into<String>) -> Result<T, Refused> {
    Err(Refused(reason.into()))
}

fn analyse(binary: &[u8]) -> Result<(), Refused> {
    let mut imported_funcs = 0u32;
    let mut imported_globals = 0u32;
    let mut memories = 0u32;
    // Defined mutable globals, by index in the global index space.
    let mut mutable: BTreeSet<u32> = BTreeSet::new();
    let mut exported_globals: BTreeSet<u32> = BTreeSet::new();
    let mut memory_exported = false;
    let mut start = None;
    // Each defined function's direct callees, and whether it calls
    // indirectly, by index in the function index space.
    let mut calls: Vec<(BTreeSet<u32>, bool)> = Vec::new();
    for payload in Parser::new(0).parse_all(binary) {
        match payload? {
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    let import = import?;
                    match import.ty {
                        TypeRef::Func(_) | TypeRef::FuncExact(_) => imported_funcs += 1,
                        TypeRef::Table(_) => {
                            return refuse(format!(
                                "it imports a table ({}.{}), whose contents are not captured",
                                import.module, import.name
                            ))
                        }
                        TypeRef::Memory(_) => {
                            return refuse(format!(
                                "it imports its memory ({}.{}) rather than defining one",
                                import.module, import.name
                            ))
                        }
                        TypeRef::Global(global) => {
                            if global.mutable {
                                return refuse(format!(
                                    "it imports the mutable global {}.{}, which is not captured",
                                    import.module, import.name
                                ));
                            }
                            imported_globals += 1;
                        }
                        TypeRef::Tag(_) => {}
                    }
                }
            }
            Payload::MemorySection(section) => memories += section.count(),
            Payload::GlobalSection(section) => {
                for (i, global) in section.into_iter().enumerate() {
                    let ty = global?.ty;
                    if ty.mutable && matches!(ty.content_type, wasmparser::ValType::Ref(_)) {
                        return refuse(format!(
                            "its mutable global {} holds a reference, which a checkpoint \
                             cannot capture",
                            imported_globals + i as u32
                        ));
                    }
                    if ty.mutable {
                        mutable.insert(imported_globals + i as u32);
                    }
                }
            }
            Payload::ExportSection(section) => {
                for export in section {
                    let export = export?;
                    match export.kind {
                        ExternalKind::Global => {
                            exported_globals.insert(export.index);
                        }
                        ExternalKind::Memory if export.name == "memory" && export.index == 0 => {
                            memory_exported = true;
                        }
                        ExternalKind::Table => {
                            return refuse(format!(
                                "it exports a table ('{}'), whose contents are not captured",
                                export.name
                            ))
                        }
                        _ => {}
                    }
                }
            }
            Payload::StartSection { func, .. } => start = Some(func),
            Payload::CodeSectionEntry(body) => {
                let mut callees = BTreeSet::new();
                let mut indirect = false;
                for op in body.get_operators_reader()? {
                    match op? {
                        Operator::TableSet { .. }
                        | Operator::TableGrow { .. }
                        | Operator::TableFill { .. }
                        | Operator::TableCopy { .. }
                        | Operator::TableInit { .. }
                        | Operator::ElemDrop { .. } => {
                            return refuse(
                                "it has an instruction that changes a table (table.set, \
                                 table.grow, table.fill, table.copy, table.init or elem.drop)",
                            )
                        }
                        Operator::DataDrop { .. } => {
                            return refuse(
                                "it has a data.drop, whose dropped-segment state cannot be read",
                            )
                        }
                        Operator::Call { function_index }
                        | Operator::ReturnCall { function_index } => {
                            callees.insert(function_index);
                        }
                        Operator::CallIndirect { .. }
                        | Operator::ReturnCallIndirect { .. }
                        | Operator::CallRef { .. }
                        | Operator::ReturnCallRef { .. } => indirect = true,
                        _ => {}
                    }
                }
                calls.push((callees, indirect));
            }
            _ => {}
        }
    }
    if memories != 1 || !memory_exported {
        return refuse("it does not have exactly one memory, exported as `memory`");
    }
    if let Some(global) = mutable.difference(&exported_globals).next() {
        return refuse(format!(
            "its mutable global {global} is not exported, and a host reads only exported \
             globals (a Rust guest adds -C link-arg=--export=__stack_pointer)"
        ));
    }
    if let Some(start) = start {
        // Every function the start function can reach by direct calls; an
        // indirect call could reach any, so it counts as calling an import.
        let mut seen = BTreeSet::from([start]);
        let mut next = VecDeque::from([start]);
        while let Some(func) = next.pop_front() {
            if func < imported_funcs {
                return refuse(
                    "its start function calls an import, which a restore would call again",
                );
            }
            let Some((callees, indirect)) = calls.get((func - imported_funcs) as usize) else {
                continue;
            };
            if *indirect {
                return refuse(
                    "its start function makes an indirect call, which may reach an import a \
                     restore would call again",
                );
            }
            for callee in callees {
                if seen.insert(*callee) {
                    next.push_back(*callee);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(body: &str) -> String {
        format!(
            r#"(module
              (import "structfs" "read" (func $read (param i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              {body})"#
        )
    }

    #[test]
    fn a_plain_turn_driven_module_is_checkpointable() {
        let wat = module(
            r#"(global (export "turn_stamp") (mut i64) (i64.const 0))
               (global i32 (i32.const 3))
               (table 1 funcref)
               (func $f)
               (elem (i32.const 0) $f)
               (func $start (call $f))
               (start $start)"#,
        );
        assert_eq!(decide(wat.as_bytes()), Ok(()));
    }

    #[test]
    fn each_rule_refuses_with_its_reason() {
        for (body, reason) in [
            (
                r#"(global $g (mut i32) (i32.const 0))"#,
                "mutable global 0 is not exported",
            ),
            (
                r#"(global $r (export "r") (mut funcref) (ref.null func))"#,
                "holds a reference",
            ),
            (
                r#"(table 1 funcref) (func (table.set 0 (i32.const 0) (ref.null func)))"#,
                "changes a table",
            ),
            (r#"(table (export "t") 1 funcref)"#, "exports a table"),
            (r#"(data $d "x") (func (data.drop $d))"#, "data.drop"),
            (
                r#"(func $s (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0)))) (start $s)"#,
                "start function calls an import",
            ),
            (
                r#"(func $i (drop (call $read (i32.const 0) (i32.const 0) (i32.const 0))))
                   (func $s (call $i)) (start $s)"#,
                "start function calls an import",
            ),
        ] {
            let refused = decide(module(body).as_bytes()).unwrap_err();
            assert!(refused.contains(reason), "{body}: {refused}");
        }
        let unexported = r#"(module (memory 1))"#;
        assert!(decide(unexported.as_bytes())
            .unwrap_err()
            .contains("exactly one memory"));
        let imported =
            r#"(module (import "env" "t" (table 1 funcref)) (memory (export "memory") 1))"#;
        assert!(decide(imported.as_bytes())
            .unwrap_err()
            .contains("imports a table"));
    }
}
