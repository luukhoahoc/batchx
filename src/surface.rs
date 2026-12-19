//! What `batchx mcp` lists. A client re-sends every tool schema on every model turn, so the default
//! surfaces carry only what a routine edit needs, derived from the full schemas in `schema.rs` (a
//! field that no longer exists there cannot linger here). The server still accepts every field of a
//! listed tool; `batchx schema apply|probe` prints the whole request.
//!
//! - `core`: `probe`, `apply`, `undo`. Literal and block edits, no hashline ops, no legacy
//!   `each`/`replace`.
//! - `edit`: `apply` alone, for agents that already have good read and search tools. No `if_match`
//!   (nothing hands one out), so no delete or rename either.
//! - `full`: all five tools with their complete schemas.
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Surface {
    Core,
    Edit,
    Full,
}

impl Surface {
    pub fn tools(self) -> &'static [&'static str] {
        match self {
            Surface::Core => &["probe", "apply", "undo"],
            Surface::Edit => &["apply"],
            Surface::Full => &["probe", "apply", "diff_safe", "undo", "tx_list"],
        }
    }
}

/// Short description of a tool for this surface; `None` keeps the full one.
pub fn tool_description(name: &str, surface: Surface) -> Option<&'static str> {
    match (surface, name) {
        (Surface::Full, _) => None,
        (_, "probe") => Some("Read files and search in one call"),
        (Surface::Core, "apply") => Some(
            "Edit files in one transaction: every op is checked before anything is written, and a miss aborts the batch. A success returns after_tags (next if_match per file). An abort, or a verify failure that reverted the files, returns `retry` (and `at` pointers for an abort): send {resume: retry, patch} to fix only the failed op or check, without resending the edits",
        ),
        (Surface::Edit, "apply") => Some(
            "Edit files in one transaction: every op is checked before anything is written, and a miss aborts the batch",
        ),
        (_, "undo") => Some("Undo a journaled apply (newest by default)"),
        _ => None,
    }
}

/// Narrow one tool's schema to its surface. Call after `root` and combinator handling.
pub fn curate(name: &str, surface: Surface, allow_verify: bool, input: &mut Value) {
    if surface == Surface::Full {
        return;
    }
    match name {
        "apply" => {
            let mut top = vec!["edits", "dry_run", "partial", "resume", "patch"];
            if surface == Surface::Core {
                top.push("journal");
            }
            if allow_verify {
                top.extend(["verify", "on_verify_fail"]);
            }
            let top_descs: &[(&str, &str)] = &[
                ("edits", "Per-file edits, applied together"),
                ("dry_run", "Check everything, write nothing"),
                ("partial", "Write the files that check out, list the rest in skipped"),
                ("resume", "retry id from an aborted or reverted apply"),
                (
                    "patch",
                    "With resume: [{set: pointer, value} | {delete: pointer}] on the stored request; an error's `at` is the pointer",
                ),
                ("journal", "Keep a snapshot for undo"),
                ("verify", "Shell commands to run after writing"),
                (
                    "on_verify_fail",
                    "revert (default) restores every file; keep leaves them",
                ),
            ];
            shape(input, "", &top, top_descs);
            if let Some(root) = input.as_object_mut() {
                root.remove("required");
                root.remove("anyOf");
            }
            let edit: &[&str] = if surface == Surface::Core {
                &["file", "if_match", "ops", "create", "delete", "rename"]
            } else {
                &["file", "ops", "create"]
            };
            shape(
                input,
                "/$defs/edit",
                edit,
                &[
                    ("if_match", "Tag from a probe read of this file; omit when you have none, never invent one"),
                    ("ops", "Applied in order"),
                    ("create", "Content of a new file"),
                    ("delete", "Delete this file"),
                    ("rename", "Move to this path"),
                ],
            );
            shape(
                input,
                "/$defs/op",
                &[
                    "old",
                    "new",
                    "count",
                    "max_matches",
                    "word",
                    "regex",
                    "before",
                    "after",
                    "from",
                    "to",
                    "lines",
                    "set",
                    "value",
                    "delete",
                ],
                &[
                    ("old", "Text to find; must match exactly count times"),
                    ("new", "Replacement"),
                    (
                        "count",
                        "Expected matches (default 1), or \"all\" for every one",
                    ),
                    ("max_matches", "Accept 1..=max matches"),
                    (
                        "word",
                        "Match old as a whole word (identifier rename); replaces all",
                    ),
                    ("regex", "old is a regex; needs count"),
                    ("before", "Insert before old"),
                    ("after", "Insert after old"),
                    ("from", "Block start (matches once)"),
                    ("to", "Block end, inclusive"),
                    ("lines", "Lines from..to spans; only when to repeats"),
                    ("set", "JSON Pointer to set or add"),
                    ("value", "JSON value for set"),
                    ("delete", "JSON Pointer to remove"),
                ],
            );
            if let Some(value) = input.pointer_mut("/$defs/op/properties/value") {
                *value = json!({"type": ["object", "array", "string", "number", "boolean", "null"], "description": "JSON value for set"});
            }
            if let Some(defs) = input.get_mut("$defs").and_then(Value::as_object_mut) {
                defs.remove("shared");
            }
            if let Some(root) = input.as_object_mut() {
                root.remove("description");
            }
        }
        "probe" => {
            shape(
                input,
                "",
                &["reads", "searches", "files"],
                &[
                    ("reads", "Files to read, 150 lines by default"),
                    ("searches", "Searches over the workspace"),
                    ("files", "Glob listings"),
                ],
            );
            shape(
                input,
                "/properties/reads/items",
                &["file", "start", "end", "outline"],
                &[
                    ("start", "First line, 1-based"),
                    ("end", "Last line"),
                    ("outline", "Only definition lines, with numbers"),
                ],
            );
            shape(
                input,
                "/properties/searches/items",
                &[
                    "pattern",
                    "literal",
                    "ignore_case",
                    "path",
                    "glob",
                    "context",
                    "limit",
                    "files_only",
                ],
                &[
                    ("literal", "false makes pattern a regex"),
                    ("path", "Directory or file (default: root)"),
                    ("context", "Lines around each match"),
                    ("limit", "Max matches (default 30)"),
                ],
            );
            shape(
                input,
                "/properties/files/items",
                &["glob", "path", "limit"],
                &[],
            );
        }
        "undo" => shape(
            input,
            "",
            &["tx_id", "dry_run"],
            &[
                ("tx_id", "Omit for the newest journaled apply"),
                ("dry_run", "List what would be restored"),
            ],
        ),
        _ => {}
    }
}

