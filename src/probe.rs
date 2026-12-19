//! `batchx probe`: answer a whole question set (git state, dir listings, line windows, searches)
//! in one call, with per-line and total output caps and secret files redacted.

use crate::guard::{head, is_git_internal, is_secret_path, looks_binary, rel, resolve_in_root};
use crate::{hashline, outline, snapshot};
use anyhow::{Context, Result};
use ignore::{overrides::OverrideBuilder, WalkBuilder};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const EXAMPLE: &str = r#"
{
  "root": "/path/to/worktree",
  "max_line_chars": 200,
  "max_total_bytes": 16000,
  "git_status": true,
  "git_diff_stat": false,
  "git_diff": { "paths": ["apps/hr/src"], "context": 3, "max_lines": 200 },
  "hashlines": true,
  "ls": ["apps/hr/src/features/salary/utils"],
  "reads": [
    { "file": "apps/hr/src/features/salary/hooks/useTimesheet.ts", "start": 1335, "end": 1380 },
    { "file": "apps/hr/src/features/salary/hooks/useTimesheet.ts", "outline": true }
  ],
  "searches": [
    { "pattern": "buildQueryParams(", "path": "apps/hr/src/features/salary", "glob": "*.tsx", "context": 2, "limit": 20 },
    { "pattern": "format(Money|Date)", "literal": false, "files_only": true }
  ]
}
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeRequest {
    /// Defaults to the current directory, as `git` does.
    #[serde(default = "crate::guard::default_root")]
    root: PathBuf,
    #[serde(default = "d_line")]
    max_line_chars: usize,
    #[serde(default = "d_total")]
    max_total_bytes: usize,
    #[serde(default)]
    git_status: bool,
    #[serde(default)]
    git_diff_stat: bool,
    /// `true`, or `{paths, staged, context, max_lines}`: the working-tree diff, capped.
    #[serde(default)]
    git_diff: Option<serde_json::Value>,
    #[serde(default)]
    ls: Vec<PathBuf>,
    #[serde(default)]
    reads: Vec<ReadReq>,
    #[serde(default)]
    searches: Vec<SearchReq>,
    #[serde(default)]
    files: Vec<FilesReq>,
    #[serde(default)]
    hashlines: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadReq {
    file: PathBuf,
    start: Option<usize>,
    end: Option<usize>,
    /// Only the definition lines (functions, types, headings) of the window, not its text.
    #[serde(default)]
    outline: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesReq {
    glob: OneOrMany,
    path: Option<PathBuf>,
    #[serde(default)]
    hidden: bool,
    #[serde(default = "d_limit")]
    limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchReq {
    pattern: String,
    #[serde(default = "yes")]
    literal: bool,
    #[serde(default)]
    ignore_case: bool,
    path: Option<PathBuf>,
    glob: Option<OneOrMany>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    context: usize,
    #[serde(default = "d_limit")]
    limit: usize,
    #[serde(default)]
    files_only: bool,
}

fn d_line() -> usize {
    200
}
fn d_total() -> usize {
    16_000
}
fn d_limit() -> usize {
    30
}
fn yes() -> bool {
    true
}

const DEFAULT_READ_LINES: usize = 150;
const LS_CAP: usize = 80;
const GIT_CAP: usize = 40;

struct Out {
    buf: String,
    max_line: usize,
    max_total: usize,
    truncated: bool,
}

impl Out {
    fn line(&mut self, s: &str) {
        if self.truncated {
            return;
        }
        // Section headers carry the counts and paths the agent decides on: never cut them.
        let s = if s.starts_with("== ") {
            s.to_string()
        } else {
            head(s, self.max_line)
        };
        if self.buf.len() + s.len() + 1 > self.max_total {
            self.truncated = true;
            return;
        }
        self.buf.push_str(&s);
        self.buf.push('\n');
    }
}

#[derive(Serialize)]
pub struct ProbeResult {
    pub output: String,
    pub truncated: bool,
    pub max_total_bytes: usize,
}

impl ProbeResult {
    pub fn text(&self) -> String {
        if self.truncated {
            format!("{}[truncated: {} byte budget reached; narrow the probe or raise max_total_bytes]\n", self.output, self.max_total_bytes)
        } else {
            self.output.clone()
        }
    }
}

/// Shown with a probe parse error: agents guessed grep-style keys (`search`, `lines`, `glob` on the
/// wrong item) and the error only named the top-level fields. Must stay valid for `ProbeRequest`.
const SHAPE: &str = r#"{"reads":[{"file":"src/a.rs","start":1,"end":40}],"searches":[{"pattern":"fn main","literal":true}],"files":[{"glob":"**/*.rs","limit":50}],"ls":["src"]}"#;

pub fn collect(raw: &str) -> Result<ProbeResult> {
    let req: ProbeRequest = serde_json::from_str(raw)
        .map_err(|e| anyhow::anyhow!("invalid probe request JSON: {e}. Valid shape: {SHAPE}"))?;
    let root = crate::guard::resolve_root(&req.root)?;
    let mut out = Out {
        buf: String::new(),
        max_line: req.max_line_chars.max(20),
        max_total: req.max_total_bytes.max(500),
        truncated: false,
    };

    if req.git_status {
        git(
            &root,
            &["status", "--short"],
            "git status --short",
            &mut out,
        );
    }
    if req.git_diff_stat {
        git(&root, &["diff", "--stat"], "git diff --stat", &mut out);
    }
    match &req.git_diff {
        None | Some(serde_json::Value::Null | serde_json::Value::Bool(false)) => {}
        Some(serde_json::Value::Bool(true)) => git_diff(&root, &GitDiffOpts::default(), &mut out),
        Some(raw) => {
            let opts: GitDiffOpts = serde_json::from_value(raw.clone())
                .context("invalid git_diff: use true or {paths, staged, context, max_lines}")?;
            git_diff(&root, &opts, &mut out);
        }
    }
    for p in &req.ls {
        ls(&root, p, &mut out);
    }
    for listing in &req.files {
        files(&root, listing, &mut out);
    }
    for r in &req.reads {
        read(&root, r, req.hashlines, &mut out);
    }
    for s in &req.searches {
        search(&root, s, &mut out);
    }

    Ok(ProbeResult {
        output: out.buf,
        truncated: out.truncated,
        max_total_bytes: out.max_total,
    })
}

fn git(root: &Path, args: &[&str], label: &str, out: &mut Out) {
    out.line(&format!("== {label}"));
    match Command::new("git").arg("-C").arg(root).args(args).output() {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let lines: Vec<&str> = text.lines().collect();
            if lines.is_empty() {
                out.line("(clean)");
            }
            for l in lines.iter().take(GIT_CAP) {
                out.line(l);
            }
            if lines.len() > GIT_CAP {
                out.line(&format!("... (+{} more)", lines.len() - GIT_CAP));
            }
        }
        Ok(o) => out.line(&format!(
            "error: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => out.line(&format!("error: {e}")),
    }
}

fn ls(root: &Path, p: &Path, out: &mut Out) {
    let dir = match resolve_in_root(root, p) {
        Ok(d) if !is_git_internal(&d) => d,
        Ok(_) => return out.line("== ls: blocked_git_internal"),
        Err(kind) => return out.line(&format!("== ls {}: {kind}", p.display())),
    };
    let mut names: Vec<String> = match fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| {
                let mut n = e.file_name().to_string_lossy().into_owned();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    n.push('/');
                }
                n
            })
            .collect(),
        Err(e) => return out.line(&format!("== ls {}: {e}", rel(root, &dir))),
    };
    names.sort();
    out.line(&format!(
        "== ls {} ({} entries)",
        rel(root, &dir),
        names.len()
    ));
    for n in names.iter().take(LS_CAP) {
        out.line(n);
    }
    if names.len() > LS_CAP {
        out.line(&format!("... (+{} more)", names.len() - LS_CAP));
    }
}

fn read(root: &Path, r: &ReadReq, hashlines: bool, out: &mut Out) {
    let path = match resolve_in_root(root, &r.file) {
        Ok(p) => p,
        Err(kind) => return out.line(&format!("== read {}: {kind}", r.file.display())),
    };
    let shown = rel(root, &path);
    if is_git_internal(&path) {
        return out.line(&format!("== read {shown}: blocked_git_internal"));
    }
    if path.is_dir() {
        return out.line(&format!("== read {shown}: is a directory (use ls)"));
    }
    if is_secret_path(&r.file) || is_secret_path(&path) {
        let n = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        return out.line(&format!(
            "== read {shown}: [redacted secret file, exists, {n} bytes]"
        ));
    }
    if !path.is_file() {
        return out.line(&format!("== read {shown}: not a regular file"));
    }
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => return out.line(&format!("== read {shown}: {e}")),
    };
    if looks_binary(&bytes) {
        return out.line(&format!("== read {shown}: [binary, {} bytes]", bytes.len()));
    }
    let text = String::from_utf8_lossy(&bytes);
    let tag = match &text {
        std::borrow::Cow::Borrowed(_) => format!(" if_match={}", snapshot::tag(&bytes)),
        std::borrow::Cow::Owned(_) => String::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = r.start.unwrap_or(1).max(1);
    if start > total {
        return out.line(&format!(
            "== read {shown}: start {start} is past the end ({total} lines){tag}"
        ));
    }
    if r.outline {
        return outline(
            &path,
            &shown,
            &lines,
            (start, r.end),
            hashlines && !tag.is_empty(),
            &tag,
            out,
        );
    }
    let end = r
        .end
        .unwrap_or(start.saturating_add(DEFAULT_READ_LINES - 1))
        .clamp(start, total);
    out.line(&format!("== read {shown}:{start}-{end} (of {total}){tag}"));
    for (i, l) in lines.iter().enumerate().take(end).skip(start - 1) {
        if hashlines && !tag.is_empty() {
            out.line(&format!("{}|{l}", hashline::line_tag(i, l)));
        } else {
            out.line(&format!("{}:{l}", i + 1));
        }
    }
}

const DIFF_CONTEXT: usize = 3;
const DIFF_LINES: usize = 200;
const DIFF_PATHS_MAX: usize = 400;

/// `git_diff` as an object. Every field is optional; `true` means all defaults.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitDiffOpts {
    /// Limit the diff to these paths (relative to the root).
    #[serde(default)]
    paths: Vec<PathBuf>,
    /// Show the index against HEAD (`git diff --cached`) instead of the working tree.
    #[serde(default)]
    staged: bool,
    #[serde(default = "d_context")]
    context: usize,
    #[serde(default = "d_diff_lines")]
    max_lines: usize,
}

