//! `batchx apply`: asserted exact replacements across files, all-or-nothing.
//!
//! Phase 1 resolves, reads and applies every op in memory (files in parallel) and collects every
//! mismatch with a hint. Phase 2 locks source inodes and stages locked temp files. It checks the
//! original bytes and identity again just before publishing. Phase 3 runs verification and any
//! rollback with the locks still held.
//!
//! Output is one line of compact JSON: the agent pays tokens for every byte it reads back, so a
//! success is a summary, not a per-file listing (`dry_run` adds the listing and a diff).

use crate::file_lock;
use crate::guard::{
    cap_bytes, head, is_git_internal, is_secret_path, looks_binary, rel, resolve_in_root,
    resolve_new_in_root, shell_quote,
};
use crate::json_edit::JsonOp;
use crate::snapshot;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use similar::TextDiff;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub const EXAMPLE: &str = r#"
{
  "root": "/path/to/worktree",
  "dry_run": false,
  "diff": false,
  "durable": false,
  "verify_output": "always",
  "on_verify_fail": "keep",
  "partial": false,
  "edits": [
    { "file": "src/a.ts", "ops": [
      { "old": "const ready = Boolean(open && record);", "new": "const ready = Boolean(open && record && !loading);" },
      { "old": "import { a } from './a';", "after": "\nimport { b } from './b';" },
      { "old": "export function useX(", "new": "export function useX(\n  // ...\n", "count": 1 },
      { "old": "oldName", "new": "newName", "count": "all", "word": true },
      { "from": "export function old() {", "to": "\n}\n", "new": "export function old() {\n  return 1;\n}\n" }
    ] },
    { "file": "package.json", "ops": [
      { "set": "/scripts/lint", "value": "eslint ." },
      { "delete": "/scripts/old" }
    ] },
    { "file": "src/new.ts", "create": "export const x = 1;\n" }
  ],
  "verify": ["pnpm exec prettier --check {touched}", "git diff --stat"]
}
"#;

const DIFF_BUDGET: usize = 12_000;
const VERIFY_TAIL_LINES: usize = 40;
const VERIFY_LINE_CHARS: usize = 200;

/// A success reports each written file's new `if_match` so the next edit needs no probe. That is
/// a few dozen bytes per file, so only a small batch gets it; a bulk apply stays one short line.
const AFTER_FILES_MAX: usize = 8;
/// Context lines around each changed hunk in `after_lines`.
const AFTER_CONTEXT: usize = 2;
const AFTER_LINES_BUDGET: usize = 3_000;
const AFTER_LINE_CHARS: usize = 200;

/// A hint is only offered when the guessed line is at least this similar to the anchor line.
const HINT_MIN_RATIO: f32 = 0.6;
/// An anchor line with fewer non-whitespace chars than this is too thin to guess from.
const HINT_MIN_CONTENT: usize = 10;
/// Same line before/after the guess as in the anchor breaks ties between look-alike lines.
const CONTEXT_BONUS: f32 = 0.05;
const TIE_EPS: f32 = 0.005;
const ALSO_AT_MAX: usize = 4;

/// One `verify` entry: a shell command line, or `[program, args...]` run without a shell.
#[derive(Deserialize)]
#[serde(untagged)]
enum VerifyCmd {
    Shell(String),
    Argv(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyRequest {
    /// Defaults to the current directory, as `git` does.
    #[serde(default = "crate::guard::default_root")]
    root: PathBuf,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    diff: bool,
    /// fsync every file and its directory before reporting success.
    #[serde(default)]
    durable: bool,
    /// `always` returns each verify command's output tail; `on_fail` only when it failed.
    #[serde(default)]
    verify_output: VerifyOutput,
    /// `keep` leaves the edited files in place for a fix-forward; `revert` restores them.
    #[serde(default)]
    on_verify_fail: OnVerifyFail,
    #[serde(default, deserialize_with = "supplied")]
    edits: Option<Vec<FileEdit>>,
    #[serde(default, deserialize_with = "supplied")]
    each: Option<Vec<SharedEdit>>,
    #[serde(default, deserialize_with = "supplied")]
    replace: Option<Vec<ReplacementGroup>>,
    #[serde(default)]
    verify: Vec<VerifyCmd>,
    #[serde(default)]
    journal: bool,
    /// Write the files whose edits check out and report the others in `skipped`, instead of
    /// aborting the whole batch for one bad op.
    #[serde(default)]
    partial: bool,
    /// Handled before parsing (`retry::resume`); listed so the strict parser names them.
    #[serde(default)]
    #[allow(dead_code)]
    resume: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    patch: Option<Value>,
    /// Also return `after_lines`: hashline-tagged lines around every changed hunk of each file.
    #[serde(default)]
    return_hashlines: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedEdit {
    at: Vec<(PathBuf, String)>,
    #[serde(default, deserialize_with = "supplied")]
    new: Option<String>,
    #[serde(default, deserialize_with = "supplied")]
    before: Option<String>,
    #[serde(default, deserialize_with = "supplied")]
    after: Option<String>,
    #[serde(default, deserialize_with = "supplied")]
    below: Option<String>,
}

// A missing field is optional, but an explicit null must not hide a conflicting action.
fn supplied<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

const MAX_SHARED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct ReplacementGroup(String, Vec<(String, String, String)>);

fn grouped_replacements(
    groups: Vec<ReplacementGroup>,
    edits: &mut Vec<FileEdit>,
    mut remaining: usize,
) -> Result<()> {
    for ReplacementGroup(dir, rows) in groups {
        if rows.is_empty() || (dir != "." && !dir.split('/').all(valid_component)) {
            bail!("`replace` needs a relative directory (or `.`) and at least one row");
        }
        for (name, old, new) in rows {
            if !valid_component(&name) {
                bail!("`replace` needs a filename without directory components");
            }
            remaining = remaining
                .checked_sub(dir.len() + 1 + name.len() + old.len() + new.len())
                .context("expanded `replace` payload exceeds 32 MiB")?;
            edits.push(FileEdit {
                file: Path::new(&dir).join(name),
                ops: vec![ReplaceOp {
                    old: Some(old),
                    new: Some(new),
                    count: Some(Count::Exact(1)),
                    ..Default::default()
                }],
                create: None,
                delete: false,
                rename: None,
                if_match: None,
                compact: true,
                idx: None,
            });
        }
    }
    Ok(())
}

fn valid_component(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains(['/', '\\', ':', '\0'])
}

impl ApplyRequest {
    fn take_edits(&mut self) -> Result<Vec<FileEdit>> {
        let nothing_to_write = self.edits.as_ref().is_none_or(Vec::is_empty)
            && self.each.as_ref().is_none_or(Vec::is_empty)
            && self.replace.as_ref().is_none_or(Vec::is_empty);
        if nothing_to_write && !self.verify.is_empty() {
            // A model that applied first and now wants "check, then revert" lands here. Running the
            // check would revert nothing (this call wrote nothing), so say how to get what it wants.
            bail!(
                "`verify` checks only this call's own edits, so with no edits it runs nothing and reverts \
                 nothing. Next time send the edits and `verify` in one `apply`. Files an earlier apply \
                 already wrote stay written: `undo` reverts only an apply that set `journal: true`; \
                 otherwise restore them with an apply whose edits put the previous text back (re-probe \
                 the files first for current tags)"
            );
        }
        if self.edits.is_none() && self.each.is_none() && self.replace.is_none() {
            bail!("provide at least one of `edits`, `each` or `replace`");
        }
        if self.edits.as_ref().is_some_and(Vec::is_empty)
            || self.each.as_ref().is_some_and(Vec::is_empty)
            || self.replace.as_ref().is_some_and(Vec::is_empty)
        {
            bail!("`edits`, `each` and `replace` must be nonempty when supplied");
        }
        let mut edits = self.edits.take().unwrap_or_default();
        for (i, e) in edits.iter_mut().enumerate() {
            e.idx = Some(i);
        }
        // Avoid expanding a small shared request into unbounded copies of the payload.
        let mut remaining = MAX_SHARED_BYTES;
        for group in self.each.take().unwrap_or_default() {
            if group.at.is_empty() {
                bail!("`each.at` needs at least one [file, anchor] pair");
            }
            if let Some(line) = &group.below {
                if group.new.is_some() || group.before.is_some() || group.after.is_some() {
                    bail!("`below` cannot be combined with another action");
                }
                if line.is_empty() || line.contains(['\r', '\n']) {
                    bail!("`below` needs one nonempty line without a line ending");
                }
            }
            let bytes = [&group.new, &group.before, &group.after, &group.below]
                .into_iter()
                .flatten()
                .map(String::len)
                .sum::<usize>();
            remaining = remaining
                .checked_sub(bytes.saturating_mul(group.at.len()))
                .context("expanded `each` payload exceeds 32 MiB")?;
            for (file, old) in group.at {
                let after = if let Some(line) = &group.below {
                    if old.trim().is_empty() || old.contains(['\r', '\n']) {
                        bail!("`below` needs a nonblank, single-line anchor");
                    }
                    let indent = &old[..old.len() - old.trim_start_matches([' ', '\t']).len()];
                    Some(format!("\n{indent}{line}"))
                } else {
                    group.after.clone()
                };
                let op = ReplaceOp {
                    old: Some(old),
                    new: group.new.clone(),
                    before: group.before.clone(),
                    after,
                    whole_line: group.below.is_some(),
                    count: Some(Count::Exact(1)),
                    ..Default::default()
                };
                edits.push(FileEdit {
                    file,
                    ops: vec![op],
                    create: None,
                    delete: false,
                    rename: None,
                    if_match: None,
                    compact: true,
                    idx: None,
                });
            }
        }
        grouped_replacements(
            self.replace.take().unwrap_or_default(),
            &mut edits,
            remaining,
        )?;
        Ok(edits)
    }
}

#[derive(Deserialize, Default, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum VerifyOutput {
    #[default]
    Always,
    OnFail,
}

#[derive(Deserialize, Default, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum OnVerifyFail {
    #[default]
    Keep,
    Revert,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEdit {
    file: PathBuf,
    #[serde(default)]
    ops: Vec<ReplaceOp>,
    /// Full content of a new file; the path must not exist yet. Used instead of `ops`.
    create: Option<String>,
    #[serde(default)]
    delete: bool,
    #[serde(default, deserialize_with = "supplied")]
    rename: Option<PathBuf>,
    #[serde(default, deserialize_with = "supplied")]
    if_match: Option<String>,
    #[serde(skip)]
    compact: bool,
    /// Position in the request's `edits` list, so an error can name the op as a JSON Pointer.
    #[serde(skip)]
    idx: Option<usize>,
}

/// Anchor form: `old` is the anchor and exactly one of `new` (replace it), `before` (insert ahead
/// of it) or `after` (insert behind it) says what to do; the last two keep the anchor
/// byte-identical and spare the agent from writing it out twice.
///
/// Range form: `from` .. `to` (inclusive) is replaced by `new`, so a long block is named by its
/// first and last line instead of being retyped. `lines` says how many lines the block spans; it
/// is needed only when `to` occurs more than once after `from`, or the block is long.
///
/// JSON form: `set` (a JSON Pointer) + `value`, or `delete`, edits one member of a JSON file
/// without reformatting the rest of it.
#[derive(Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
struct ReplaceOp {
    #[serde(skip)]
    whole_line: bool,
    old: Option<String>,
    new: Option<String>,
    before: Option<String>,
    after: Option<String>,
    count: Option<Count>,
    from: Option<String>,
    to: Option<String>,
    lines: Option<usize>,
    at_hash: Option<String>,
    from_hash: Option<String>,
    to_hash: Option<String>,
    insert_before: Option<String>,
    insert_after: Option<String>,
    #[serde(default)]
    regex: bool,
    /// Literal `old` matched as a whole word (renames); counts every occurrence unless `count` says otherwise.
    #[serde(default)]
    word: bool,
    max_matches: Option<usize>,
    set: Option<String>,
    #[serde(default, deserialize_with = "present")]
    value: Option<serde_json::Value>,
    delete: Option<String>,
}

/// `"value": null` is a real value (set a key to null), not an absent field.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

/// How many matches an op expects: a number, or `"all"` for every match (at least one).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Count {
    Exact(usize),
    All,
}

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            N(usize),
            S(String),
        }
        let bad = || D::Error::custom("`count` is a positive integer or \"all\"");
        match Raw::deserialize(d).map_err(|_| bad())? {
            Raw::N(n) => Ok(Count::Exact(n)),
            Raw::S(s) if s.eq_ignore_ascii_case("all") => Ok(Count::All),
            Raw::S(s) => s.trim().parse().map(Count::Exact).map_err(|_| bad()),
        }
    }
}