/// Keep only `keep` (and `root`) under `properties` of the object at `ptr`, give those the
/// descriptions in `descs` (none otherwise) and drop validators the server enforces anyway.
fn shape(root: &mut Value, ptr: &str, keep: &[&str], descs: &[(&str, &str)]) {
    let Some(obj) = (if ptr.is_empty() {
        Some(&mut *root)
    } else {
        root.pointer_mut(ptr)
    }) else {
        return;
    };
    let Some(map) = obj.as_object_mut() else {
        return;
    };
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        props.retain(|k, _| k == "root" || keep.contains(&k.as_str()));
        for (k, prop) in props.iter_mut() {
            if k == "root" {
                continue;
            }
            if let Some(p) = prop.as_object_mut() {
                p.remove("description");
                if let Some((_, text)) = descs.iter().find(|(name, _)| name == k) {
                    p.insert("description".into(), json!(text));
                }
            }
        }
    }
    let alive: Option<Vec<Value>> = match (map.get("required"), map.get("properties")) {
        (Some(Value::Array(required)), Some(Value::Object(props))) => Some(
            required
                .iter()
                .filter(|r| r.as_str().is_some_and(|r| props.contains_key(r)))
                .cloned()
                .collect(),
        ),
        _ => None,
    };
    match alive {
        Some(alive) if !alive.is_empty() => {
            map.insert("required".into(), Value::Array(alive));
        }
        Some(_) => {
            map.remove("required");
        }
        None => {}
    }
    map.remove("description");
    strip(obj);
}

const VALIDATORS: &[&str] = &[
    "pattern",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minimum",
    "maximum",
    "default",
    "additionalProperties",
    "$schema",
    "title",
];

/// Drop the validators from a schema and everything below it. The members of a `properties` map
/// are names, not keywords: a property called `pattern` stays.
fn strip(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for key in VALIDATORS {
                map.remove(*key);
            }
            for (key, child) in map.iter_mut() {
                match (key.as_str(), child) {
                    ("properties", Value::Object(props)) => props.values_mut().for_each(strip),
                    (_, child) => strip(child),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}