impl Default for GitDiffOpts {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            staged: false,
            context: DIFF_CONTEXT,
            max_lines: DIFF_LINES,
        }
    }
}

fn d_context() -> usize {
    DIFF_CONTEXT
}
fn d_diff_lines() -> usize {
    DIFF_LINES
}

fn git_bytes(root: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("--literal-pathspecs")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// Changed files git reports for `args`, secret files dropped (their names are counted, their
/// content never read), as `(kept, secret_skipped)`.
fn changed_names(
    root: &Path,
    args: &[&str],
    specs: &[String],
) -> Result<(Vec<String>, usize), String> {
    let mut full: Vec<String> = args.iter().map(ToString::to_string).collect();
    full.push("--".into());
    full.extend(specs.iter().cloned());
    let raw = git_bytes(root, &full)?;
    let (mut kept, mut secret) = (Vec::new(), 0);
    for name in String::from_utf8_lossy(&raw)
        .split('\0')
        .filter(|n| !n.is_empty())
    {
        if is_secret_path(&root.join(name)) {
            secret += 1;
        } else if !is_git_internal(Path::new(name)) {
            kept.push(name.to_string());
        }
    }
    Ok((kept, secret))
}

/// The agent's own changes, capped: `git diff` with secret files left out and `index` lines
/// dropped. Untracked files are not part of a diff, so they are only counted.
fn git_diff(root: &Path, o: &GitDiffOpts, out: &mut Out) {
    let label = if o.staged {
        "git diff --cached"
    } else {
        "git diff"
    };
    let mut specs = Vec::new();
    for p in &o.paths {
        let inside = if p.is_absolute() {
            p.strip_prefix(root).map(Path::to_path_buf).ok()
        } else {
            Some(p.clone())
        };
        match inside {
            Some(r)
                if !r.components().any(|c| matches!(c, Component::ParentDir))
                    && !is_git_internal(&r) =>
            {
                specs.push(r.to_string_lossy().replace('\\', "/"));
            }
            _ => {
                return out.line(&format!(
                    "== {label}: {} is not a path inside the root",
                    p.display()
                ))
            }
        }
    }
    let mut list = vec!["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff"];
    if o.staged {
        list.push("--cached");
    }
    let (names, secret) = match changed_names(root, &list, &specs) {
        Ok(found) => found,
        Err(e) => return out.line(&format!("== {label}: error: {e}")),
    };
    let untracked = if o.staged {
        0
    } else {
        changed_names(
            root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            &specs,
        )
        .map_or(0, |(kept, _)| kept.len())
    };
    let mut notes = String::new();
    if secret > 0 {
        notes.push_str(&format!(", {secret} secret files skipped"));
    }
    if untracked > 0 {
        notes.push_str(&format!(
            ", {untracked} untracked files not shown (see git_status)"
        ));
    }
    if names.is_empty() {
        return out.line(&format!("== {label} (clean{notes})"));
    }
    let shown_names = &names[..names.len().min(DIFF_PATHS_MAX)];
    let mut args: Vec<String> = [
        "diff",
        "--no-color",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    args.push(format!("-U{}", o.context));
    if o.staged {
        args.push("--cached".into());
    }
    args.push("--".into());
    args.extend(shown_names.iter().cloned());
    let text = match git_bytes(root, &args) {
        Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => return out.line(&format!("== {label}: error: {e}")),
    };
    let rows: Vec<&str> = text
        .lines()
        .filter(|l| !(l.starts_with("index ") && l.contains("..")))
        .collect();
    out.line(&format!(
        "== {label} ({} files, {} lines{notes})",
        names.len(),
        rows.len()
    ));
    for l in rows.iter().take(o.max_lines) {
        out.line(l);
    }
    if rows.len() > o.max_lines {
        out.line(&format!(
            "... (+{} more lines; narrow with git_diff.paths or raise max_lines)",
            rows.len() - o.max_lines
        ));
    }
}

const OUTLINE_CAP: usize = 300;

/// Definition lines only (see `outline`), with the same tag format as a line read.
fn outline(
    path: &Path,
    shown: &str,
    lines: &[&str],
    window: (usize, Option<usize>),
    tagged: bool,
    snapshot_tag: &str,
    out: &mut Out,
) {
    let total = lines.len();
    let Some(defs) = outline::definitions(path, lines) else {
        return out.line(&format!(
            "== outline {shown}: no outline rules for this file type ({}); read a line window instead",
            outline::SUPPORTED
        ));
    };
    let start = window.0;
    let end = window.1.unwrap_or(total).clamp(start, total);
    let picked: Vec<usize> = defs
        .into_iter()
        .filter(|i| (start - 1..end).contains(i))
        .collect();
    out.line(&format!(
        "== outline {shown}:{start}-{end} (of {total}, {} definitions){snapshot_tag}",
        picked.len()
    ));
    for &i in picked.iter().take(OUTLINE_CAP) {
        if tagged {
            out.line(&format!("{}|{}", hashline::line_tag(i, lines[i]), lines[i]));
        } else {
            out.line(&format!("{}:{}", i + 1, lines[i]));
        }
    }
    if picked.len() > OUTLINE_CAP {
        out.line(&format!(
            "... (+{} more; narrow with start/end)",
            picked.len() - OUTLINE_CAP
        ));
    }
}

fn walk(base: &Path, hidden: bool, globs: Option<&OneOrMany>) -> Result<WalkBuilder> {
    let mut wb = WalkBuilder::new(base);
    wb.hidden(!hidden)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| !is_git_internal(e.path()));
    if let Some(globs) = globs {
        let list = match globs {
            OneOrMany::One(g) => std::slice::from_ref(g),
            OneOrMany::Many(v) => v,
        };
        anyhow::ensure!(
            !list.is_empty() && list.iter().all(|g| !g.trim().is_empty()),
            "expected nonempty globs"
        );
        let mut ob = OverrideBuilder::new(base);
        for g in list {
            ob.add(g).with_context(|| format!("bad glob {g:?}"))?;
        }
        wb.overrides(ob.build().context("bad glob")?);
    }
    Ok(wb)
}

fn files(root: &Path, f: &FilesReq, out: &mut Out) {
    let base = match f.path.as_deref().map(|p| resolve_in_root(root, p)) {
        Some(Ok(p)) => p,
        Some(Err(kind)) => return out.line(&format!("== files: {kind}")),
        None => root.to_path_buf(),
    };
    if is_git_internal(&base) {
        return out.line("== files: blocked_git_internal");
    }
    if !base.is_dir() {
        return out.line("== files: path must be a directory");
    }
    let wb = match walk(&base, f.hidden, Some(&f.glob)) {
        Ok(wb) => wb,
        Err(e) => return out.line(&format!("== files: {e:#}")),
    };
    let limit = f.limit.clamp(1, 10000);
    let files: Vec<_> = wb
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()) && !is_secret_path(e.path()))
        .take(limit + 1)
        .collect();
    let suffix = if files.len() > limit {
        " (limit hit)"
    } else {
        ""
    };
    out.line(&format!(
        "== files {} -> {} files{suffix}",
        rel(root, &base),
        files.len().min(limit)
    ));
    for entry in files.iter().take(limit) {
        out.line(&rel(root, entry.path()));
    }
}