/// What a literal anchor must match.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    Exactly(usize),
    /// 1..=n matches.
    AtMost(usize),
    /// Every match, at least one.
    All,
}

impl Expect {
    fn allows(self, found: usize) -> bool {
        match self {
            Expect::Exactly(n) => found == n,
            Expect::AtMost(n) => (1..=n).contains(&found),
            Expect::All => found >= 1,
        }
    }
}

enum Resolved {
    Anchor {
        old: String,
        new: String,
        expect: Expect,
    },
    Range {
        from: String,
        to: String,
        new: String,
        lines: Option<usize>,
    },
    Hash {
        from: String,
        to: String,
        action: crate::hashline::Action,
    },
    Regex {
        pattern: String,
        replacement: String,
        count: Option<usize>,
        max: Option<usize>,
    },
    Json(JsonOp),
}

/// The match count an op asks for. `default_all` is for ops that mean "every occurrence" unless
/// told otherwise (`word`).
fn count_expect(op: &ReplaceOp, default_all: bool) -> Result<Expect, &'static str> {
    Ok(match (op.count, op.max_matches) {
        (Some(_), Some(_)) => return Err("use `count` or `max_matches`, not both"),
        (Some(Count::All), None) => Expect::All,
        (Some(Count::Exact(n)), None) => Expect::Exactly(n),
        (None, Some(m)) if m > 0 => Expect::AtMost(m),
        (None, Some(_)) => return Err("`max_matches` must be at least 1"),
        (None, None) if default_all => Expect::All,
        (None, None) => Expect::Exactly(1),
    })
}

/// A regex op bounds its matches with `count` (exact) or `max` (1..=max).
fn regex_bounds(expect: Expect) -> Result<(Option<usize>, Option<usize>), &'static str> {
    match expect {
        Expect::Exactly(0) => Err("`count` must be at least 1"),
        Expect::Exactly(n) => Ok((Some(n), None)),
        Expect::AtMost(m) => Ok((None, Some(m))),
        Expect::All => Ok((None, Some(usize::MAX))),
    }
}

/// `old` as a whole-word pattern: `\b` goes on each end that is a word character, so renaming
/// `use` leaves `user` alone while `$foo` and `foo(` still anchor on the `foo` side.
fn word_pattern(old: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let lead = old.chars().next().is_some_and(word);
    let trail = old.chars().next_back().is_some_and(word);
    format!(
        "{}{}{}",
        if lead { "\\b" } else { "" },
        regex::escape(old),
        if trail { "\\b" } else { "" }
    )
}

fn resolve_op(op: &ReplaceOp) -> Result<Resolved, &'static str> {
    let positional = op.at_hash.is_some()
        || op.from_hash.is_some()
        || op.to_hash.is_some()
        || op.insert_before.is_some()
        || op.insert_after.is_some();
    if positional || op.regex {
        if op.before.is_some()
            || op.after.is_some()
            || op.from.is_some()
            || op.to.is_some()
            || op.lines.is_some()
            || op.set.is_some()
            || op.delete.is_some()
            || op.value.is_some()
        {
            return Err(
                "hashline and regex ops do not accept anchors, insertion or structured fields",
            );
        }
        if op.word {
            return Err("`word` is for a literal `old`; with `regex` write `\\b` yourself");
        }
        if positional
            && !op.regex
            && op.old.is_none()
            && op.count.is_none()
            && op.max_matches.is_none()
        {
            use crate::hashline::Action;
            let action =
                match (&op.new, &op.insert_before, &op.insert_after) {
                    (Some(new), None, None) => Action::Replace(new.clone()),
                    (None, Some(text), None) => Action::InsertBefore(text.clone()),
                    (None, None, Some(text)) => Action::InsertAfter(text.clone()),
                    _ => return Err(
                        "a hashline op needs exactly one of `new`, `insert_before`, `insert_after`",
                    ),
                };
            return match (&op.at_hash, &op.from_hash, &op.to_hash, &action) {
                (Some(at), None, None, _) => Ok(Resolved::Hash {
                    from: at.clone(),
                    to: at.clone(),
                    action,
                }),
                (None, Some(from), Some(to), Action::Replace(_)) => Ok(Resolved::Hash {
                    from: from.clone(),
                    to: to.clone(),
                    action,
                }),
                _ => Err(
                    "a hashline op needs `at_hash` (replace or insert) or `from_hash` + `to_hash` (replace)",
                ),
            };
        }
        if op.regex && !positional {
            if let (Some(pattern), Some(replacement)) = (&op.old, &op.new) {
                if !pattern.is_empty() && (op.count.is_some() ^ op.max_matches.is_some()) {
                    let (count, max) = regex_bounds(count_expect(op, false)?)?;
                    return Ok(Resolved::Regex {
                        pattern: pattern.clone(),
                        replacement: replacement.clone(),
                        count,
                        max,
                    });
                }
            }
            return Err(
                "regex needs `old`, `new`, and exactly one of `count` (a number or \"all\") or `max_matches`",
            );
        }
        return Err("incompatible hashline or regex fields");
    }
    if op.set.is_some() || op.delete.is_some() || op.value.is_some() {
        if op.old.is_some()
            || op.new.is_some()
            || op.before.is_some()
            || op.after.is_some()
            || op.from.is_some()
            || op.to.is_some()
            || op.lines.is_some()
            || op.max_matches.is_some()
            || op.word
            || op.count.is_some_and(|c| c != Count::Exact(1))
        {
            return Err("a JSON op uses only `set` + `value`, or only `delete`");
        }
        return match (&op.set, &op.value, &op.delete) {
            (Some(ptr), Some(value), None) => Ok(Resolved::Json(JsonOp::Set {
                ptr: ptr.clone(),
                value: value.clone(),
            })),
            (None, None, Some(ptr)) => Ok(Resolved::Json(JsonOp::Delete { ptr: ptr.clone() })),
            _ => Err("a JSON op needs `set` + `value` (set or add a key) or `delete`"),
        };
    }
    if op.from.is_some() || op.to.is_some() {
        if op.old.is_some()
            || op.before.is_some()
            || op.after.is_some()
            || op.max_matches.is_some()
            || op.word
            || op.count.is_some_and(|c| c != Count::Exact(1))
        {
            return Err("a range op uses only `from`, `to`, `new` and `lines`");
        }
        return match (&op.from, &op.to, &op.new, op.lines) {
            (Some(from), Some(to), Some(new), lines) => Ok(Resolved::Range {
                from: from.clone(),
                to: to.clone(),
                new: new.clone(),
                lines,
            }),
            _ => {
                Err("a range op needs `from`, `to` and `new` (and `lines` when `to` is not unique)")
            }
        };
    }
    if op.lines.is_some() {
        return Err("`lines` only applies to a range op (`from` and `to`)");
    }
    let Some(old) = &op.old else {
        return Err("an op needs `old` (or `from` and `to`)");
    };
    let set = [&op.new, &op.before, &op.after]
        .iter()
        .filter(|v| v.is_some())
        .count();
    if set != 1 {
        return Err("an op needs exactly one of `new`, `before`, `after`");
    }
    let new = match (&op.new, &op.before, &op.after) {
        (Some(n), _, _) => n.clone(),
        (_, Some(b), _) => format!("{b}{old}"),
        (_, _, Some(a)) => format!("{old}{a}"),
        _ => unreachable!("exactly one is set"),
    };
    if op.word && !old.is_empty() {
        let (count, max) = regex_bounds(count_expect(op, true)?)?;
        return Ok(Resolved::Regex {
            pattern: word_pattern(old),
            replacement: new,
            count,
            max,
        });
    }
    Ok(Resolved::Anchor {
        old: old.clone(),
        new,
        expect: count_expect(op, false)?,
    })
}

#[derive(Serialize, Default)]
struct OpError {
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    op: Option<usize>,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_head: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    matches_at: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nearest: Option<Nearest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    /// JSON Pointer of the failing op in the request (`/edits/0/ops/2`), for `resume` + `patch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
}