fn search(root: &Path, s: &SearchReq, out: &mut Out) {
    let label = format!("== search {:?}", s.pattern);
    let base = match &s.path {
        Some(p) => match resolve_in_root(root, p) {
            Ok(b) => b,
            Err(kind) => return out.line(&format!("{label} in {}: {kind}", p.display())),
        },
        None => root.to_path_buf(),
    };
    if is_git_internal(&base) {
        return out.line(&format!("{label}: blocked_git_internal"));
    }
    let pat = if s.literal {
        regex::escape(&s.pattern)
    } else {
        s.pattern.clone()
    };
    let re = match RegexBuilder::new(&pat)
        .case_insensitive(s.ignore_case)
        .build()
    {
        Ok(r) => r,
        Err(e) => return out.line(&format!("{label}: bad regex: {e}")),
    };
    let globs: Vec<String> = match &s.glob {
        None => vec![],
        Some(OneOrMany::One(g)) => vec![g.clone()],
        Some(OneOrMany::Many(v)) => v.clone(),
    };

    let wb = match walk(
        &base,
        s.hidden,
        s.glob.as_ref().filter(|_| !globs.is_empty()),
    ) {
        Ok(wb) => wb,
        Err(e) => return out.line(&format!("{label}: {e:#}")),
    };

    let limit = s.limit.max(1);
    let mut body: Vec<String> = Vec::new();
    let mut matches = 0usize;
    let mut files_hit = 0usize;
    let mut limit_hit = false;
    let mut secret_skipped = 0usize;

    'walk: for entry in wb.build().filter_map(|e| e.ok()) {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if is_secret_path(path) {
            secret_skipped += 1;
            continue;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if looks_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let mut hits = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            if re.is_match(l) {
                if matches == limit {
                    limit_hit = true;
                    break;
                }
                matches += 1;
                hits.push(i);
            }
        }
        if !hits.is_empty() {
            files_hit += 1;
            let shown = rel(root, path);
            if s.files_only {
                body.push(format!("{shown} ({})", hits.len()));
            } else {
                emit_hits(&mut body, &shown, &lines, &hits, s.context);
            }
        }
        if limit_hit {
            break 'walk;
        }
    }

    let mut header = format!(
        "{label} in {}{} -> {matches} matches in {files_hit} files",
        rel(root, &base),
        if globs.is_empty() {
            String::new()
        } else {
            format!(" [{}]", globs.join(","))
        }
    );
    if limit_hit {
        header.push_str(&format!(" (limit {limit} hit)"));
    }
    if secret_skipped > 0 {
        header.push_str(&format!(" ({secret_skipped} secret files skipped)"));
    }
    out.line(&header);
    for l in &body {
        out.line(l);
    }
}

/// ripgrep-style output: `path:N:text` for matches, `path-N-text` for context, `--` between windows.
fn emit_hits(body: &mut Vec<String>, shown: &str, lines: &[&str], hits: &[usize], ctx: usize) {
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &h in hits {
        let (lo, hi) = (
            h.saturating_sub(ctx),
            h.saturating_add(ctx).min(lines.len() - 1),
        );
        match windows.last_mut() {
            Some(w) if lo <= w.1 + 1 => w.1 = w.1.max(hi),
            _ => windows.push((lo, hi)),
        }
    }
    for (wi, (lo, hi)) in windows.iter().enumerate() {
        if ctx > 0 && (wi > 0 || !body.is_empty()) {
            body.push("--".into());
        }
        for (i, line) in lines.iter().enumerate().take(*hi + 1).skip(*lo) {
            let sep = if hits.binary_search(&i).is_ok() {
                ':'
            } else {
                '-'
            };
            body.push(format!("{shown}{sep}{}{sep}{line}", i + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_shows_a_shape_that_parses() {
        let err = collect(r#"{"searches":[{"search":"x"}]}"#)
            .err()
            .expect("unknown field must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown field `search`"), "{msg}");
        let shape = msg.split("Valid shape: ").nth(1).expect("shape in message");
        serde_json::from_str::<ProbeRequest>(shape).expect("the shown shape must parse");
    }
}