#[derive(Serialize)]
struct Nearest {
    line: usize,
    text: String,
    ratio: f64,
    /// Other lines that scored the same: the guess is ambiguous between them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    also_at: Vec<usize>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize)]
struct FileReport {
    file: String,
    replacements: usize,
    #[serde(skip_serializing_if = "is_false")]
    crlf: bool,
    #[serde(skip_serializing_if = "is_false")]
    created: bool,
    #[serde(skip_serializing_if = "is_false")]
    deleted: bool,
}

#[derive(Serialize)]
struct VerifyReport {
    /// Echoed only when the command failed; on success the agent already knows what it sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    cmd: Option<String>,
    exit: Option<i32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    tail: String,
}

struct Group {
    path: PathBuf,
    rel: String,
    ops: Vec<ReplaceOp>,
    /// Request pointer of each op, parallel to `ops` (`None` for ops expanded from `each`).
    origins: Vec<Option<String>>,
    /// Content of a file to create (then `ops` is empty).
    create: Option<String>,
    if_match: Option<String>,
    delete: bool,
    rename: Option<PathBuf>,
}

struct Source {
    file: File,
    metadata: Metadata,
    identity: (u64, u64),
}

struct Staged {
    path: PathBuf,
    rel: String,
    original: Vec<u8>,
    updated: Option<String>,
    /// Journal-style mode to put on the written file; `None` keeps the source's permissions.
    mode: Option<u32>,
    replacements: usize,
    crlf: bool,
    /// Things the agent should know about how an op was read (a range that ran long).
    notes: Vec<String>,
    /// `None` means the file is new; undoing it means deleting it.
    source: Option<Source>,
}

impl Staged {
    fn created(&self) -> bool {
        self.source.is_none()
    }
}

fn file_error(file: &str, kind: &str, hint: Option<String>) -> OpError {
    OpError {
        file: file.to_string(),
        kind: kind.to_string(),
        hint,
        ..Default::default()
    }
}

fn print_json(out: &mut dyn Write, mut v: serde_json::Value) -> Result<()> {
    if let Some(obj) = v.as_object_mut() {
        obj.retain(|_, val| !val.is_null());
    }
    serde_json::to_writer(&mut *out, &v)?;
    writeln!(out)?;
    Ok(())
}

fn abort(
    out: &mut dyn Write,
    errors: Vec<OpError>,
    notes: &[String],
    retry: Option<String>,
) -> Result<ExitCode> {
    print_json(
        out,
        serde_json::json!({
            "status": "aborted",
            "files_written": 0,
            "errors": errors,
            "notes": (!notes.is_empty()).then_some(notes),
            "retry": retry,
        }),
    )?;
    Ok(ExitCode::from(2))
}

/// The normalized request, kept for `resume` when the call fails in a way a patch can fix.
struct Retry(Value);

impl Retry {
    fn id(&self) -> Option<String> {
        crate::retry::save(&self.0)
    }
}

/// Shown with an apply parse error. Agents put `verify` inside an edit, or misspelled an op key, and the
/// error named only the fields of the struct that failed. Must stay valid for `ApplyRequest`.
const APPLY_SHAPE: &str = r#"{"edits":[{"file":"a.ts","ops":[{"old":"x","new":"y"}]}],"verify":["npm test"],"on_verify_fail":"revert"}"#;

pub fn run(raw: &str, out: &mut dyn Write) -> Result<ExitCode> {
    let mut value: Value = serde_json::from_str(raw).context("invalid apply request JSON")?;
    let mut notes: Vec<String> = Vec::new();
    if crate::retry::resume(&mut value)? {
        crate::telemetry::note("resumed", true);
    }
    crate::normalize::apply_request(&mut value, &mut notes);
    if !notes.is_empty() {
        crate::telemetry::note("normalized", notes.len());
    }
    let mut req: ApplyRequest = serde_json::from_value(value.clone()).map_err(|e| {
        anyhow::anyhow!("invalid apply request JSON: {e}. Valid shape: {APPLY_SHAPE}")
    })?;
    let root = crate::guard::resolve_root(&req.root)?;
    if let Some(map) = value.as_object_mut() {
        map.insert("root".into(), serde_json::json!(root));
    }
    let retry = Retry(value);
    let edits = req.take_edits()?;
    check_verify(&req.verify)?;
    let mut seen = BTreeSet::new();

    // Resolve and group by canonical path so two entries for one file apply in order to one buffer.
    let mut errors: Vec<OpError> = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut reserved = BTreeSet::new();
    for e in edits {
        let shown = e.file.display().to_string();
        if e.if_match
            .as_deref()
            .is_some_and(|tag| !snapshot::valid(tag))
        {
            errors.push(file_error(
                &shown,
                "invalid_if_match",
                Some("copy all 16 lowercase hex digits from probe".into()),
            ));
            continue;
        }
        let lifecycle = e.delete || e.rename.is_some();
        if lifecycle
            && (e.create.is_some() || (e.delete && (e.rename.is_some() || !e.ops.is_empty())))
        {
            errors.push(file_error(
                &shown,
                "bad_lifecycle",
                Some("delete is a standalone file action; rename can also include ops".into()),
            ));
            continue;
        }
        if lifecycle && e.if_match.is_none() {
            errors.push(file_error(
                &shown,
                "lifecycle_requires_snapshot",
                Some("copy if_match from probe before deleting or renaming a file".into()),
            ));
            continue;
        }
        let resolved = if e.create.is_some() {
            resolve_new_in_root(&root, &e.file)
        } else {
            resolve_in_root(&root, &e.file)
        };
        let path = match resolved {
            Ok(p) => p,
            Err("file_not_found") if e.if_match.is_some() && e.create.is_none() => {
                errors.push(stale_file(&shown));
                continue;
            }
            Err(kind) => {
                errors.push(file_error(&shown, kind, None));
                continue;
            }
        };
        if is_secret_path(&e.file) || is_secret_path(&path) {
            errors.push(file_error(
                &shown,
                "blocked_secret_file",
                Some("secret files are never edited by batchx; ask the user".into()),
            ));
            continue;
        }
        if is_git_internal(&e.file) || is_git_internal(&path) {
            errors.push(file_error(&shown, "blocked_git_internal", None));
            continue;
        }
        if reserved.contains(&path) {
            errors.push(file_error(
                &shown,
                "duplicate_file",
                Some("a lifecycle path cannot appear in another entry".into()),
            ));
            continue;
        }
        if lifecycle {
            let direct = if e.file.is_absolute() {
                e.file.clone()
            } else {
                root.join(&e.file)
            };
            if !fs::symlink_metadata(direct).is_ok_and(|m| m.is_file()) {
                errors.push(file_error(
                    &shown,
                    "not_a_file",
                    Some("delete and rename require a regular file, not a symlink".into()),
                ));
                continue;
            }
        }
        let rename = if let Some(target) = &e.rename {
            let target_result = resolve_new_in_root(&root, target).and_then(|dest| {
                if is_secret_path(target) || is_secret_path(&dest) {
                    return Err("blocked_secret_file");
                }
                if is_git_internal(target) || is_git_internal(&dest) {
                    return Err("blocked_git_internal");
                }
                if !path_still_new(&root, &dest) {
                    return Err("already_exists");
                }
                if reserved.contains(&dest) || groups.iter().any(|g| g.path == dest) {
                    return Err("duplicate_file");
                }
                Ok(dest)
            });
            match target_result {
                Ok(dest) => Some(dest),
                Err(kind) => {
                    errors.push(file_error(&target.display().to_string(), kind, None));
                    continue;
                }
            }
        } else {
            None
        };
        if lifecycle {
            if groups.iter().any(|g| g.path == path) {
                errors.push(file_error(
                    &shown,
                    "duplicate_file",
                    Some("put rename and its source edits in the same entry".into()),
                ));
                continue;
            }
            reserved.insert(path.clone());
            reserved.extend(rename.iter().cloned());
        }
        if let Some(content) = &e.create {
            let problem = if !e.ops.is_empty() {
                Some((
                    "create_with_ops",
                    "`create` and `ops` cannot share one entry",
                ))
            } else if e.if_match.is_some() {
                Some((
                    "create_with_if_match",
                    "`if_match` only applies to existing files",
                ))
            } else if path.exists() {
                Some((
                    "already_exists",
                    "`create` only makes new files; edit an existing one with `ops`",
                ))
            } else if content.contains('\0') {
                Some(("binary_content", "`create` writes text only"))
            } else if groups.iter().any(|g| g.path == path) {
                Some(("duplicate_file", "the same new file is created twice"))
            } else {
                None
            };
            match problem {
                Some((kind, hint)) => errors.push(file_error(&shown, kind, Some(hint.into()))),
                None => groups.push(Group {
                    rel: rel(&root, &path),
                    path,
                    ops: Vec::new(),
                    origins: Vec::new(),
                    create: Some(content.clone()),
                    if_match: None,
                    delete: false,
                    rename: None,
                }),
            }
            continue;
        }
        if !path.is_file() {
            errors.push(if e.if_match.is_some() {
                stale_file(&shown)
            } else {
                file_error(&shown, "not_a_file", None)
            });
            continue;
        }
        if e.ops.is_empty() && !lifecycle {
            errors.push(file_error(&shown, "no_ops", None));
            continue;
        }
        if e.compact {
            let anchor = e.ops[0]
                .old
                .as_ref()
                .expect("compact edits are literal")
                .replace("\r\n", "\n");
            if !seen.insert((path.clone(), anchor)) {
                errors.push(file_error(&shown, "duplicate_target", None));
                continue;
            }
        }
        let origins: Vec<Option<String>> = (0..e.ops.len())
            .map(|oi| e.idx.map(|ei| format!("/edits/{ei}/ops/{oi}")))
            .collect();
        match groups.iter_mut().find(|g| g.path == path) {
            Some(g) => {
                if let Some(tag) = e.if_match {
                    if g.if_match.as_ref().is_some_and(|prior| prior != &tag) {
                        errors.push(file_error(
                            &shown,
                            "conflicting_if_match",
                            Some("use one snapshot per file".into()),
                        ));
                        continue;
                    }
                    g.if_match = Some(tag);
                }
                g.ops.extend(e.ops);
                g.origins.extend(origins);
            }
            None => groups.push(Group {
                rel: rel(&root, &path),
                path,
                ops: e.ops,
                origins,
                create: None,
                if_match: e.if_match,
                delete: e.delete,
                rename,
            }),
        }
    }

    let results = stage_all(&groups);
    let mut staged = Vec::new();
    for (g, r) in groups.iter().zip(results) {
        match r {
            Ok(mut s) => {
                if let Some(dest) = &g.rename {
                    staged.push(Staged {
                        path: dest.clone(),
                        rel: rel(&root, dest),
                        original: Vec::new(),
                        updated: s.updated.take(),
                        replacements: s.replacements,
                        crlf: s.crlf,
                        source: None,
                        notes: Vec::new(),
                        mode: s
                            .source
                            .as_ref()
                            .map(|src| crate::journal::mode(&src.metadata)),
                    });
                    s.replacements = 0;
                }
                staged.push(s);
            }
            Err(mut e) => {
                for x in &mut e {
                    if x.at.is_none() {
                        x.at = x.op.and_then(|i| g.origins.get(i).cloned().flatten());
                    }
                }
                errors.append(&mut e);
            }
        }
    }
    let mut skipped: Vec<OpError> = Vec::new();
    if !errors.is_empty() {
        if req.partial && !staged.is_empty() {
            skipped = std::mem::take(&mut errors);
        } else {
            return abort(out, errors, &notes, retry.id());
        }
    }
    notes.extend(staged.iter().flat_map(|s| s.notes.iter().cloned()));

    let replacements: usize = staged.iter().map(|s| s.replacements).sum();

    if req.dry_run {
        let files: Vec<FileReport> = staged
            .iter()
            .map(|s| FileReport {
                file: s.rel.clone(),
                replacements: s.replacements,
                crlf: s.crlf,
                created: s.created(),
                deleted: s.updated.is_none(),
            })
            .collect();
        print_json(
            out,
            serde_json::json!({
                "status": "dry_run_ok",
                "files_written": 0,
                "replacements": replacements,
                "files": files,
                "skipped": (!skipped.is_empty()).then_some(&skipped),
                "notes": (!notes.is_empty()).then_some(&notes),
                "diff": render_diffs(&staged),
            }),
        )?;
        return Ok(ExitCode::SUCCESS);
    }

    let pending = req
        .journal
        .then(|| {
            crate::journal::Pending::new(
                staged.iter().map(|s| s.original.len()).sum(),
                staged.iter().map(|s| s.path.clone()),
            )
        })
        .transpose()?;
    let written = match write_all(&root, &staged, req.durable) {
        Ok(written) => written,
        Err(WriteFail::Changed(errs)) => return abort(out, errs, &notes, retry.id()),
        Err(WriteFail::Io { written, error }) => {
            let back = revert(&root, &staged, &written);
            print_json(
                out,
                serde_json::json!({
                    "status": "write_failed",
                    "files_written": back.kept.len(),
                    "rolled_back": back.restored,
                    "not_reverted": (!back.kept.is_empty()).then_some(back.kept),
                    "error": error,
                }),
            )?;
            return Ok(ExitCode::from(1));
        }
    };

    let tx_id = match pending
        .map(|pending| save_record(pending, &root, &staged, &written, req.durable))
        .transpose()
    {
        Ok(id) => id,
        Err(error) => {
            let back = revert(&root, &staged, &written);
            print_json(
                out,
                serde_json::json!({"status":"journal_failed", "error": error.to_string(),
                "files_written":back.kept.len(), "rolled_back":back.restored, "not_reverted":back.kept}),
            )?;
            return Ok(ExitCode::from(1));
        }
    };
    let touched = staged
        .iter()
        .filter(|s| s.updated.is_some())
        .map(|s| crate::guard::path_arg(&s.rel))
        .collect::<Vec<_>>()
        .join(" ");
    let touched_items: Vec<String> = staged
        .iter()
        .filter(|s| s.updated.is_some())
        .map(|s| arg_path(&s.rel))
        .collect();
    let mut verify = Vec::new();
    let mut failed = false;
    let verify_started = std::time::Instant::now();
    for tpl in &req.verify {
        let mut report = match tpl {
            VerifyCmd::Shell(line) => {
                let command = line.replace("{touched}", &touched);
                run_verify(&root, &command).unwrap_or_else(|e| VerifyReport {
                    cmd: Some(command),
                    exit: None,
                    tail: e.to_string(),
                })
            }
            VerifyCmd::Argv(argv) => run_verify_argv(&root, argv, &touched_items),
        };
        failed = report.exit != Some(0);
        if !failed && req.verify_output == VerifyOutput::OnFail {
            report.tail.clear();
        }
        verify.push(report);
        if failed {
            break;
        }
    }
    if !req.verify.is_empty() {
        crate::telemetry::note("verify_ms", verify_started.elapsed().as_millis() as u64);
    }

    let reverted = (failed && req.on_verify_fail == OnVerifyFail::Revert)
        .then(|| revert(&root, &staged, &written));
    let tx_id = tx_id.filter(|id| {
        if reverted.as_ref().is_some_and(|r| r.kept.is_empty()) {
            if let Err(e) = crate::journal::Loaded::open(id).and_then(|record| record.remove()) {
                eprintln!("batchx: could not clear reverted transaction: {e:#}");
            }
            false
        } else {
            true
        }
    });
    let created = staged.iter().filter(|s| s.created()).count();
    let deleted = staged.iter().filter(|s| s.updated.is_none()).count();
    let after = if reverted.is_none() {
        after_state(&staged, req.return_hashlines)
    } else {
        After::default()
    };
    // A fully reverted verify failure leaves the tree as it was, so the same request can be
    // resumed with a patch. A kept one does not: resuming would apply the edits twice.
    let retry_id = reverted
        .as_ref()
        .is_some_and(|r| r.kept.is_empty())
        .then(|| retry.id())
        .flatten();
    // Shown only when the batch was reverted and can be resumed. A fresh apply of only the fix
    // would drop the other edits, so the hint names the patch that keeps them.
    const RESUME_HINT: &str = "Nothing was written: the batch was reverted. Fix only the failed op or check with {\"resume\": \"<retry>\", \"patch\": [...]}, for example add a missing edit with {\"set\": \"/edits/-\", \"value\": {...}}. Keep the other edits and keep verify; do not send a new apply with only the fix.";
    if !skipped.is_empty() {
        crate::telemetry::note("skipped", skipped.len());
    }
    print_json(
        out,
        serde_json::json!({
            "status": if failed { "verify_failed" } else if skipped.is_empty() { "applied" } else { "partial" },
            "files_written": reverted.as_ref().map_or(staged.len(), |r| r.kept.len()),
            "created": (created > 0 && reverted.is_none()).then_some(created),
            "deleted": (deleted > 0 && reverted.is_none()).then_some(deleted),
            "tx_id": tx_id,
            "replacements": replacements,
            "reverted": reverted.as_ref().map(|r| r.restored),
            "not_reverted": reverted
                .as_ref()
                .filter(|r| !r.kept.is_empty())
                .map(|r| r.kept.clone()),
            "verify": verify,
            "after_tags": (!after.tags.is_empty()).then_some(after.tags),
            "after_omitted": (after.omitted > 0).then_some(after.omitted),
            "after_lines": (!after.lines.is_empty()).then_some(after.lines),
            "after_lines_truncated": after.truncated.then_some(true),
            "skipped": (!skipped.is_empty()).then_some(&skipped),
            "notes": (!notes.is_empty()).then_some(&notes),
            "retry": retry_id,
            "resume_hint": retry_id.is_some().then_some(RESUME_HINT),
            "diff": req.diff.then(|| render_diffs(&staged)),
        }),
    )?;
    Ok(if failed {
        ExitCode::from(3)
    } else if skipped.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    })
}

fn save_record(
    pending: crate::journal::Pending,
    root: &Path,
    staged: &[Staged],
    written: &Written,
    durable: bool,
) -> Result<String> {
    use crate::journal::{Entry, Fingerprint, Record};
    let entries = staged
        .iter()
        .zip(&written.files)
        .map(|(s, out)| -> Result<_> {
            Ok(Entry {
                path: s.path.strip_prefix(root)?.to_path_buf(),
                before: s
                    .source
                    .as_ref()
                    .map(|_| String::from_utf8(s.original.clone()))
                    .transpose()?,
                mode: s.source.as_ref().map(|s| crate::journal::mode(&s.metadata)),
                after: out
                    .as_ref()
                    .map(|f| {
                        Fingerprint::new(
                            f,
                            &f.metadata()?,
                            s.updated.as_deref().expect("written file").as_bytes(),
                        )
                    })
                    .transpose()?,
            })
        })
        .collect::<Result<_>>()?;
    let created_dirs = written
        .created_dirs
        .iter()
        .map(|p| p.strip_prefix(root).map(Path::to_path_buf))
        .collect::<std::result::Result<_, _>>()?;
    pending.save(
        &Record {
            root: root.to_owned(),
            entries,
            created_dirs,
        },
        durable,
    )
}

/// Undo a journaled transaction: `id`, or the newest one inside `scope` when `None`. With
/// `scope`, a transaction whose root lies outside it is refused. `dry_run` runs every check and
/// reports the files it would restore, without writing or consuming the journal entry.
pub fn undo(
    id: Option<&str>,
    dry_run: bool,
    scope: Option<&[PathBuf]>,
    out: &mut dyn Write,
) -> Result<ExitCode> {
    use crate::journal::{Fingerprint, Loaded};
    let id = match id {
        Some(id) => id.to_owned(),
        None => crate::journal::recent(scope, 1)?
            .pop()
            .map(|s| s.tx_id)
            .context("no journaled transaction to undo (apply with `journal: true` first)")?,
    };
    let id = id.as_str();
    let loaded = Loaded::open(id)?;
    let record = &loaded.record;
    let root = &record.root;
    anyhow::ensure!(
        scope.is_none_or(|roots| roots.iter().any(|r| root.starts_with(r))),
        "transaction belongs to a different workspace root"
    );
    anyhow::ensure!(
        root.is_absolute() && root.canonicalize()? == *root && root.is_dir(),
        "journal root moved"
    );
    let mut staged = Vec::new();
    let mut conflicts = Vec::new();
    let mut seen = BTreeSet::new();
    let valid = |path: &Path| {
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
    };
    for entry in record.entries.iter().rev() {
        let path = root.join(&entry.path);
        let shown = rel(root, &path);
        let check = || -> Result<Staged> {
            anyhow::ensure!(
                valid(&entry.path) && !is_secret_path(&path) && !is_git_internal(&path),
                "invalid journal path"
            );
            anyhow::ensure!(
                entry.before.is_some() == entry.mode.is_some()
                    && (entry.before.is_some() || entry.after.is_some()),
                "invalid journal entry"
            );
            let (source, original) = if let Some(expected) = &entry.after {
                anyhow::ensure!(
                    resolve_in_root(root, &path).as_deref() == Ok(&path),
                    "path changed"
                );
                let mut file = file_lock::open(&path)?;
                let meta = file.metadata()?;
                let (identity, aliases) = file_lock::info(&file, &meta)?;
                anyhow::ensure!(meta.is_file() && !aliases, "not a regular unlinked file");
                let mut original = Vec::new();
                file.read_to_end(&mut original)?;
                anyhow::ensure!(
                    &Fingerprint::new(&file, &meta, &original)? == expected,
                    "content or inode changed"
                );
                (
                    Some(Source {
                        file,
                        metadata: meta,
                        identity,
                    }),
                    original,
                )
            } else {
                anyhow::ensure!(path_still_new(root, &path), "deleted path is occupied");
                (None, Vec::new())
            };
            Ok(Staged {
                path,
                rel: shown.clone(),
                original,
                source,
                mode: entry.mode,
                updated: entry.before.clone(),
                crlf: false,
                replacements: 0,
                notes: Vec::new(),
            })
        };
        if !seen.insert(entry.path.clone()) {
            bail!("duplicate journal path");
        }
        match check() {
            Ok(s) => staged.push(s),
            Err(_) => conflicts.push(shown),
        }
    }
    if !conflicts.is_empty() {
        print_json(
            out,
            serde_json::json!({"status":"undo_aborted", "files_written":0, "not_reverted":conflicts}),
        )?;
        return Ok(ExitCode::from(2));
    }
    if dry_run {
        let files: Vec<&str> = staged.iter().map(|s| s.rel.as_str()).collect();
        print_json(
            out,
            serde_json::json!({"status":"undo_dry_run_ok", "tx_id":id, "files_written":0, "files":files}),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let written = match write_all(root, &staged, false) {
        Ok(w) => w,
        Err(WriteFail::Changed(errs)) => return abort(out, errs, &[], None),
        Err(WriteFail::Io { written, error }) => {
            let back = revert(root, &staged, &written);
            print_json(
                out,
                serde_json::json!({"status":"undo_failed", "error":error,
                "files_written":back.kept.len(), "rolled_back":back.restored, "not_reverted":back.kept}),
            )?;
            return Ok(ExitCode::from(1));
        }
    };
    for path in record.created_dirs.iter().rev().filter(|p| valid(p)) {
        let dir = root.join(path);
        if !is_git_internal(&dir)
            && !is_secret_path(&dir)
            && resolve_in_root(root, &dir).as_deref() == Ok(&dir)
        {
            let _ = fs::remove_dir(&dir);
        }
    }
    loaded.remove()?;
    print_json(
        out,
        serde_json::json!({"status":"undone", "tx_id":id, "files_written":written.files.len()}),
    )?;
    Ok(ExitCode::SUCCESS)
}

fn is_pure_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    crlf > 0 && crlf == text.matches('\n').count()
}

fn line_of(text: &str, byte_pos: usize) -> usize {
    text.as_bytes()[..byte_pos]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

// `match_indices` skips the second possible start of `aa` in `aaa`.
fn literal_positions(
    text: &str,
    needle: &str,
    field: &str,
    mut cursor: usize,
) -> Result<Vec<usize>, Box<OpError>> {
    let mut positions = Vec::new();
    let step = needle.chars().next().expect("nonempty anchor").len_utf8();
    while let Some(offset) = text[cursor..].find(needle) {
        let start = cursor + offset;
        if let Some(&prev) = positions.last() {
            if start < prev + needle.len() {
                return Err(Box::new(OpError {
                    kind: "overlapping_matches".into(),
                    matches_at: vec![line_of(text, prev), line_of(text, start)],
                    hint: Some(format!("`{field}` matches overlap: widen the anchor")),
                    ..Default::default()
                }));
            }
        }
        positions.push(start);
        cursor = start + step;
    }
    Ok(positions)
}

/// Writes `text` with each match at `positions` replaced by `new`. `positions` must come from
/// `literal_positions` (non-overlapping, in order), so the bytes equal `str::replace` without a
/// second search of the text.
fn splice_at(text: &str, positions: &[usize], old_len: usize, new: &str) -> String {
    let capacity =
        (text.len() + positions.len() * new.len()).saturating_sub(positions.len() * old_len);
    let mut out = String::with_capacity(capacity);
    let mut last = 0;
    for &at in positions {
        out.push_str(&text[last..at]);
        out.push_str(new);
        last = at + old_len;
    }
    out.push_str(&text[last..]);
    out
}

fn stale_file(file: &str) -> OpError {
    file_error(
        file,
        "stale_file",
        Some("file no longer matches the probe snapshot; re-probe and rerun".into()),
    )
}

fn regex_replace(
    text: &str,
    crlf: bool,
    pattern: &str,
    replacement: &str,
    count: Option<usize>,
    max: Option<usize>,
) -> Result<(String, usize), Box<OpError>> {
    let err = |kind: &str, hint: String| Box::new(file_error("", kind, Some(hint)));
    let re = regex::RegexBuilder::new(pattern)
        .crlf(crlf)
        .build()
        .map_err(|e| {
            err(
                "invalid_regex",
                format!(
                    "{}. `regex: true` takes a Rust regex; to match this text literally drop `regex` and use `count: \"all\"` (add `word: true` for identifiers)",
                    e.to_string().lines().last().unwrap_or("bad pattern")
                ),
            )
        })?;
    let limit = count.or(max).expect("checked in resolve_op");
    let mut n = 0;
    for m in re.find_iter(text) {
        if m.is_empty() {
            return Err(err("empty_regex_match", "regex must consume text".into()));
        }
        if crlf
            && ((m.start() > 0
                && text[..m.start()].ends_with('\r')
                && text[m.start()..].starts_with('\n'))
                || (text[..m.end()].ends_with('\r') && text[m.end()..].starts_with('\n')))
        {
            return Err(err(
                "split_crlf",
                "regex may not split a CRLF terminator".into(),
            ));
        }
        n += 1;
        if n > limit {
            break;
        }
    }
    if n == 0 || n > limit || count.is_some_and(|expected| n != expected) {
        let mut e = err(
            "count_mismatch",
            format!(
                "expected {} matches; observed {}{}",
                if count.is_some() {
                    limit.to_string()
                } else if limit == usize::MAX {
                    "at least 1".to_string()
                } else {
                    format!("1..={limit}")
                },
                if n > limit { "at least " } else { "" },
                n
            ),
        );
        e.expected = count;
        // When the upper bound was exceeded the scan stopped, so there is no exact count.
        e.actual = (n <= limit).then_some(n);
        return Err(e);
    }
    let replacement = if crlf && !replacement.contains('\r') {
        replacement.replace('\n', "\r\n")
    } else {
        replacement.to_owned()
    };
    let next = re.replace_all(text, regex::NoExpand(&replacement));
    if next == text {
        return Err(err("empty_or_noop", "regex did not change the file".into()));
    }
    Ok((next.into_owned(), n))
}

/// Most workers at once. It bounds the threads, and how many files are read and staged together.
const IO_WORKERS: usize = 4;
/// Below this many files, staging stays on the calling thread: a few small reads are cheaper than
/// starting the worker pool.
const PARALLEL_STAGE_MIN: usize = 4;

/// Stages every group in request order. A large batch runs in at most `IO_WORKERS` chunks.
/// Set to 1 to stage on the calling thread at any size: an off switch for the parallel path, used
/// to split a regression between the two paths during a benchmark run.
const SERIAL_ENV: &str = "BATCHX_SERIAL_STAGE";

fn stage_all(groups: &[Group]) -> Vec<Result<Staged, Vec<OpError>>> {
    let serial = std::env::var_os(SERIAL_ENV).is_some_and(|v| v == "1");
    if serial || groups.len() < PARALLEL_STAGE_MIN {
        return groups.iter().map(stage).collect();
    }
    groups
        .par_chunks(groups.len().div_ceil(IO_WORKERS))
        .map(|chunk| chunk.iter().map(stage).collect::<Vec<_>>())
        .collect::<Vec<_>>()
        .into_iter()
        .flatten()
        .collect()
}

fn stage(g: &Group) -> Result<Staged, Vec<OpError>> {
    if let Some(content) = &g.create {
        return Ok(Staged {
            path: g.path.clone(),
            rel: g.rel.clone(),
            original: Vec::new(),
            updated: Some(content.clone()),
            mode: None,
            replacements: 0,
            crlf: is_pure_crlf(content),
            notes: Vec::new(),
            source: None,
        });
    }
    let read_error = |e: io::Error| {
        vec![
            if g.if_match.is_some() && e.kind() == io::ErrorKind::NotFound {
                stale_file(&g.rel)
            } else {
                file_error(&g.rel, "read_error", Some(e.to_string()))
            },
        ]
    };
    let mut file = file_lock::open(&g.path).map_err(read_error)?;
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() {
        return Err(vec![file_error(&g.rel, "not_a_file", None)]);
    }
    let (identity, aliases) = file_lock::info(&file, &metadata).map_err(read_error)?;
    #[cfg(windows)]
    if metadata.permissions().readonly() {
        return Err(vec![file_error(
            &g.rel,
            "readonly_file",
            Some("Windows cannot atomically replace a read-only file".into()),
        )]);
    }
    if aliases {
        return Err(vec![file_error(
            &g.rel,
            "hardlinked_file",
            Some(
                "atomic rename would break a hard link; batchx leaves all aliases untouched".into(),
            ),
        )]);
    }
    let mut original = Vec::new();
    file.read_to_end(&mut original).map_err(read_error)?;
    if g.if_match
        .as_deref()
        .is_some_and(|tag| snapshot::tag(&original) != tag)
    {
        return Err(vec![stale_file(&g.rel)]);
    }
    if looks_binary(&original) {
        return Err(vec![file_error(&g.rel, "binary_file", None)]);
    }
    let text = std::str::from_utf8(&original).map_err(|_| {
        vec![file_error(
            &g.rel,
            "not_utf8",
            Some("use the Python path with an explicit encoding".into()),
        )]
    })?;
    let crlf = is_pure_crlf(text);

    // Borrows the bytes until an op rewrites the text, so an unchanged file is never copied.
    let mut cur = Cow::Borrowed(text);
    let mut errs = Vec::new();
    let mut replacements = 0;
    let resolved: Vec<_> = g.ops.iter().map(resolve_op).collect();
    // Hashline ops address the probed snapshot, so they resolve together against it, first, and
    // in any listed order. The remaining ops then run in order on the result.
    let hash_ops: Vec<crate::hashline::Op> = resolved
        .iter()
        .enumerate()
        .filter_map(|(index, r)| match r {
            Ok(Resolved::Hash { from, to, action }) => Some(crate::hashline::Op {
                index,
                from: from.clone(),
                to: to.clone(),
                action: action.clone(),
            }),
            _ => None,
        })
        .collect();
    if g.if_match.is_none() {
        errs.extend(hash_ops.iter().map(|h| OpError {
            op: Some(h.index),
            ..file_error(
                &g.rel,
                "hashline_requires_snapshot",
                Some("copy the file's `if_match` from the same probe as the tags".into()),
            )
        }));
    } else if !hash_ops.is_empty() {
        match crate::hashline::edit(&cur, crlf, &hash_ops) {
            Ok((next, applied)) => {
                cur = Cow::Owned(next);
                replacements += applied;
            }
            Err(failures) => errs.extend(failures.into_iter().map(|f| OpError {
                op: Some(f.op),
                matches_at: f.matches_at,
                ..file_error(&g.rel, f.kind, Some(f.hint))
            })),
        }
    }
    let mut notes = Vec::new();
    for (i, (op, resolved)) in g.ops.iter().zip(resolved).enumerate() {
        let expect: Expect;
        let (old_raw, new_raw) = match resolved {
            Ok(Resolved::Anchor {
                old,
                new,
                expect: wanted,
            }) => {
                expect = wanted;
                (old, new)
            }
            Ok(Resolved::Range {
                from,
                to,
                new,
                lines,
            }) => {
                match apply_range(&cur, crlf, &from, &to, &new, lines) {
                    Ok((next, note)) => {
                        cur = Cow::Owned(next);
                        replacements += 1;
                        notes.extend(note.map(|n| format!("{}: {n}", g.rel)));
                    }
                    Err(mut e) => {
                        e.file = g.rel.clone();
                        e.op = Some(i);
                        errs.push(e);
                    }
                }
                continue;
            }
            Ok(Resolved::Hash { .. }) => continue,
            Ok(Resolved::Regex {
                pattern,
                replacement,
                count,
                max,
            }) => {
                match regex_replace(&cur, crlf, &pattern, &replacement, count, max) {
                    Ok((next, n)) => {
                        cur = Cow::Owned(next);
                        replacements += n;
                    }
                    Err(mut e) => {
                        e.file = g.rel.clone();
                        e.op = Some(i);
                        errs.push(*e);
                    }
                }
                continue;
            }
            Ok(Resolved::Json(jop)) => {
                match crate::config_edit::apply(
                    g.rename.as_deref().unwrap_or(&g.path),
                    &cur,
                    crlf,
                    &jop,
                ) {
                    Ok(next) => {
                        cur = Cow::Owned(next);
                        replacements += 1;
                    }
                    Err(je) => errs.push(OpError {
                        op: Some(i),
                        kind: je.kind.into(),
                        hint: Some(je.hint),
                        ..file_error(&g.rel, "", None)
                    }),
                }
                continue;
            }
            Err(hint) => {
                errs.push(OpError {
                    op: Some(i),
                    kind: "bad_op".into(),
                    hint: Some(hint.into()),
                    ..file_error(&g.rel, "", None)
                });
                continue;
            }
        };
        if old_raw.is_empty() || old_raw == new_raw || expect == Expect::Exactly(0) {
            // Say which of the three it is: a generic message did not stop agents resending old == new.
            let hint = if old_raw.is_empty() {
                "old is empty: send the exact text to change, or use before/after to insert"
            } else if old_raw == new_raw {
                "old and new are identical, so nothing would change: send the new text you intend, or drop this op"
            } else {
                "count 0 matches nothing: use count >= 1"
            };
            errs.push(OpError {
                op: Some(i),
                kind: "empty_or_noop".into(),
                hint: Some(hint.into()),
                ..file_error(&g.rel, "", None)
            });
            continue;
        }
        // An LF-authored anchor on a CRLF file: adapt both sides so the file keeps its line endings.
        let (old, new) = if crlf && !old_raw.contains('\r') && !new_raw.contains('\r') {
            (old_raw.replace('\n', "\r\n"), new_raw.replace('\n', "\r\n"))
        } else {
            (old_raw.clone(), new_raw)
        };
        let positions = match literal_positions(&cur, &old, "old", 0) {
            Ok(positions) => positions,
            Err(mut error) => {
                error.file = g.rel.clone();
                error.op = Some(i);
                errs.push(*error);
                continue;
            }
        };
        if !expect.allows(positions.len()) {
            let mut e = OpError {
                op: Some(i),
                kind: "count_mismatch".into(),
                expected: match expect {
                    Expect::Exactly(n) => Some(n),
                    _ => None,
                },
                actual: Some(positions.len()),
                anchor_head: Some(head(&old_raw, 80)),
                ..file_error(&g.rel, "", None)
            };
            if positions.is_empty() {
                diagnose_missing(&cur, &old, &mut e);
            } else {
                e.matches_at = positions.iter().map(|p| line_of(&cur, *p)).collect();
                let found = positions.len();
                e.hint = Some(match expect {
                    Expect::Exactly(n) if found > n => format!(
                        "matches {found} places, not {n}: widen the anchor, set `count: {found}`, or `count: \"all\"` to change every match (`word: true` for a whole-word rename)"
                    ),
                    Expect::Exactly(n) => format!("matches {found} places, fewer than `count: {n}`"),
                    Expect::AtMost(m) => format!("matches {found} places, more than `max_matches: {m}`"),
                    Expect::All => "no match".to_string(),
                });
            }
            errs.push(e);
            continue;
        }
        if op.whole_line {
            let start = positions[0];
            let rest = &cur[start + old.len()..];
            if !(start == 0 || cur[..start].ends_with('\n'))
                || !(rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n"))
            {
                errs.push(OpError {
                    op: Some(i),
                    ..file_error(
                        &g.rel,
                        "partial_line",
                        Some("`below` requires the complete line including indentation".into()),
                    )
                });
                continue;
            }
        }
        cur = Cow::Owned(splice_at(&cur, &positions, old.len(), &new));
        replacements += positions.len();
    }

    if cur.contains('\0') {
        errs.push(file_error(
            &g.rel,
            "binary_content",
            Some("an edit may not introduce a NUL byte".into()),
        ));
    }
    if errs.is_empty() {
        let updated = (!g.delete).then(|| cur.into_owned());
        Ok(Staged {
            path: g.path.clone(),
            rel: g.rel.clone(),
            original,
            updated,
            mode: None,
            replacements,
            crlf,
            notes,
            source: Some(Source {
                file,
                metadata,
                identity,
            }),
        })
    } else {
        Err(errs)
    }
}

/// A range longer than this is reported back in `notes`, so a block that ran further than the
/// agent expected is visible.
const UNCHECKED_RANGE_MAX_LINES: usize = 40;
/// Candidate end lines named in a range error.
const RANGE_CANDIDATES_SHOWN: usize = 6;

/// Replace the span from the single `from` match through a `to` after it with `new`.
///
/// Every `to` after `from` is a candidate end. With `lines`, the candidate whose span covers
/// exactly that many lines is the one meant: a closer like `}` that also occurs earlier no longer
/// ends the range early, and a wrong count is refused instead of leaving half a block behind.
/// Without `lines`, `to` must occur exactly once after `from`, whatever the span. A `lines` that is
/// off by a few is accepted when only one candidate end is that close, and the note says so.
#[allow(clippy::result_large_err)] // an error is built once per failed op, never on a hot path
fn apply_range(
    text: &str,
    crlf: bool,
    from_raw: &str,
    to_raw: &str,
    new_raw: &str,
    lines: Option<usize>,
) -> Result<(String, Option<String>), OpError> {
    let err = |kind: &str, hint: String| OpError {
        kind: kind.into(),
        hint: Some(hint),
        ..Default::default()
    };
    if from_raw.is_empty() || to_raw.is_empty() {
        return Err(err(
            "empty_or_noop",
            "`from` and `to` must be non-empty".into(),
        ));
    }
    let adapt = crlf && ![from_raw, to_raw, new_raw].iter().any(|s| s.contains('\r'));
    let fix = |s: &str| {
        if adapt {
            s.replace('\n', "\r\n")
        } else {
            s.to_string()
        }
    };
    let (from, to, new) = (fix(from_raw), fix(to_raw), fix(new_raw));

    let found = literal_positions(text, &from, "from", 0).map_err(|e| *e)?;
    if found.len() != 1 {
        let mut e = OpError {
            kind: "count_mismatch".into(),
            expected: Some(1),
            actual: Some(found.len()),
            anchor_head: Some(head(from_raw, 80)),
            ..Default::default()
        };
        if found.is_empty() {
            diagnose_missing(text, &from, &mut e);
        } else {
            e.matches_at = found.iter().map(|p| line_of(text, *p)).collect();
            e.hint = Some("`from` matches more than once: widen it until it is unique".into());
        }
        return Err(e);
    }
    let start = found[0];
    let after_from = start + from.len();
    let first = line_of(text, start);

    // Every `to` after `from`: (end byte, line the match ends on). Lines are counted
    // incrementally so a closer like `}` that occurs thousands of times stays linear.
    let mut ends: Vec<(usize, usize)> = Vec::new();
    let (mut cursor, mut cursor_line) = (start, first);
    for off in literal_positions(text, &to, "to", after_from).map_err(|e| *e)? {
        let end = off + to.len();
        let last_byte = end - 1;
        cursor_line += text.as_bytes()[cursor..last_byte]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
        cursor = last_byte;
        ends.push((end, cursor_line));
    }
    if ends.is_empty() {
        return Err(OpError {
            matches_at: vec![first],
            missing_line: Some(head(to_raw.trim(), 120)),
            ..err(
                "range_to_not_found",
                "`to` does not occur after `from`: the range runs forward only".into(),
            )
        });
    }
    let span = |last: usize| last - first + 1;
    let listed = || {
        let shown: Vec<String> = ends
            .iter()
            .take(RANGE_CANDIDATES_SHOWN)
            .map(|(_, l)| format!("line {l} ({} lines)", span(*l)))
            .collect();
        let more = ends.len().saturating_sub(RANGE_CANDIDATES_SHOWN);
        format!(
            "{}{}",
            shown.join(", "),
            if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            }
        )
    };
    let candidate_lines = || -> Vec<usize> {
        ends.iter()
            .take(RANGE_CANDIDATES_SHOWN)
            .map(|(_, l)| *l)
            .collect()
    };

    let (end, note) = match lines {
        Some(n) => {
            let hits: Vec<&(usize, usize)> = ends.iter().filter(|(_, l)| span(*l) == n).collect();
            match hits.as_slice() {
                [hit] => (hit.0, None),
                [] => {
                    // A unique `to` already pins the block, and a miscounted `lines` should not
                    // cost a rewrite of the payload: take the only candidate within a small
                    // tolerance and say so.
                    let tolerance = (n / 10).max(2);
                    let near: Vec<&(usize, usize)> = if ends.len() == 1 {
                        ends.iter().collect()
                    } else {
                        ends.iter()
                            .filter(|(_, l)| span(*l).abs_diff(n) <= tolerance)
                            .collect()
                    };
                    if let [only] = near.as_slice() {
                        (
                            only.0,
                            Some(format!(
                                "range at line {first} replaced {} lines, not the {n} given",
                                span(only.1)
                            )),
                        )
                    } else {
                        let hint = if ends.len() == 1 {
                            format!(
                                "`from` is at line {first}, `to` ends at line {}: {} lines; fix `lines` or tighten `from`/`to`",
                                ends[0].1,
                                span(ends[0].1)
                            )
                        } else {
                            format!(
                                "`from` is at line {first}; `to` occurs {} times after it, ending at {}: none spans {n} lines; set `lines` to the span you mean or widen `to` until it occurs once",
                                ends.len(),
                                listed()
                            )
                        };
                        return Err(OpError {
                            expected: Some(n),
                            actual: Some(span(ends[0].1)),
                            matches_at: candidate_lines(),
                            ..err("range_lines_mismatch", hint)
                        });
                    }
                }
                _ => {
                    return Err(OpError {
                        matches_at: vec![hits[0].1],
                        ..err(
                            "range_to_ambiguous",
                            "`to` occurs twice on the line the range would end on: widen `to` until it occurs once".into(),
                        )
                    });
                }
            }
        }
        // A `to` that occurs once after `from` is the block's end, however long it is. A long
        // block is reported back so an overrun is visible.
        None => match ends.as_slice() {
            [(end, last)] => (
                *end,
                (span(*last) > UNCHECKED_RANGE_MAX_LINES)
                    .then(|| format!("range at line {first} replaced {} lines", span(*last))),
            ),
            _ => {
                return Err(OpError {
                    actual: Some(ends.len()),
                    matches_at: candidate_lines(),
                    ..err(
                        "range_to_ambiguous",
                        format!(
                            "`from` is at line {first}; `to` occurs {} times after it, ending at {}: pass `lines` with the span you mean, or widen `to` until it occurs once",
                            ends.len(),
                            listed()
                        ),
                    )
                });
            }
        },
    };
    if text[start..end] == *new.as_str() {
        return Err(err(
            "empty_or_noop",
            "the range already equals `new`".into(),
        ));
    }
    Ok((format!("{}{}{}", &text[..start], new, &text[end..]), note))
}

fn diagnose_missing(text: &str, old: &str, e: &mut OpError) {
    let lines: Vec<&str> = old.lines().collect();
    let Some(j) = lines
        .iter()
        .position(|l| !l.trim().is_empty() && !text.contains(*l))
    else {
        e.hint = Some(
            "every anchor line exists but not together: check blank lines, indentation, or an earlier op's edit"
                .into(),
        );
        return;
    };
    e.missing_line = Some(head(lines[j].trim(), 120));
    e.anchor_head = None;
    e.nearest = nearest_line(text, &lines, j);
    e.hint = Some(if e.nearest.is_some() {
        "anchor line not found: see `nearest` (line numbers follow earlier ops in this file)".into()
    } else {
        "anchor line not found and nothing close enough to guess: re-probe the window".into()
    });
}

/// A line with whitespace runs collapsed to one space, remembering where each kept char came from
/// so a match can be shown as the real, copy-pasteable text.
struct Squashed {
    chars: Vec<char>,
    map: Vec<usize>,
}

fn squash(s: &str) -> Squashed {
    let mut chars = Vec::new();
    let mut map = Vec::new();
    let mut pending_space: Option<usize> = None;
    for (i, c) in s.chars().enumerate() {
        if c.is_whitespace() {
            if !chars.is_empty() && pending_space.is_none() {
                pending_space = Some(i);
            }
        } else {
            if let Some(p) = pending_space.take() {
                chars.push(' ');
                map.push(p);
            }
            chars.push(c);
            map.push(i);
        }
    }
    Squashed { chars, map }
}

fn nearest_line(text: &str, lines: &[&str], j: usize) -> Option<Nearest> {
    let target = squash(lines[j]);
    let content = target.chars.iter().filter(|c| !c.is_whitespace()).count();
    if content < HINT_MIN_CONTENT {
        return None;
    }
    let tstr: String = target.chars.iter().collect();
    let tlen = target.chars.len();
    let flat_of = |l: &str| -> String { squash(l).chars.iter().collect() };
    let prev = j
        .checked_sub(1)
        .map(|k| flat_of(lines[k]))
        .filter(|s| !s.is_empty());
    let next = lines
        .get(j + 1)
        .map(|l| flat_of(l))
        .filter(|s| !s.is_empty());

    let hay: Vec<(&str, Squashed)> = text.lines().map(|l| (l, squash(l))).collect();
    let flat: Vec<String> = hay.iter().map(|(_, s)| s.chars.iter().collect()).collect();

    // (score with context bonus, raw ratio, 1-based line, text to show)
    let mut scored: Vec<(f32, f32, usize, String)> = Vec::new();
    for (i, (orig, sq)) in hay.iter().enumerate() {
        let clen = sq.chars.len();
        if clen == 0 || clen * 3 < tlen || clen > 4000 {
            continue;
        }
        let (ratio, s, e) = similarity(&tstr, &sq.chars, tlen);
        if ratio < HINT_MIN_RATIO {
            continue;
        }
        let mut score = ratio;
        if prev.as_ref().is_some_and(|p| i > 0 && flat[i - 1] == *p) {
            score += CONTEXT_BONUS;
        }
        if next.as_ref().is_some_and(|n| flat.get(i + 1) == Some(n)) {
            score += CONTEXT_BONUS;
        }
        scored.push((score, ratio, i + 1, show(orig, sq, s, e)));
    }
    let best = scored.iter().map(|s| s.0).reduce(f32::max)?;
    let mut top = scored.into_iter().filter(|s| best - s.0 <= TIE_EPS);
    let (_, ratio, line, text) = top.next()?;
    Some(Nearest {
        line,
        text,
        ratio: (f64::from(ratio) * 100.0).round() / 100.0,
        also_at: top.map(|s| s.2).take(ALSO_AT_MAX).collect(),
    })
}

/// Similarity of `target` to `cand` plus the matched char range in `cand`. An anchor is often a
/// fragment of a long line (markdown, JSX), so a candidate much longer than the target is scored
/// by its best target-sized window.
fn similarity(target: &str, cand: &[char], tlen: usize) -> (f32, usize, usize) {
    if cand.len() <= tlen * 2 {
        let s: String = cand.iter().collect();
        return (
            TextDiff::from_chars(target, s.as_str()).ratio(),
            0,
            cand.len(),
        );
    }
    let step = (tlen / 4).max(1);
    let mut best = (0.0f32, 0usize, 0usize);
    let mut start = 0;
    loop {
        let end = (start + tlen + tlen / 4).min(cand.len());
        let window: String = cand[start..end].iter().collect();
        let r = TextDiff::from_chars(target, window.as_str()).ratio();
        if r > best.0 {
            best = (r, start, end);
        }
        if end == cand.len() {
            break;
        }
        start += step;
    }
    best
}

/// The real text of squashed range `s..e`, ellipsised where it is part of a longer line.
fn show(line: &str, sq: &Squashed, s: usize, e: usize) -> String {
    let orig: Vec<char> = line.chars().collect();
    let mut out: String = orig[sq.map[s]..=sq.map[e - 1]].iter().collect();
    if s > 0 {
        out.insert(0, '…');
    }
    if e < sq.chars.len() {
        out.push('…');
    }
    head(&out, 200)
}

/// What the written files hold now, read back after verify (a formatter may have rewritten them).
#[derive(Default)]
struct After {
    tags: serde_json::Map<String, serde_json::Value>,
    lines: serde_json::Map<String, serde_json::Value>,
    omitted: usize,
    truncated: bool,
}

/// Each surviving file's whole-file `if_match`, and with `with_lines` the tagged lines around what
/// changed, so the agent can chain another edit without probing again.
fn after_state(staged: &[Staged], with_lines: bool) -> After {
    let live: Vec<&Staged> = staged.iter().filter(|s| s.updated.is_some()).collect();
    let mut after = After::default();
    if live.len() > AFTER_FILES_MAX {
        after.omitted = live.len();
        return after;
    }
    let mut budget = AFTER_LINES_BUDGET;
    for s in live {
        let Ok(bytes) = fs::read(&s.path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        after
            .tags
            .insert(s.rel.clone(), snapshot::tag(&bytes).into());
        if !with_lines {
            continue;
        }
        let before = String::from_utf8_lossy(&s.original);
        let ranges = crate::hashline::changed_ranges(&before, text, AFTER_CONTEXT);
        let (block, cut) = crate::hashline::tagged_windows(text, &ranges, budget, AFTER_LINE_CHARS);
        budget = budget.saturating_sub(block.len());
        after.truncated |= cut;
        if !block.is_empty() {
            after.lines.insert(s.rel.clone(), block.into());
        }
    }
    after
}

fn render_diffs(staged: &[Staged]) -> String {
    let mut out = String::new();
    for s in staged {
        let before = String::from_utf8_lossy(&s.original);
        let diff = TextDiff::from_lines(before.as_ref(), s.updated.as_deref().unwrap_or_default());
        let a = if s.created() {
            "/dev/null".into()
        } else {
            format!("a/{}", s.rel)
        };
        let b = if s.updated.is_none() {
            "/dev/null".into()
        } else {
            format!("b/{}", s.rel)
        };
        out.push_str(
            &diff
                .unified_diff()
                .context_radius(3)
                .header(&a, &b)
                .to_string(),
        );
    }
    let (mut capped, cut) = cap_bytes(&out, DIFF_BUDGET);
    if cut {
        capped.push_str("\n[diff truncated]\n");
    }
    capped
}

#[derive(Default)]
struct Written {
    // Held with the source handles until verification/rollback ends: a rename publishes a
    // different inode, so a lock on the old inode alone cannot exclude new openers.
    files: Vec<Option<File>>,
    created_dirs: Vec<PathBuf>,
}

enum WriteFail {
    Changed(Vec<OpError>),
    Io { written: Written, error: String },
}

fn lock_sources(staged: &[Staged]) -> Result<(), WriteFail> {
    let mut sources: Vec<_> = staged
        .iter()
        .filter_map(|s| Some((s, s.source.as_ref()?)))
        .collect();
    sources.sort_unstable_by_key(|(_, source)| source.identity);
    let errors: Vec<_> = sources
        .into_iter()
        .filter_map(|(s, source)| {
            let error = file_lock::exclusive(&source.file).err()?;
            let (kind, hint) = if error.kind() == io::ErrorKind::WouldBlock {
                (
                    "file_busy",
                    "another apply is holding this file; re-probe and retry".into(),
                )
            } else {
                ("lock_error", error.to_string())
            };
            Some(file_error(&s.rel, kind, Some(hint)))
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(WriteFail::Changed(errors))
    }
}

fn same_file(file: &File, expected: &Metadata, id: (u64, u64)) -> bool {
    file.metadata().is_ok_and(|m| {
        m.is_file()
            && m.permissions() == expected.permissions()
            && file_lock::info(file, &m).is_ok_and(|(actual, aliases)| actual == id && !aliases)
    })
}

fn path_matches(path: &Path, expected: &Metadata, id: (u64, u64)) -> bool {
    file_lock::open(path).is_ok_and(|f| same_file(&f, expected, id))
}

fn file_matches(path: &Path, expected: &Metadata, id: (u64, u64), bytes: &[u8]) -> bool {
    let Ok(mut file) = file_lock::open(path) else {
        return false;
    };
    same_file(&file, expected, id)
        && same_bytes(&mut file, bytes)
        && path_matches(path, expected, id)
}

/// Whether `file` holds exactly `bytes`. It reads in fixed chunks, so the check before a write
/// never holds a second copy of the whole file in memory.
fn same_bytes(file: &mut File, bytes: &[u8]) -> bool {
    let mut chunk = [0u8; 16 * 1024];
    let mut seen = 0;
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return seen == bytes.len(),
            Ok(n) => {
                if bytes.get(seen..seen + n) != Some(&chunk[..n]) {
                    return false;
                }
                seen += n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

#[cfg(unix)]
fn new_file_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn new_file_mode(_: &Path) -> std::io::Result<()> {
    Ok(())
}

fn prepare_temp(s: &Staged, durable: bool) -> io::Result<Option<tempfile::NamedTempFile>> {
    let Some(updated) = &s.updated else {
        return Ok(None);
    };
    let parent = s.path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".batchx-")
        .tempfile_in(parent)?;
    tmp.write_all(updated.as_bytes())?;
    if let Some(mode) = s.mode {
        let own = tmp.as_file().metadata()?.permissions();
        tmp.as_file()
            .set_permissions(crate::journal::permissions(&own, mode))?;
    } else if let Some(source) = &s.source {
        tmp.as_file()
            .set_permissions(source.metadata.permissions())?;
    } else {
        new_file_mode(tmp.path())?;
    }
    file_lock::exclusive(tmp.as_file())?;
    if durable {
        tmp.as_file().sync_all()?;
    }
    Ok(Some(tmp))
}

fn changed_files(root: &Path, staged: &[Staged]) -> Vec<OpError> {
    staged
        .iter()
        .filter(|s| {
            if let Some(source) = &s.source {
                resolve_in_root(root, &s.path).as_ref() != Ok(&s.path)
                    || !file_matches(&s.path, &source.metadata, source.identity, &s.original)
            } else {
                !path_still_new(root, &s.path)
            }
        })
        .map(changed_on_disk)
        .collect()
}

fn changed_on_disk(s: &Staged) -> OpError {
    file_error(
        &s.rel,
        "changed_on_disk",
        Some("file changed after it was read; re-probe and rerun".into()),
    )
}

fn path_still_new(root: &Path, path: &Path) -> bool {
    resolve_new_in_root(root, path).as_deref() == Ok(path)
        && fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn write_all(root: &Path, staged: &[Staged], durable: bool) -> Result<Written, WriteFail> {
    lock_sources(staged)?;
    // Check containment before creating any directories or opening temp files. The full
    // byte comparison runs later, after all temporary files are ready.
    let moved: Vec<_> = staged
        .iter()
        .filter(|s| {
            s.source.as_ref().map_or_else(
                || !path_still_new(root, &s.path),
                |source| {
                    resolve_in_root(root, &s.path).as_ref() != Ok(&s.path)
                        || !path_matches(&s.path, &source.metadata, source.identity)
                },
            )
        })
        .map(changed_on_disk)
        .collect();
    if !moved.is_empty() {
        return Err(WriteFail::Changed(moved));
    }
    let mut new_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for s in staged.iter().filter(|s| s.created()) {
        let mut p = s.path.parent();
        while let Some(d) = p {
            if d.exists() {
                break;
            }
            new_dirs.insert(d.to_path_buf());
            p = d.parent();
        }
    }
    let mut written = Written::default();
    for d in new_dirs {
        match fs::create_dir(&d) {
            Ok(()) => written.created_dirs.push(d),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) => {}
            Err(e) => {
                return Err(WriteFail::Io {
                    written,
                    error: e.to_string(),
                })
            }
        }
    }

    // Bound I/O fanout; no rename starts until every temporary file is ready.
    let prepared: io::Result<Vec<_>> = if staged.len() >= 32 {
        staged
            .par_chunks(staged.len().div_ceil(IO_WORKERS))
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|s| prepare_temp(s, durable))
                    .collect::<io::Result<Vec<_>>>()
            })
            .collect::<io::Result<Vec<_>>>()
            .map(|chunks| chunks.into_iter().flatten().collect())
    } else {
        staged.iter().map(|s| prepare_temp(s, durable)).collect()
    };
    let prepared = match prepared {
        Ok(files) => files,
        Err(error) => {
            return Err(WriteFail::Io {
                written,
                error: error.to_string(),
            })
        }
    };
    let changed = changed_files(root, staged);
    if !changed.is_empty() {
        drop(prepared);
        remove_empty_dirs(&written.created_dirs);
        return Err(WriteFail::Changed(changed));
    }
    for (tmp, s) in prepared.into_iter().zip(staged) {
        let landed = match tmp {
            Some(tmp) => file_lock::publish(tmp, &s.path, !s.created()).map(Some),
            None => file_lock::remove(&s.path).map(|()| None),
        };
        match landed {
            Ok(file) => written.files.push(file),
            Err(e) => {
                return Err(WriteFail::Io {
                    written,
                    error: e.to_string(),
                })
            }
        }
    }
    if durable {
        // Make the renames themselves survive a power cut. Not every platform can open a directory.
        let dirs: BTreeSet<&Path> = staged.iter().filter_map(|s| s.path.parent()).collect();
        for d in dirs {
            if let Ok(f) = fs::File::open(d) {
                let _ = f.sync_all();
            }
        }
    }
    Ok(written)
}

struct Reverted {
    restored: usize,
    /// Files left as they are: something else changed them after batchx wrote them.
    kept: Vec<String>,
}

fn restore(s: &Staged, permissions: fs::Permissions, missing: bool) -> io::Result<File> {
    let parent = s.path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".batchx-")
        .tempfile_in(parent)?;
    tmp.write_all(&s.original)?;
    tmp.as_file().set_permissions(permissions)?;
    file_lock::exclusive(tmp.as_file())?;
    file_lock::publish(tmp, &s.path, !missing)
}

/// Put every file back to its original bytes (delete the ones batchx created, then the empty
/// directories it made). A file whose content is no longer what batchx wrote is left alone: a
/// verify command such as `prettier --write` or another agent changed it, and that work is not
/// ours to throw away.
fn revert(root: &Path, staged: &[Staged], written: &Written) -> Reverted {
    let mut restored = 0;
    let mut kept = Vec::new();
    let mut restored_locks = Vec::new();
    for (s, file) in staged.iter().zip(&written.files).rev() {
        let done = match (file, &s.updated, &s.source) {
            (Some(out), Some(text), source)
                if resolve_in_root(root, &s.path).as_deref() == Ok(&s.path)
                    && out.metadata().is_ok_and(|m| {
                        file_lock::info(out, &m).is_ok_and(|(id, aliases)| {
                            !aliases && file_matches(&s.path, &m, id, text.as_bytes())
                        })
                    }) =>
            {
                match source {
                    None => file_lock::remove(&s.path).is_ok(),
                    Some(source) => restore(s, source.metadata.permissions(), false)
                        .map(|f| restored_locks.push(f))
                        .is_ok(),
                }
            }
            (None, None, Some(source)) if path_still_new(root, &s.path) => {
                restore(s, source.metadata.permissions(), true)
                    .map(|f| restored_locks.push(f))
                    .is_ok()
            }
            _ => false,
        };
        if done {
            restored += 1;
        } else {
            kept.push(s.rel.clone());
        }
    }
    remove_empty_dirs(&written.created_dirs);
    kept.reverse();
    Reverted { restored, kept }
}

fn remove_empty_dirs(created_dirs: &[PathBuf]) {
    for d in created_dirs.iter().rev() {
        let _ = fs::remove_dir(d);
    }
}

fn run_verify(root: &Path, cmd: &str) -> Result<VerifyReport> {
    // A POSIX shell exits when `set` gets an option it lacks (dash before 0.5.12 has no pipefail,
    // and `2>/dev/null` does not stop that), so probe it in a subshell first. Stderr is merged
    // from the first line, so a syntax error in `cmd` is reported like any other output.
    let script = format!(
        "exec 2>&1\nif (set -o pipefail) 2>/dev/null; then set -o pipefail; fi\n{{ {cmd}\n}}"
    );
    let out = crate::verify::run(root, &script)
        .with_context(|| format!("failed to spawn verify command: {cmd}"))?;
    Ok(verify_report(out, cmd))
}

/// The report for one finished verify command: its exit status and the last lines of its output.
fn verify_report(out: crate::verify::Outcome, cmd: &str) -> VerifyReport {
    let text = String::from_utf8_lossy(&out.output);
    let lines: Vec<&str> = text.lines().collect();
    let shown_from = lines.len().saturating_sub(VERIFY_TAIL_LINES);
    let skipped = shown_from + out.dropped_lines;
    let mut tail: Vec<String> = Vec::new();
    if skipped > 0 {
        tail.push(format!("[{skipped} earlier lines omitted]"));
    }
    tail.extend(
        lines[shown_from..]
            .iter()
            .map(|l| head(l, VERIFY_LINE_CHARS)),
    );
    if let Some(limit) = out.timed_out {
        tail.push(format!(
            "[verify timed out after {}s and was killed; BATCHX_VERIFY_TIMEOUT_SECS changes the limit, 0 removes it]",
            limit.as_secs()
        ));
    }
    VerifyReport {
        cmd: (out.exit != Some(0)).then(|| cmd.to_string()),
        exit: out.exit,
        tail: tail.join("\n"),
    }
}

const TOUCHED: &str = "{touched}";

/// Runs an argv verify command without a shell. An item that is exactly `{touched}` becomes one
/// argument per written path. The report shows the command quoted the way a shell would print it.
fn run_verify_argv(root: &Path, argv: &[String], touched: &[String]) -> VerifyReport {
    let words: Vec<String> = argv
        .iter()
        .flat_map(|item| {
            if item == TOUCHED {
                touched.to_vec()
            } else {
                vec![item.clone()]
            }
        })
        .collect();
    let shown = words
        .iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ");
    match crate::verify::run_argv(root, &words) {
        Ok(out) => verify_report(out, &shown),
        Err(e) => VerifyReport {
            cmd: Some(shown.clone()),
            exit: None,
            tail: format!("failed to spawn verify command: {shown}: {e}"),
        },
    }
}

/// Rejects an argv `verify` that could not run, before anything is written.
fn check_verify(cmds: &[VerifyCmd]) -> Result<()> {
    for cmd in cmds {
        let VerifyCmd::Argv(argv) = cmd else {
            continue;
        };
        match argv.first() {
            None => bail!("argv `verify` needs a program name, e.g. cargo"),
            Some(program) if program == TOUCHED => {
                bail!("argv `verify` cannot use {{touched}} as its program")
            }
            Some(_) => {}
        }
        if argv
            .iter()
            .any(|item| item != TOUCHED && item.contains(TOUCHED))
        {
            bail!("argv `verify`: {{touched}} must be a whole item, not part of one");
        }
    }
    Ok(())
}

/// Argv form of a written path. A name starting with `-` gets `./`, as in the shell form.
fn arg_path(rel: &str) -> String {
    if rel.starts_with('-') {
        format!("./{rel}")
    } else {
        rel.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_apply_error_shows_a_shape_that_parses() {
        let mut out = Vec::new();
        let err = run(
            r#"{"edits":[{"file":"a.ts","ops":[{"old":"x","new":"y"}],"verify":["npm test"]}]}"#,
            &mut out,
        )
        .expect_err("verify inside an edit must fail to parse");
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown field `verify`"), "{msg}");
        let shape = msg.split("Valid shape: ").nth(1).expect("shape in message");
        serde_json::from_str::<ApplyRequest>(shape).expect("the shown shape must parse");
    }

    #[test]
    fn splice_at_matches_str_replace_for_every_literal_position() {
        let cases = [
            ("a-b-c", "-", "+"),
            ("abc", "abc", ""),
            ("x\r\ny\r\n", "\r\n", "\n"),
            ("héllo héllo", "héllo", "hi"),
            ("ab", "b", "bbb"),
            ("aXbX", "X", ""),
            ("start-mid-end", "start", "S"),
            ("end", "d", "D"),
        ];
        for (text, old, new) in cases {
            let Ok(positions) = literal_positions(text, old, "old", 0) else {
                panic!("{old:?} overlaps in {text:?}");
            };
            assert_eq!(
                splice_at(text, &positions, old.len(), new),
                text.replace(old, new),
                "{text:?} {old:?} -> {new:?}"
            );
        }
    }

    #[test]
    fn file_matches_compares_every_byte_across_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        // Larger than one 16 KiB chunk, so a difference past the first chunk is still seen.
        let body: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &body).unwrap();
        let file = file_lock::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let (id, _) = file_lock::info(&file, &meta).unwrap();
        assert!(file_matches(&path, &meta, id, &body));
        let mut flipped = body.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(!file_matches(&path, &meta, id, &flipped));
        assert!(!file_matches(&path, &meta, id, &body[..body.len() - 1]));
        let mut longer = body.clone();
        longer.push(0);
        assert!(!file_matches(&path, &meta, id, &longer));
        fs::write(&path, b"").unwrap();
        let file = file_lock::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let (id, _) = file_lock::info(&file, &meta).unwrap();
        assert!(file_matches(&path, &meta, id, b""));
        assert!(!file_matches(&path, &meta, id, b"x"));
    }

    #[test]
    fn stage_all_keeps_request_order_serial_and_parallel() {
        for n in [3usize, 9] {
            let groups: Vec<Group> = (0..n)
                .map(|i| Group {
                    path: PathBuf::from(format!("/nonexistent-batchx-{i}")),
                    rel: format!("f{i}"),
                    ops: Vec::new(),
                    origins: Vec::new(),
                    create: None,
                    if_match: None,
                    delete: false,
                    rename: None,
                })
                .collect();
            let files: Vec<String> = stage_all(&groups)
                .into_iter()
                .map(|r| r.err().expect("a missing file fails").remove(0).file)
                .collect();
            assert_eq!(files, (0..n).map(|i| format!("f{i}")).collect::<Vec<_>>());
        }
    }
}
