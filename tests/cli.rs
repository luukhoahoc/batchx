use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// State directory shared by every test that does not bring its own, so none of them write the
/// real `~/.local/state/batchx` (retry store, call log).
fn default_state() -> &'static str {
    static STATE: OnceLock<String> = OnceLock::new();
    STATE.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("state-default");
        fs::create_dir_all(&dir).unwrap();
        dir.display().to_string()
    })
}

fn batchx(args: &[&str], stdin: &str) -> (i32, String, String) {
    batchx_with_state(args, stdin, None)
}

fn batchx_with_state(args: &[&str], stdin: &str, state: Option<&Path>) -> (i32, String, String) {
    let state = state.map(|s| s.to_str().unwrap());
    let env: Vec<(&str, &str)> = state.map(|s| ("XDG_STATE_HOME", s)).into_iter().collect();
    batchx_env(args, stdin, &env)
}

fn batchx_env(args: &[&str], stdin: &str, env: &[(&str, &str)]) -> (i32, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_batchx"))
        .env("XDG_STATE_HOME", default_state())
        .env("BATCHX_TELEMETRY", "0")
        .envs(env.iter().copied())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn apply(req: Value) -> (i32, Value) {
    let (code, out, err) = batchx(&["apply"], &req.to_string());
    let v = serde_json::from_str(&out).unwrap_or_else(|_| panic!("stdout not JSON: {out} / {err}"));
    (code, v)
}

fn root(dir: &tempfile::TempDir) -> String {
    dir.path().canonicalize().unwrap().display().to_string()
}

fn write(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn applies_all_files_and_runs_verify_with_touched() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "src/a.ts", "const a = 1;\nconst b = 2;\n");
    write(d.path(), "src/b ts.ts", "export function f() {}\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "src/a.ts", "ops": [{"old": "const a = 1;", "new": "const a = 10;"}]},
            {"file": "src/b ts.ts", "ops": [{"old": "f()", "new": "g()"}]}
        ],
        "verify": ["echo checked {touched}"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "applied");
    assert_eq!(v["files_written"], 2);
    assert_eq!(read(d.path(), "src/a.ts"), "const a = 10;\nconst b = 2;\n");
    assert_eq!(read(d.path(), "src/b ts.ts"), "export function g() {}\n");
    assert_eq!(v["verify"][0]["tail"], "checked src/a.ts src/b ts.ts");
}

#[test]
fn any_mismatch_writes_nothing_and_points_at_nearest_line() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "const a = 1;\n");
    write(
        d.path(),
        "b.ts",
        "line one\n  const ready = Boolean(open && record);\nline three\n",
    );
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.ts", "ops": [{"old": "const a = 1;", "new": "const a = 2;"}]},
            {"file": "b.ts", "ops": [{"old": "const ready = Boolean(open && recrd);", "new": "x"}]}
        ]
    }));
    assert_eq!(code, 2);
    assert_eq!(v["status"], "aborted");
    assert_eq!(v["files_written"], 0);
    assert_eq!(read(d.path(), "a.ts"), "const a = 1;\n");
    let e = &v["errors"][0];
    assert_eq!(e["file"], "b.ts");
    assert_eq!(e["actual"], 0);
    assert_eq!(e["nearest"]["line"], 2);
}

#[test]
fn typo_inside_a_long_line_still_gets_a_nearest_window() {
    let d = tempfile::tempdir().unwrap();
    let long = format!(
        "{} The unit of work is the question set, not the file. {}",
        "a ".repeat(150),
        "b ".repeat(150)
    );
    write(d.path(), "doc.md", &format!("intro\n{long}\n"));
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "doc.md", "ops": [{"old": "The unit of work is the question set, not teh file.", "new": "x"}]}]
    }));
    assert_eq!(code, 2);
    let n = &v["errors"][0]["nearest"];
    assert_eq!(n["line"], 2, "{v}");
    assert!(n["text"].as_str().unwrap().contains("not the file"), "{v}");
}

#[test]
fn success_output_is_one_compact_line_without_per_file_listing() {
    let d = tempfile::tempdir().unwrap();
    for i in 0..30 {
        write(d.path(), &format!("f{i}.ts"), "const a = 1;\n");
    }
    let edits: Vec<Value> = (0..30)
        .map(|i| serde_json::json!({"file": format!("f{i}.ts"), "ops": [{"old": "const a = 1;", "new": "const a = 2;"}]}))
        .collect();
    let req = serde_json::json!({"root": root(&d), "edits": edits, "verify": ["true", "echo hi"]});
    let (code, out, _) = batchx(&["apply"], &req.to_string());
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim_end().lines().count(), 1, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["files_written"], 30);
    assert_eq!(v["replacements"], 30);
    assert!(
        v.get("files").is_none(),
        "no per-file listing on success: {out}"
    );
    assert!(
        v["verify"][0].get("cmd").is_none(),
        "successful verify is not echoed: {out}"
    );
    assert_eq!(v["verify"][1]["tail"], "hi");
    assert!(
        out.len() < 300,
        "success summary must stay small, got {} bytes",
        out.len()
    );
}

#[test]
fn dry_run_lists_files_and_flags_crlf() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "w.txt", "alpha\r\nbeta\r\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "dry_run": true,
        "edits": [{"file": "w.txt", "ops": [{"old": "alpha", "new": "ALPHA"}]}]
    }));
    assert_eq!(code, 0);
    assert_eq!(v["files"][0]["file"], "w.txt");
    assert_eq!(v["files"][0]["crlf"], true);
    assert_eq!(read(d.path(), "w.txt"), "alpha\r\nbeta\r\n");
}

#[test]
fn durable_flag_is_accepted_and_writes() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "durable": true,
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "two\n");
}

#[test]
fn after_and_before_insert_without_rewriting_the_anchor() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "import a from 'a';\nconst x = f();\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [
            {"old": "import a from 'a';", "after": "\nimport b from 'b';"},
            {"old": "const x = f();", "before": "// run first\n"}
        ]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 2);
    assert_eq!(
        read(d.path(), "a.ts"),
        "import a from 'a';\nimport b from 'b';\n// run first\nconst x = f();\n"
    );
}

#[test]
fn insert_ops_keep_crlf() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "w.txt", "alpha\r\nbeta\r\n");
    let (code, _) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "w.txt", "ops": [{"old": "alpha", "after": "\nmid"}]}]
    }));
    assert_eq!(code, 0);
    assert_eq!(read(d.path(), "w.txt"), "alpha\r\nmid\r\nbeta\r\n");
}

#[test]
fn op_needs_exactly_one_action() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    for op in [
        serde_json::json!({"old": "one"}),
        serde_json::json!({"old": "one", "new": "two", "after": "x"}),
    ] {
        let (code, v) =
            apply(serde_json::json!({"root": root(&d), "edits": [{"file": "a.ts", "ops": [op]}]}));
        assert_eq!(code, 2);
        assert_eq!(v["errors"][0]["kind"], "bad_op");
    }
    assert_eq!(read(d.path(), "a.ts"), "one\n");
}

#[test]
fn padding_only_anchor_gets_no_guess_instead_of_a_wrong_one() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "t.md",
        "# Title\n| `--a`        | first option here |\n| `--b`        | second option here |\n",
    );
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "t.md", "ops": [{"old": "                    s", "new": "x"}]}]
    }));
    assert_eq!(code, 2);
    let e = &v["errors"][0];
    assert!(
        e.get("nearest").is_none(),
        "must not guess from padding: {v}"
    );
    assert!(
        e["hint"].as_str().unwrap().contains("nothing close enough"),
        "{v}"
    );
}

#[test]
fn hint_ignores_whitespace_padding_differences() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "t.md",
        "intro\n| `--clearScreen`          | Allow/disable clear screen when logging |\nend\n",
    );
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "t.md", "ops": [{"old": "| `--clearScreen`    | Allow/disable clear screen when loging |", "new": "x"}]}]
    }));
    assert_eq!(code, 2);
    let n = &v["errors"][0]["nearest"];
    assert_eq!(n["line"], 2, "{v}");
    assert!(
        n["text"]
            .as_str()
            .unwrap()
            .contains("--clearScreen`          |"),
        "text must be the real line: {v}"
    );
}

#[test]
fn identical_lines_are_listed_and_neighbour_context_breaks_the_tie() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "alpha();\nexpect(isReadable(file)).toBe(true)\nbeta();\ngamma();\nexpect(isReadable(file)).toBe(true)\n");
    // typo in line 2 of the anchor; the real neighbour `gamma();` selects line 5 over line 2
    let (_, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "gamma();\nexpect(isReadabl(file)).toBe(true)", "new": "x"}]}]
    }));
    let n = &v["errors"][0]["nearest"];
    assert_eq!(n["line"], 5, "{v}");
    assert!(
        n.get("also_at").is_none(),
        "context made it unambiguous: {v}"
    );

    // with no distinguishing neighbour both lines are reported
    let (_, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "expect(isReadabl(file)).toBe(true)", "new": "x"}]}]
    }));
    let n = &v["errors"][0]["nearest"];
    assert_eq!(n["line"], 2, "{v}");
    assert_eq!(n["also_at"], serde_json::json!([5]), "{v}");
}

fn block_file() -> String {
    let mut s = String::from("head();\n");
    s.push_str("function old() {\n");
    for i in 0..10 {
        s.push_str(&format!("  step{i}();\n"));
    }
    s.push_str("}\n");
    s.push_str("tail();\n");
    s
}

#[test]
fn range_replaces_a_block_named_by_its_first_and_last_line() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", &block_file());
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [
            {"from": "function old() {", "to": "\n}\n", "new": "function old() {\n  return 1;\n}\n", "lines": 12}
        ]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 1);
    assert_eq!(
        read(d.path(), "a.ts"),
        "head();\nfunction old() {\n  return 1;\n}\ntail();\n"
    );
}

#[test]
fn range_lines_off_for_a_unique_to_is_accepted_and_noted() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", &block_file());
    // `to` occurs once, so it already pins the block: a miscounted `lines` costs no rewrite.
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [
            {"from": "function old() {", "to": "step4();", "new": "x", "lines": 13}
        ]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert!(
        v["notes"][0]
            .as_str()
            .unwrap()
            .contains("6 lines, not the 13"),
        "{v}"
    );
}

#[test]
fn range_lines_is_optional_for_a_unique_to() {
    let d = tempfile::tempdir().unwrap();
    let mut big = String::from("start();\n");
    for i in 0..250 {
        big.push_str(&format!("  line{i}();\n"));
    }
    big.push_str("end();\n");
    write(d.path(), "b.ts", &big);
    let op = |lines: Option<u64>| {
        let mut o = serde_json::json!({"from": "start();", "to": "end();", "new": "gone();"});
        if let Some(n) = lines {
            o["lines"] = n.into();
        }
        serde_json::json!({"root": root(&d), "edits": [{"file": "b.ts", "ops": [o]}]})
    };
    let (code, v) = apply(op(None));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "b.ts"), "gone();\n");

    write(d.path(), "b.ts", &big);
    let (code, v) = apply(op(Some(252)));
    assert_eq!(code, 0, "{v}");
    assert!(v["notes"].is_null(), "{v}");
    assert_eq!(read(d.path(), "b.ts"), "gone();\n");

    // A short block with a unique `to` needs no count.
    write(d.path(), "s.ts", &block_file());
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "s.ts", "ops": [
            {"from": "function old() {", "to": "tail();", "new": "function old() {}\ntail();"}
        ]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "s.ts"),
        "head();\nfunction old() {}\ntail();\n"
    );
}

/// `}` closes the inner block (line 5) and the function (line 7).
const NESTED: &str = "head();\nfunction f() {\n  if (a) {\n    x();\n  }\n  y();\n}\ntail();\n";

#[test]
fn range_without_lines_refuses_a_to_that_occurs_more_than_once() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "n.ts", NESTED);
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "n.ts", "ops": [{"from": "function f() {", "to": "}", "new": "x"}]}]
    }));
    assert_eq!(code, 2, "{v}");
    let e = &v["errors"][0];
    assert_eq!(e["kind"], "range_to_ambiguous");
    assert_eq!(e["actual"], 2);
    assert_eq!(e["matches_at"], serde_json::json!([5, 7]));
    let hint = e["hint"].as_str().unwrap();
    assert!(
        hint.contains("line 5 (4 lines)") && hint.contains("line 7 (6 lines)"),
        "{v}"
    );
    assert_eq!(read(d.path(), "n.ts"), NESTED);
}

#[test]
fn range_lines_picks_the_to_that_spans_that_many_lines() {
    let d = tempfile::tempdir().unwrap();
    let run = |lines: u64| {
        apply(serde_json::json!({
            "root": root(&d),
            "edits": [{"file": "n.ts", "ops": [
                {"from": "function f() {", "to": "}", "new": "function g() {}", "lines": lines}
            ]}]
        }))
    };
    // The whole function: the first `}` would have ended the range early and left `y(); }` behind.
    write(d.path(), "n.ts", NESTED);
    let (code, v) = run(6);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "n.ts"),
        "head();\nfunction g() {}\ntail();\n"
    );

    // The inner block is still reachable by naming its own length.
    write(d.path(), "n.ts", NESTED);
    let (code, v) = run(4);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "n.ts"),
        "head();\nfunction g() {}\n  y();\n}\ntail();\n"
    );

    // A count that fits no `to` is refused and the candidates are listed.
    write(d.path(), "n.ts", NESTED);
    let (code, v) = run(5);
    assert_eq!(code, 2, "{v}");
    let e = &v["errors"][0];
    assert_eq!(e["kind"], "range_lines_mismatch");
    assert_eq!(e["expected"], 5);
    assert_eq!(e["matches_at"], serde_json::json!([5, 7]));
    assert!(
        e["hint"].as_str().unwrap().contains("line 7 (6 lines)"),
        "{v}"
    );
    assert_eq!(read(d.path(), "n.ts"), NESTED);
}

#[test]
fn range_from_must_be_unique_and_to_must_come_after_it() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "c.ts", "x();\nend();\nx();\nmid();\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "c.ts", "ops": [{"from": "x();", "to": "mid();", "new": "y", "lines": 3}]}]
    }));
    assert_eq!(code, 2);
    assert_eq!(v["errors"][0]["kind"], "count_mismatch");
    assert_eq!(v["errors"][0]["matches_at"], serde_json::json!([1, 3]));

    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "c.ts", "ops": [{"from": "mid();", "to": "end();", "new": "y", "lines": 1}]}]
    }));
    assert_eq!(code, 2);
    assert_eq!(v["errors"][0]["kind"], "range_to_not_found");
    assert_eq!(read(d.path(), "c.ts"), "x();\nend();\nx();\nmid();\n");
}

#[test]
fn range_keeps_crlf_and_rejects_mixed_forms() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "w.txt", "a\r\nb\r\nc\r\nd\r\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "w.txt", "ops": [{"from": "b", "to": "c", "new": "B\nC", "lines": 2}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "w.txt"), "a\r\nB\r\nC\r\nd\r\n");

    for op in [
        serde_json::json!({"from": "a", "to": "d", "old": "a", "new": "x", "lines": 4}),
        serde_json::json!({"from": "a", "new": "x"}),
        serde_json::json!({"old": "a", "new": "x", "lines": 1}),
        serde_json::json!({"from": "a", "to": "d", "new": "x", "count": 2}),
    ] {
        let (code, v) =
            apply(serde_json::json!({"root": root(&d), "edits": [{"file": "w.txt", "ops": [op]}]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], "bad_op", "{v}");
    }
}

#[test]
fn range_is_atomic_with_other_files() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "ok.ts", "one\n");
    write(d.path(), "a.ts", &block_file());
    let (code, _) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "ok.ts", "ops": [{"old": "one", "new": "two"}]},
            {"file": "a.ts", "ops": [{"from": "function old() {", "to": "nope();", "new": "x", "lines": 5}]}
        ]
    }));
    assert_eq!(code, 2);
    assert_eq!(read(d.path(), "ok.ts"), "one\n");
}

#[test]
fn verify_output_on_fail_hides_success_output_but_keeps_failure_output() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "verify_output": "on_fail",
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["echo noisy-success"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["verify"][0], serde_json::json!({"exit": 0}));

    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "verify_output": "on_fail",
        "edits": [{"file": "a.ts", "ops": [{"old": "two", "new": "three"}]}],
        "verify": ["echo boom; exit 4"]
    }));
    assert_eq!(code, 3);
    assert_eq!(v["verify"][0]["exit"], 4);
    assert_eq!(v["verify"][0]["tail"], "boom");
}

#[test]
fn reports_every_error_across_files_in_one_pass() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x x\n");
    write(d.path(), "b.ts", "y\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.ts", "ops": [{"old": "x", "new": "z"}]},
            {"file": "b.ts", "ops": [{"old": "nope", "new": "z"}, {"old": "y", "new": "y"}]},
            {"file": "missing.ts", "ops": [{"old": "a", "new": "b"}]}
        ]
    }));
    assert_eq!(code, 2);
    let kinds: Vec<&str> = v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"file_not_found"));
    assert!(kinds.contains(&"empty_or_noop"));
    assert_eq!(kinds.iter().filter(|k| **k == "count_mismatch").count(), 2);
    let multi = v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["file"] == "a.ts")
        .unwrap();
    assert_eq!(multi["actual"], 2);
    assert_eq!(multi["matches_at"], serde_json::json!([1, 1]));
}

#[test]
fn crlf_file_keeps_crlf_with_lf_anchor() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "w.txt", "alpha\r\nbeta\r\ngamma\r\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "w.txt", "ops": [{"old": "alpha\nbeta", "new": "alpha\nBETA\nextra"}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "w.txt"),
        "alpha\r\nBETA\r\nextra\r\ngamma\r\n"
    );
}

// Linux refuses to execute a file that any descriptor holds open for writing, and batchx keeps
// each published file locked through `verify`, so that lock must sit on a read-only descriptor.
#[cfg(unix)]
#[test]
fn verify_can_execute_a_script_the_same_call_wrote() {
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "old.sh", "#!/bin/sh\necho one\n");
    std::fs::set_permissions(d.path().join("old.sh"), PermissionsExt::from_mode(0o755)).unwrap();
    let (code, v) = apply(json!({"root":root(&d), "edits":[
        {"file":"old.sh", "ops":[{"old":"echo one", "new":"echo two"}]},
        {"file":"new.sh", "create":"#!/bin/sh\necho three\n"}
    ], "verify":["./old.sh", "chmod +x new.sh && ./new.sh"], "on_verify_fail":"revert"}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "old.sh"), "#!/bin/sh\necho two\n");
}

#[cfg(unix)]
#[test]
fn preserves_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "run.sh", "#!/bin/sh\necho a\n");
    let p = d.path().join("run.sh");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    let (code, _) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "run.sh", "ops": [{"old": "echo a", "new": "echo b"}]}]
    }));
    assert_eq!(code, 0);
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn blocks_outside_root_secret_and_git_files() {
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), "outside.txt", "a\n");
    write(outer.path(), "repo/.env", "TOKEN=x\n");
    write(outer.path(), "repo/.git/config", "a\n");
    let r = outer.path().join("repo").canonicalize().unwrap();
    let (code, v) = apply(serde_json::json!({
        "root": r,
        "edits": [
            {"file": "../outside.txt", "ops": [{"old": "a", "new": "b"}]},
            {"file": ".env", "ops": [{"old": "x", "new": "y"}]},
            {"file": ".git/config", "ops": [{"old": "a", "new": "b"}]}
        ]
    }));
    assert_eq!(code, 2);
    let kinds: Vec<&str> = v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "outside_root",
            "blocked_secret_file",
            "blocked_git_internal"
        ]
    );
    assert_eq!(read(outer.path(), "outside.txt"), "a\n");
}

#[test]
fn duplicate_entries_for_one_file_apply_in_order() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.ts", "ops": [{"old": "one", "new": "two"}]},
            {"file": "./a.ts", "ops": [{"old": "two", "new": "three"}]}
        ]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files_written"], 1);
    assert_eq!(read(d.path(), "a.ts"), "three\n");
}

#[test]
fn literal_ops_splice_every_match_and_later_ops_see_earlier_output() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "crlf.ts", "a\r\nb\r\na\r\n");
    write(d.path(), "lf.ts", "x x\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "crlf.ts", "ops": [
                {"old": "a\n", "new": "ab\n", "count": "all"},
                {"old": "ab\nb", "new": "AB\nB"}
            ]},
            {"file": "lf.ts", "ops": [{"old": "x", "new": "y", "count": "all"}]}
        ]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files_written"], 2);
    assert_eq!(read(d.path(), "crlf.ts"), "AB\r\nB\r\nab\r\n");
    assert_eq!(read(d.path(), "lf.ts"), "y y\n");
}

#[test]
fn verify_failure_stops_chain_with_exit_3() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["echo boom; exit 4", "echo never"]
    }));
    assert_eq!(code, 3);
    assert_eq!(v["status"], "verify_failed");
    assert_eq!(v["verify"].as_array().unwrap().len(), 1);
    assert_eq!(v["verify"][0]["exit"], 4);
    assert_eq!(read(d.path(), "a.ts"), "two\n");
}

#[test]
fn dry_run_writes_nothing_and_returns_diff() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "dry_run": true,
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["exit 1"]
    }));
    assert_eq!(code, 0);
    assert_eq!(v["status"], "dry_run_ok");
    assert!(v["diff"].as_str().unwrap().contains("-one\n+two"));
    assert_eq!(read(d.path(), "a.ts"), "one\n");
}

#[test]
fn unknown_request_field_is_rejected() {
    let (code, _, err) = batchx(
        &["apply"],
        r#"{"root":".","edits":[{"file":"a","ops":[{"old":"a","new":"b","n":2}]}]}"#,
    );
    assert_eq!(code, 1);
    assert!(err.contains("unknown field"), "{err}");
}

#[test]
fn probe_reads_searches_redacts_and_caps() {
    let d = tempfile::tempdir().unwrap();
    let long = "x".repeat(500);
    write(
        d.path(),
        "src/a.tsx",
        &format!("import a;\nbuildQueryParams(1)\n{long}\nend\n"),
    );
    write(d.path(), "src/b.ts", "buildQueryParams(2)\n");
    write(d.path(), ".env", "TOKEN=supersecret\n");
    let req = serde_json::json!({
        "root": root(&d),
        "max_line_chars": 60,
        "ls": ["src"],
        "reads": [{"file": "src/a.tsx", "start": 2, "end": 3}, {"file": ".env"}],
        "searches": [
            {"pattern": "buildQueryParams(", "glob": "*.tsx", "context": 1},
            {"pattern": "supersecret", "hidden": true}
        ]
    });
    let (code, out, _) = batchx(&["probe"], &req.to_string());
    assert_eq!(code, 0);
    assert!(out.contains("== ls src (2 entries)"));
    assert!(out.contains("== read src/a.tsx:2-3 (of 4) if_match="));
    assert!(out.contains("\n2:buildQueryParams(1)\n"));
    assert!(out.contains("[redacted secret file, exists, 18 bytes]\n"));
    assert!(!out.contains("TOKEN=super"), "{out}");
    assert!(out.contains("src/a.tsx:2:buildQueryParams(1)"));
    assert!(!out.contains("src/b.ts:"), "glob must filter: {out}");
    assert!(out.contains("-> 0 matches in 0 files (1 secret files skipped)"));
    assert!(
        out.lines()
            .filter(|l| !l.starts_with("== "))
            .all(|l| l.chars().count() <= 61),
        "{out}"
    );
    assert!(out.contains(&format!("3:{}…", "x".repeat(58))), "{out}");

    let tiny = serde_json::json!({"root": root(&d), "max_total_bytes": 500, "reads": [{"file": "src/a.tsx"}, {"file": "src/a.tsx"}, {"file": "src/a.tsx"}, {"file": "src/a.tsx"}, {"file": "src/a.tsx"}]});
    let (_, out, _) = batchx(&["probe"], &tiny.to_string());
    assert!(out.contains("[truncated: 500 byte budget reached"), "{out}");
}

#[test]
fn diff_safe_redacts_and_refuses_missing_file() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "a.toml",
        "model = \"a\"\napi_key = \"sk-aaaaaaaaaaaaaaaaaaaa\"\n",
    );
    write(
        d.path(),
        "b.toml",
        "model = \"b\"\napi_key = \"sk-bbbbbbbbbbbbbbbbbbbb\"\n",
    );
    let a = d.path().join("a.toml").display().to_string();
    let b = d.path().join("b.toml").display().to_string();
    let (code, out, _) = batchx(&["diff-safe", &a, &b], "");
    assert_eq!(code, 0);
    assert!(out.contains("-model = \"a\"\n+model = \"b\""), "{out}");
    assert!(!out.contains("sk-"), "{out}");

    let missing = d.path().join("nope.toml").display().to_string();
    let (code, out, err) = batchx(&["diff-safe", &a, &missing], "");
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(err.contains("missing file"));
}

#[test]
fn revert_restores_every_file_deletes_created_ones_and_reports_it() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    write(d.path(), "b.ts", "two\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "on_verify_fail": "revert",
        "edits": [
            {"file": "a.ts", "ops": [{"old": "one", "new": "ONE"}]},
            {"file": "b.ts", "ops": [{"old": "two", "new": "TWO"}]},
            {"file": "sub/dir/new.ts", "create": "x\n"}
        ],
        "verify": ["test -f sub/dir/new.ts && exit 9"]
    }));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["status"], "verify_failed");
    assert_eq!(v["reverted"], 3);
    assert_eq!(v["files_written"], 0);
    assert!(v.get("not_reverted").is_none(), "{v}");
    assert_eq!(read(d.path(), "a.ts"), "one\n");
    assert_eq!(read(d.path(), "b.ts"), "two\n");
    assert!(
        !d.path().join("sub").exists(),
        "created directories are removed too"
    );
}

#[cfg(unix)]
#[test]
fn write_error_leaves_original_file_unchanged_and_cleans_temporary_files() {
    use std::os::unix::process::CommandExt;

    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x\n");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_batchx"));
    cmd.args(["apply"])
        .current_dir(d.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            let limit = libc::rlimit {
                rlim_cur: 1,
                rlim_max: 1,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    let req = serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "x", "new": "y".repeat(4096)}]}]
    });
    let mut child = child;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let code = out.status.code().unwrap_or(-1);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout not JSON: {} / {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["status"], "write_failed", "{v}");
    assert_eq!(v["files_written"], 0, "{v}");
    assert_eq!(v["rolled_back"], 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "x\n");
    assert_eq!(
        fs::read_dir(d.path()).unwrap().count(),
        1,
        "temporary file was left behind"
    );
}

#[test]
fn keep_is_the_default_and_leaves_the_edit_for_a_fix_forward() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "ONE"}]}],
        "verify": ["exit 1"]
    }));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["files_written"], 1);
    assert!(v.get("reverted").is_none());
    assert_eq!(read(d.path(), "a.ts"), "ONE\n");
}

#[test]
fn revert_does_not_throw_away_a_file_the_verify_command_rewrote() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    write(d.path(), "b.ts", "two\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "on_verify_fail": "revert",
        "edits": [
            {"file": "a.ts", "ops": [{"old": "one", "new": "ONE"}]},
            {"file": "b.ts", "ops": [{"old": "two", "new": "TWO"}]}
        ],
        "verify": ["echo formatted > a.ts; exit 1"]
    }));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["reverted"], 1);
    assert_eq!(v["not_reverted"], serde_json::json!(["a.ts"]));
    assert_eq!(v["files_written"], 1);
    assert_eq!(read(d.path(), "a.ts"), "formatted\n");
    assert_eq!(read(d.path(), "b.ts"), "two\n");
}

#[test]
fn create_makes_a_new_file_with_parents_and_counts_it() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.ts", "ops": [{"old": "one", "new": "two"}]},
            {"file": "src/deep/new.ts", "create": "export const x = 1;\n"}
        ],
        "verify": ["cat {touched}"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["created"], 1);
    assert_eq!(v["files_written"], 2);
    assert_eq!(read(d.path(), "src/deep/new.ts"), "export const x = 1;\n");
    assert_eq!(v["verify"][0]["tail"], "two\nexport const x = 1;");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(d.path().join("src/deep/new.ts"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }
}

#[test]
fn create_refuses_existing_files_escapes_secrets_and_mixed_entries() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.ts", "create": "x"},
            {"file": "../outside.ts", "create": "x"},
            {"file": "sub/.env", "create": "TOKEN=x"},
            {"file": "n.ts", "create": "x", "ops": [{"old": "a", "new": "b"}]},
            {"file": "bin.ts", "create": "a\u{0}b"},
            {"file": "dup.ts", "create": "x"},
            {"file": "dup.ts", "create": "y"},
            {"file": "a.ts/child.ts", "create": "x"}
        ]
    }));
    assert_eq!(code, 2, "{v}");
    let kinds: Vec<&str> = v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "already_exists",
            "outside_root",
            "blocked_secret_file",
            "create_with_ops",
            "binary_content",
            "duplicate_file",
            "parent_not_a_directory"
        ],
        "{v}"
    );
    assert!(!d.path().join("sub").exists() && !d.path().join("dup.ts").exists());
}

#[test]
fn dry_run_marks_created_files_and_writes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let (code, v) = apply(serde_json::json!({
        "root": root(&d), "dry_run": true,
        "edits": [{"file": "x/y.ts", "create": "hi\n"}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files"][0]["created"], true);
    assert!(v["diff"].as_str().unwrap().contains("+hi"));
    assert!(!d.path().join("x").exists());
}

const PKG: &str = "{\n  \"name\": \"app\",\n  \"scripts\": {\n    \"build\": \"tsc\",\n    \"old\": \"x\"\n  },\n  \"files\": [\"dist\"]\n}\n";

#[test]
fn json_ops_touch_only_the_edited_member_and_mix_with_text_ops() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "package.json", PKG);
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "package.json", "ops": [
            {"set": "/scripts/lint", "value": "eslint ."},
            {"delete": "/scripts/old"},
            {"set": "/files/-", "value": "lib"},
            {"set": "/engines", "value": {"node": ">=20"}},
            {"old": "\"app\"", "new": "\"app2\""}
        ]}],
        "verify": ["grep -c lint package.json"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 5);
    assert_eq!(
        read(d.path(), "package.json"),
        "{\n  \"name\": \"app2\",\n  \"scripts\": {\n    \"build\": \"tsc\",\n    \"lint\": \"eslint .\"\n  },\n  \"files\": [\"dist\", \"lib\"],\n  \"engines\": {\n    \"node\": \">=20\"\n  }\n}\n"
    );
}

#[test]
fn json_op_errors_are_per_op_and_write_nothing() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "package.json", PKG);
    write(d.path(), "broken.json", "{\n  \"a\": 1,,\n}\n");
    write(d.path(), "ok.ts", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "ok.ts", "ops": [{"old": "one", "new": "two"}]},
            {"file": "package.json", "ops": [
                {"delete": "/nope"},
                {"set": "/name", "value": "app"},
                {"set": "scripts", "value": 1},
                {"set": "/name", "value": 1, "old": "x"},
                {"value": 1}
            ]},
            {"file": "broken.json", "ops": [{"set": "/a", "value": 2}]}
        ]
    }));
    assert_eq!(code, 2, "{v}");
    let kinds: Vec<(&str, i64)> = v["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["kind"].as_str().unwrap(), e["op"].as_i64().unwrap_or(-1)))
        .collect();
    assert_eq!(
        kinds,
        [
            ("json_path_missing", 0),
            ("empty_or_noop", 1),
            ("json_bad_pointer", 2),
            ("bad_op", 3),
            ("bad_op", 4),
            ("json_parse_error", 0)
        ],
        "{v}"
    );
    assert_eq!(read(d.path(), "ok.ts"), "one\n");
    assert_eq!(read(d.path(), "package.json"), PKG);
}

#[test]
fn json_null_is_a_value_and_crlf_files_keep_their_line_endings() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.json", "{\r\n  \"a\": 1\r\n}\r\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.json", "ops": [{"set": "/b", "value": null}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "a.json"),
        "{\r\n  \"a\": 1,\r\n  \"b\": null\r\n}\r\n"
    );
}

fn batchx_in(dir: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_batchx"))
        .env("XDG_STATE_HOME", default_state())
        .env("BATCHX_TELEMETRY", "0")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn cli_root_defaults_to_the_current_directory() {
    let d = tempfile::tempdir().unwrap();
    let outer = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "port=80\n");
    write(outer.path(), "b.txt", "keep\n");

    // apply and probe with no `root` work on the directory the command runs in
    let (code, out, err) = batchx_in(
        d.path(),
        &["apply"],
        r#"{"edits":[{"file":"a.txt","ops":[{"old":"port=80","new":"port=443"}]}]}"#,
    );
    assert_eq!(code, 0, "{out} / {err}");
    assert_eq!(read(d.path(), "a.txt"), "port=443\n");
    let (code, out, err) = batchx_in(d.path(), &["probe"], r#"{"reads":[{"file":"a.txt"}]}"#);
    assert_eq!(code, 0, "{out} / {err}");
    assert!(out.contains("port=443"), "{out}");

    // a path that leaves the default root is still refused, and nothing is written
    let escape = format!(
        r#"{{"edits":[{{"file":"../{}/b.txt","ops":[{{"old":"keep","new":"gone"}}]}}]}}"#,
        outer.path().file_name().unwrap().to_str().unwrap()
    );
    let (code, _, _) = batchx_in(d.path(), &["apply"], &escape);
    assert_ne!(code, 0);
    assert_eq!(read(outer.path(), "b.txt"), "keep\n");

    // an explicit `root` still wins over the directory the command runs in
    let (code, out, err) = batchx_in(
        outer.path(),
        &["apply"],
        &serde_json::json!({
            "root": root(&d),
            "edits": [{"file": "a.txt", "ops": [{"old": "port=443", "new": "port=8080"}]}]
        })
        .to_string(),
    );
    assert_eq!(code, 0, "{out} / {err}");
    assert_eq!(read(d.path(), "a.txt"), "port=8080\n");
}

#[test]
fn cli_schemas_do_not_require_root() {
    for which in ["apply", "probe"] {
        let (code, out, _) = batchx(&["schema", which], "");
        assert_eq!(code, 0);
        let s: Value = serde_json::from_str(&out).unwrap();
        let required = s["required"].as_array().cloned().unwrap_or_default();
        assert!(
            !required.iter().any(|r| r == "root"),
            "{which}: {required:?}"
        );
        assert!(s["properties"]["root"].is_object(), "{which}");
    }
    let (_, out, _) = batchx(&["schema", "apply"], "");
    assert!(out.contains("default: the current directory"), "{out}");
}

#[cfg(unix)]
fn running(pid: &str) -> bool {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&ps.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

#[cfg(unix)]
fn stops(pid: &str) -> bool {
    (0..60).any(|_| {
        let gone = !running(pid);
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        gone
    })
}

#[cfg(unix)]
#[test]
fn verify_timeout_kills_the_command_and_what_it_started() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let req = serde_json::json!({
        "root": root(&d), "on_verify_fail": "revert",
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["sleep 300 & echo $! > bg.pid; wait"]
    })
    .to_string();
    let started = std::time::Instant::now();
    let (code, out, err) = batchx_env(&["apply"], &req, &[("BATCHX_VERIFY_TIMEOUT_SECS", "1")]);
    assert_eq!(code, 3, "{out} / {err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["status"], "verify_failed");
    assert!(v["verify"][0]["exit"].is_null(), "{out}");
    let tail = v["verify"][0]["tail"].as_str().unwrap();
    assert!(tail.contains("timed out after 1s"), "{tail}");
    assert_eq!(v["reverted"], 1, "{out}");
    assert_eq!(read(d.path(), "a.txt"), "one\n");
    let pid = read(d.path(), "bg.pid").trim().to_string();
    assert!(stops(&pid), "process {pid} outlived the timeout");
}

#[cfg(unix)]
#[test]
fn signalling_batchx_stops_the_verify_command_too() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let req = serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["sleep 300 & echo $! > bg.pid; wait"]
    })
    .to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_batchx"))
        .env("XDG_STATE_HOME", default_state())
        .env("BATCHX_TELEMETRY", "0")
        .arg("apply")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.as_bytes())
        .unwrap();
    let pid = (0..100)
        .find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            fs::read_to_string(d.path().join("bg.pid"))
                .ok()
                .filter(|s| s.ends_with('\n'))
        })
        .expect("the verify command never started");
    let pid = pid.trim().to_string();
    assert!(running(&pid));
    let sent = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let status = (0..200)
        .find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            child.try_wait().unwrap()
        })
        .unwrap_or_else(|| {
            child.kill().unwrap();
            panic!("batchx ignored SIGTERM while verify ran")
        });
    assert!(!status.success());
    assert!(stops(&pid), "process {pid} outlived batchx");
}

#[cfg(unix)]
#[test]
fn verify_does_not_wait_for_a_command_left_in_the_background() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let started = std::time::Instant::now();
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["sleep 4 & echo started"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["verify"][0]["tail"], "started");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "waited for the background command: {:?}",
        started.elapsed()
    );
}

#[test]
fn verify_output_far_beyond_the_cap_still_counts_the_omitted_lines() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["awk 'BEGIN { for (i = 1; i <= 1500000; i++) print i }'"]
    }));
    assert_eq!(code, 0, "{v}");
    let tail = v["verify"][0]["tail"].as_str().unwrap();
    assert!(
        tail.starts_with("[1499960 earlier lines omitted]\n1499961\n"),
        "{}",
        &tail[..60]
    );
    assert!(tail.ends_with("\n1500000"));
}

#[test]
fn verify_reports_a_shell_syntax_error() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["if then fi"]
    }));
    assert_eq!(code, 3, "{v}");
    let tail = v["verify"][0]["tail"].as_str().unwrap_or_default();
    assert!(tail.to_lowercase().contains("syntax"), "no message: {v}");
}

#[test]
fn touched_paths_starting_with_a_dash_are_not_read_as_options() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "-n.txt", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "-n.txt", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["cat {touched}"]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["verify"][0]["tail"], "two");
}

#[test]
fn root_must_be_a_directory_and_an_empty_root_means_the_default() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let edit = |root: &str| {
        serde_json::json!({
            "root": root,
            "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "two"}]}]
        })
        .to_string()
    };
    let file = d.path().join("a.txt");
    let (code, _, err) = batchx(&["apply"], &edit(file.to_str().unwrap()));
    assert_eq!(code, 1);
    assert!(err.contains("not a directory"), "{err}");
    let (code, _, err) = batchx(&["probe"], r#"{"root":"/no/such/dir","reads":[]}"#);
    assert_eq!(code, 1);
    assert!(err.contains("root not found"), "{err}");
    let (code, out, err) = batchx_in(d.path(), &["apply"], &edit(""));
    assert_eq!(code, 0, "{out} / {err}");
    assert_eq!(read(d.path(), "a.txt"), "two\n");
}

fn serde_fields(sub: &str, req: &str) -> std::collections::BTreeSet<String> {
    let (_, out, err) = batchx(&[sub], req);
    let msg = format!("{out}{err}");
    msg.split("expected one of ")
        .nth(1)
        .unwrap_or_else(|| panic!("no field list in: {msg}"))
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

fn props(v: &Value) -> std::collections::BTreeSet<String> {
    v["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

fn schema(which: &str) -> Value {
    let (code, out, err) = batchx(&["schema", which], "");
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("schema {which} is not JSON: {e}"))
}

#[test]
fn overlapping_literals_abort_the_entire_transaction() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "before");
    write(d.path(), "b", "start aaa 終終終 end");
    for op in [
        json!({"old":"aa", "new":"X"}),
        json!({"old":"aa", "new":"X", "count":2}),
        json!({"from":"aa", "to":"end", "new":"X"}),
        json!({"from":"start", "to":"終終", "lines":1, "new":"X"}),
    ] {
        let (code, v) = apply(json!({"root":root(&d), "edits":[
            {"file":"a", "ops":[{"old":"before", "new":"after"}]},
            {"file":"b", "ops":[op]}
        ]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], "overlapping_matches");
        assert_eq!(read(d.path(), "a"), "before");
        assert_eq!(read(d.path(), "b"), "start aaa 終終終 end");
    }
}

#[test]
fn snapshot_rejects_drift_outside_the_read_window_before_any_write() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "port=80\r\nflag=0\r\n");
    write(d.path(), "b", "before");
    let probe = json!({"root":root(&d), "reads":[{"file":"a", "start":1, "end":1}]});
    let (code, out, err) = batchx(&["probe"], &probe.to_string());
    assert_eq!(code, 0, "{err}");
    let token = out
        .lines()
        .next()
        .unwrap()
        .split("if_match=")
        .nth(1)
        .unwrap();
    assert_eq!(token, "f895f81f5e0df21c");
    assert!(out.contains("\n1:port=80\n"), "{out}");
    assert!(!out.contains("flag="), "{out}");
    let mut req = json!({"root":root(&d), "edits":[
        {"file":"b", "ops":[{"old":"before", "new":"after"}]},
        {"file":"a", "if_match":token, "ops":[{"old":"port=80", "new":"port=443"}]}
    ]});
    write(d.path(), "a", "port=80\r\nflag=1\r\n");
    let (code, v) = apply(req.clone());
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "stale_file");
    assert_eq!(v["files_written"], 0);
    assert_eq!(read(d.path(), "b"), "before");
    assert_eq!(read(d.path(), "a"), "port=80\r\nflag=1\r\n");
    write(d.path(), "a", "port=80\r\nflag=0\r\n");
    req["edits"][1]["ops"][0]["old"] = "PORT=80".into();
    let (code, v) = apply(req.clone());
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "count_mismatch");
    req["edits"][1]["ops"][0]["old"] = "port=80".into();
    let (code, v) = apply(req);
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a"), "port=443\r\nflag=0\r\n");
    assert_eq!(read(d.path(), "b"), "after");
}

#[test]
fn invalid_or_conflicting_snapshot_tags_abort_before_writes() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    for (files, kind) in [
        (
            json!([{"file":"a", "if_match":"AAAA", "ops":[{"old":"one", "new":"two"}]}]),
            "invalid_if_match",
        ),
        (
            json!([{"file":"gone", "if_match":"0000000000000000", "ops":[{"old":"one", "new":"two"}]}]),
            "stale_file",
        ),
        (
            json!([{"file":"new", "if_match":"0000000000000000", "create":"two"}]),
            "create_with_if_match",
        ),
        (
            json!([
                {"file":"a", "if_match":"0000000000000000", "ops":[{"old":"one", "new":"two"}]},
                {"file":"./a", "if_match":"1111111111111111", "ops":[{"old":"two", "new":"three"}]}
            ]),
            "conflicting_if_match",
        ),
    ] {
        let (code, v) = apply(json!({"root":root(&d), "edits": files}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], kind);
        assert_eq!(v["files_written"], 0);
        assert_eq!(read(d.path(), "a"), "one");
        assert!(!d.path().join("new").exists());
    }
}

#[cfg(unix)]
#[test]
fn hardlinked_targets_are_refused_even_when_only_one_alias_is_named() {
    use std::os::unix::fs::MetadataExt;
    let d = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    write(d.path(), "ordinary", "old\n");
    write(d.path(), "original", "before\n");
    fs::hard_link(d.path().join("original"), other.path().join("alias")).unwrap();
    let (code, v) = apply(serde_json::json!({"root":root(&d), "edits":[
        {"file":"ordinary", "ops":[{"old":"old", "new":"new"}]},
        {"file":"original", "ops":[{"old":"before", "new":"after"}]}
    ]}));
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "hardlinked_file");
    assert_eq!(v["files_written"], 0);
    assert_eq!(read(d.path(), "ordinary"), "old\n");
    assert_eq!(read(d.path(), "original"), "before\n");
    assert_eq!(read(other.path(), "alias"), "before\n");
    assert_eq!(
        fs::metadata(d.path().join("original")).unwrap().ino(),
        fs::metadata(other.path().join("alias")).unwrap().ino()
    );
}

#[cfg(unix)]
#[test]
fn verify_locks_published_files_but_allows_an_independent_apply() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "existing", "before\n");
    write(d.path(), "independent", "before\n");
    let overlap = json!({"root":root(&d), "edits":[
        {"file":"existing", "ops":[{"old":"staged", "new":"overwritten"}]},
        {"file":"created", "ops":[{"old":"staged", "new":"overwritten"}]}
    ]});
    let independent = json!({"root":root(&d), "edits":[
        {"file":"independent", "ops":[{"old":"before", "new":"survives"}]}
    ]});
    write(d.path(), "overlap.json", &overlap.to_string());
    write(d.path(), "independent.json", &independent.to_string());
    let bin = format!("'{}'", env!("CARGO_BIN_EXE_batchx").replace('\'', "'\\''"));
    let verify = format!(
        "{bin} apply < overlap.json > overlap.out; rc=$?; test \"$rc\" = 2 || exit 11; \
         {bin} apply < independent.json > independent.out || exit 12; exit 7"
    );
    let (code, v) = apply(json!({"root":root(&d), "edits":[
        {"file":"existing", "ops":[{"old":"before", "new":"staged"}]},
        {"file":"created", "create":"staged\n"}
    ], "verify":[verify], "on_verify_fail":"revert"}));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["verify"][0]["exit"], 7, "{v}");
    assert_eq!(v["reverted"], 2);
    let overlap: Value = serde_json::from_str(&read(d.path(), "overlap.out")).unwrap();
    assert_eq!(overlap["files_written"], 0);
    let errors = overlap["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{overlap}");
    assert!(errors.iter().all(|e| e["kind"] == "file_busy"), "{overlap}");
    assert_eq!(read(d.path(), "existing"), "before\n");
    assert!(!d.path().join("created").exists());
    assert_eq!(read(d.path(), "independent"), "survives\n");
}

#[test]
fn mixed_forms_run_in_fixed_order_and_abort_together() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\n");
    write(d.path(), "b", "before\n");
    let mut req = json!({"root":root(&d),
        "replace":[[".",[["a","two!","three"],["b","missing","after"]]]],
        "each":[{"after":"!", "at":[["a","two"]]}],
        "edits":[
            {"file":"a", "ops":[{"old":"one", "new":"two"}]},
            {"file":"new/sub.txt", "create":"new\n"}
        ]
    });
    let (code, v) = apply(req.clone());
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["file"], "b");
    assert_eq!(v["errors"][0]["kind"], "count_mismatch");
    assert_eq!(read(d.path(), "a"), "one\n");
    assert_eq!(read(d.path(), "b"), "before\n");
    assert!(!d.path().join("new").exists());
    req["replace"][0][1][1][1] = "before".into();
    let (code, v) = apply(req);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files_written"], 3);
    assert_eq!(v["replacements"], 4);
    assert_eq!(read(d.path(), "a"), "three\n");
    assert_eq!(read(d.path(), "b"), "after\n");
    assert_eq!(read(d.path(), "new/sub.txt"), "new\n");
}

#[test]
fn grouped_replace_runs_in_order_preserving_bytes_and_supports_revert() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "src/a", "one\r\n二，\r\n");
    write(d.path(), "b", "two");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(d.path().join("src/a"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut req = json!({"root":root(&d),"replace":[
        ["src",[["a","one\n","first\n"]]],
        [".",[["b","two","900"]]],
        ["src",[["a","first","新"]]]
    ],"dry_run":true});
    let (code, v) = apply(req.clone());
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files_written"], 0);
    assert_eq!(read(d.path(), "src/a"), "one\r\n二，\r\n");
    req["dry_run"] = false.into();
    req["verify"] = json!(["exit 7"]);
    req["on_verify_fail"] = "revert".into();
    let (code, v) = apply(req.clone());
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["reverted"], 2);
    assert_eq!(read(d.path(), "src/a"), "one\r\n二，\r\n");
    assert_eq!(read(d.path(), "b"), "two");
    req["verify"] = json!([]);
    let (code, v) = apply(req);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["files_written"], 2);
    assert_eq!(read(d.path(), "src/a"), "新\r\n二，\r\n");
    assert_eq!(read(d.path(), "b"), "900");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(d.path().join("src/a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }
}

#[test]
fn verify_without_edits_is_refused_with_a_hint_and_runs_nothing() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    for edits in [json!(null), json!([])] {
        let mut req =
            json!({"root": root(&d), "verify": ["touch ran"], "on_verify_fail": "revert"});
        if !edits.is_null() {
            req["edits"] = edits;
        }
        let (code, _, err) = batchx(&["apply"], &req.to_string());
        assert_eq!(code, 1, "{req}: {err}");
        assert!(
            err.contains("in one `apply`") && err.contains("`undo`") && err.contains("journal"),
            "{err}"
        );
        assert!(
            !d.path().join("ran").exists(),
            "verify must not run without edits"
        );
        assert_eq!(read(d.path(), "a"), "one");
    }
}

#[test]
fn verify_only_after_an_unverified_apply_keeps_its_writes_and_says_so() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\n");
    // The first apply writes without `verify`, so it has no journal and nothing to revert it.
    let (code, _, err) = batchx(
        &["apply"],
        &json!({"root": root(&d), "edits": [{"file": "a", "ops": [{"old": "one", "new": "two"}]}]})
            .to_string(),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = batchx(
        &["apply"],
        &json!({"root": root(&d), "verify": ["touch ran"], "on_verify_fail": "revert"}).to_string(),
    );
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("stay written") && err.contains("journal: true") && err.contains("re-probe"),
        "{err}"
    );
    assert!(!d.path().join("ran").exists(), "verify must not run");
    assert_eq!(read(d.path(), "a"), "two\n", "the earlier write must stay");
}

#[test]
fn grouped_replace_rejects_invalid_paths_and_malformed_requests() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    let valid = json!([[".", [["a", "one", "two"]]]]);
    for mut req in [
        json!({"replace":null}),
        json!({"replace":[]}),
        json!({"replace":valid,"each":null}),
        json!({"replace":valid,"edits":[]}),
        json!({"replace":valid,"each":[]}),
        json!({"replace":[[".",[]]]}),
        json!({"replace":[[".",[["a","one"]]]]}),
        json!({"replace":[[".",[["a","one","two",1]]]]}),
        json!({"replace":[[".",[["a","one",null]]]]}),
        json!({"replace":[[".",[["a","one","two"],["../a","two","bad"]]]]}),
        json!({"replace":[["/",[["a","one","two"]]]]}),
        json!({"replace":[["src/..",[["a","one","two"]]]]}),
        json!({"replace":[[".",[["C:\\a","one","two"]]]]}),
    ] {
        req["root"] = root(&d).into();
        let (code, _, err) = batchx(&["apply"], &req.to_string());
        assert_eq!(code, 1, "{req}: {err}");
        assert_eq!(read(d.path(), "a"), "one");
    }
}

#[test]
fn grouped_replace_aborts_on_bad_targets_before_writing() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    write(d.path(), "b", "aaa three three");
    write(d.path(), ".env", "fixture");
    for (file, old, kind) in [
        ("a", "one", "duplicate_target"),
        ("b", "missing", "count_mismatch"),
        ("b", "three", "count_mismatch"),
        ("b", "aa", "overlapping_matches"),
        (".env", "fixture", "blocked_secret_file"),
        ("new", "one", "file_not_found"),
    ] {
        let (code, v) = apply(json!({"root":root(&d),"replace":[
            [".",[["a","one","one!"]]], [".",[[file,old,"X"]]]
        ]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], kind);
        assert_eq!(v["files_written"], 0);
        assert_eq!(read(d.path(), "a"), "one");
        assert_eq!(read(d.path(), "b"), "aaa three three");
        assert!(!d.path().join("new").exists());
    }
}

#[cfg(unix)]
#[test]
fn grouped_replace_checks_canonical_paths() {
    use serde_json::json;
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    write(outside.path(), "b", "one");
    symlink("a", d.path().join("alias")).unwrap();
    symlink(outside.path().join("b"), d.path().join("out")).unwrap();
    for (file, kind) in [("alias", "duplicate_target"), ("out", "outside_root")] {
        let (code, v) = apply(json!({"root":root(&d),"replace":[
            [".",[["a","one","one!"],[file,"one","X"]]]
        ]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], kind);
        assert_eq!(read(d.path(), "a"), "one");
        assert_eq!(read(outside.path(), "b"), "one");
    }
}

#[test]
fn each_shares_one_action_across_distinct_anchors() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\r\ntwo\r\n");
    write(d.path(), "b", "three\n");
    let (code, v) = apply(serde_json::json!({"root":root(&d), "each":[
        {"after":"\nextra", "at":[["a","one"],["b","three"]]},
        {"new":"second", "at":[["a","two"]]}
    ]}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 3);
    assert_eq!(v["files_written"], 2);
    assert_eq!(read(d.path(), "a"), "one\r\nextra\r\nsecond\r\n");
    assert_eq!(read(d.path(), "b"), "three\nextra\n");
}

#[test]
fn each_refuses_the_whole_batch_on_a_bad_target() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\r\ntwo\r\n");
    write(d.path(), "b", "three three\n");
    write(d.path(), ".env", "private\n");
    for (file, old, kind) in [
        ("b", "missing", "count_mismatch"),
        ("b", "three", "count_mismatch"),
        ("./a", "one\r\ntwo", "duplicate_target"),
        (".env", "private", "blocked_secret_file"),
    ] {
        let (code, v) = apply(serde_json::json!({"root":root(&d), "each":[
            {"after":"!", "at":[["a","one\ntwo"]]},
            {"before":"?", "at":[[file,old]]}
        ]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], kind, "{v}");
        assert_eq!(read(d.path(), "a"), "one\r\ntwo\r\n");
        assert_eq!(read(d.path(), "b"), "three three\n");
        assert_eq!(read(d.path(), ".env"), "private\n");
    }
}

#[test]
fn each_dry_run_and_revert_keep_original_bytes() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\n");
    write(d.path(), "b", "two\r\n");
    let mut req = serde_json::json!({"root":root(&d), "dry_run":true,
        "each":[{"before":"extra\n", "at":[["a","one"],["b","two"]]}]});
    let (code, v) = apply(req.clone());
    assert_eq!(code, 0, "{v}");
    assert!(v["diff"].as_str().unwrap().contains("+extra"));
    assert_eq!(read(d.path(), "a"), "one\n");
    assert_eq!(read(d.path(), "b"), "two\r\n");
    req["dry_run"] = false.into();
    req["on_verify_fail"] = "revert".into();
    req["verify"] = serde_json::json!(["exit 7"]);
    let (code, v) = apply(req);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["reverted"], 2);
    assert_eq!(v["files_written"], 0);
    assert_eq!(read(d.path(), "a"), "one\n");
    assert_eq!(read(d.path(), "b"), "two\r\n");
}

#[test]
fn each_rejects_malformed_requests() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one");
    let valid = json!([{"new":"two", "at":[["a","one"]]}]);
    for mut req in [
        json!({"each":valid, "edits":[]}),
        json!({"each":[{"below":"x", "after":"y", "at":[["a","one"]]}]}),
        json!({"each":[{"below":"x\ny", "at":[["a","one"]]}]}),
        json!({"each":valid, "edits":null}),
        json!({"each":[]}),
        json!({"each":[{"after":"!", "at":[]}]}),
        json!({"each":[{"after":"!", "at":[["a"]]}]}),
        json!({"each":[{"new":"two", "at":[["a","one"]], "count":1}]}),
        json!({"each":[{"new":"two", "after":null, "at":[["a","one"]]}]}),
    ] {
        req["root"] = root(&d).into();
        let (code, _, err) = batchx(&["apply"], &req.to_string());
        assert_eq!(code, 1, "{req}: {err}");
        assert_eq!(read(d.path(), "a"), "one");
    }
}

#[test]
fn each_below_requires_a_whole_line_and_inherits_its_indent() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "\tfirst\r\nend\r\n");
    write(d.path(), "b", "  second");
    for bad in ["second", "  sec", "second missing"] {
        let (code, v) = apply(serde_json::json!({"root":root(&d), "each":[
            {"below":"note", "at":[["a","\tfirst"],["b",bad]]}
        ]}));
        assert_eq!(code, 2, "{v}");
        assert_eq!(read(d.path(), "a"), "\tfirst\r\nend\r\n");
        assert_eq!(read(d.path(), "b"), "  second");
    }
    let (code, v) = apply(serde_json::json!({"root":root(&d), "each":[
        {"below":"note", "at":[["a","\tfirst"],["b","  second"]]}
    ]}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a"), "\tfirst\r\n\tnote\r\nend\r\n");
    assert_eq!(read(d.path(), "b"), "  second\n  note");
}

#[cfg(unix)]
#[test]
fn large_batch_preserves_modes_and_restores_original_bytes_on_verify_failure() {
    use std::os::unix::fs::PermissionsExt;

    let d = tempfile::tempdir().unwrap();
    let mut targets = Vec::new();
    for i in 0..40 {
        let file = format!("file-{i}");
        let anchor = format!("original {i}");
        write(d.path(), &file, &format!("{anchor}\r\n"));
        let mode = if i % 2 == 0 { 0o755 } else { 0o640 };
        fs::set_permissions(d.path().join(&file), fs::Permissions::from_mode(mode)).unwrap();
        targets.push([file, anchor]);
    }
    let (code, response) = apply(serde_json::json!({
        "root": root(&d), "each": [{"after":"!", "at":targets}],
        "on_verify_fail":"revert", "verify":["test -x file-0 && exit 7"]
    }));
    assert_eq!(code, 3, "{response}");
    assert_eq!(response["verify"][0]["exit"], 7);
    assert_eq!(response["reverted"], 40);
    assert_eq!(response["files_written"], 0);
    for (i, [file, anchor]) in targets.iter().enumerate() {
        assert_eq!(read(d.path(), file), format!("{anchor}\r\n"));
        let expected = if i % 2 == 0 { 0o755 } else { 0o640 };
        assert_eq!(
            fs::metadata(d.path().join(file))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            expected
        );
    }
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), targets.len());
}

#[test]
fn apply_schema_lists_exactly_the_fields_the_parser_accepts() {
    let s = schema("apply");
    assert_eq!(
        props(&s["$defs"]["shared"]),
        serde_fields("apply", r#"{"root":".","each":[{"at":[],"zzz":1}]}"#)
    );
    assert_eq!(
        props(&s),
        serde_fields("apply", r#"{"root":".","edits":[],"zzz":1}"#)
    );
    assert_eq!(
        props(&s["$defs"]["edit"]),
        serde_fields("apply", r#"{"root":".","edits":[{"file":"a","zzz":1}]}"#)
    );
    assert_eq!(
        props(&s["$defs"]["op"]),
        serde_fields(
            "apply",
            r#"{"root":".","edits":[{"file":"a","ops":[{"zzz":1}]}]}"#
        )
    );
}

#[test]
fn probe_schema_lists_exactly_the_fields_the_parser_accepts() {
    let s = schema("probe");
    assert_eq!(props(&s), serde_fields("probe", r#"{"root":".","zzz":1}"#));
    assert_eq!(
        props(&s["properties"]["reads"]["items"]),
        serde_fields("probe", r#"{"root":".","reads":[{"file":"a","zzz":1}]}"#)
    );
    assert_eq!(
        props(&s["properties"]["searches"]["items"]),
        serde_fields(
            "probe",
            r#"{"root":".","searches":[{"pattern":"a","zzz":1}]}"#
        )
    );
}

#[test]
fn every_example_request_is_accepted_by_its_own_parser() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "src/a.ts",
        "const ready = Boolean(open && record);\nimport { a } from './a';\nexport function useX(\n",
    );
    let (code, out, _) = batchx(&["example", "apply"], "");
    assert_eq!(code, 0);
    let mut req: Value = serde_json::from_str(&out).unwrap();
    req["root"] = root(&d).into();
    req["dry_run"] = true.into();
    // only the file-level shape is under test: the example's anchors need not exist here
    let (code, out, err) = batchx(&["apply"], &req.to_string());
    assert!(
        !format!("{out}{err}").contains("unknown field"),
        "{out}{err}"
    );
    assert!(code == 0 || code == 2, "{out}{err}");
}

#[test]
fn hashline_and_file_listing_round_trip() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "src/a.rs", "same\r\nsame\r\nline\r\nend");
    write(d.path(), "src/b.txt", "ignored");
    write(d.path(), "src/credentials.rs", "must not be listed");
    let (code, out, err) = batchx(
        &["probe", "--format", "json"],
        &json!({"root":root(&d),
        "hashlines":true, "reads":[{"file":"src/a.rs"}], "files":[{"path":"src","glob":"*.rs"}]})
        .to_string(),
    );
    assert_eq!(code, 0, "{err}");
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["truncated"], false);
    let output = json["output"].as_str().unwrap();
    assert!(
        output.starts_with("== files src -> 1 files\nsrc/a.rs\n"),
        "{output}"
    );
    assert!(!output.contains("credentials.rs"), "{output}");
    let lines: Vec<_> = output.lines().collect();
    let snap = lines[2].split_once("if_match=").unwrap().1;
    let tag = |i: usize| lines[i + 2].split_once('|').unwrap().0;
    let mut req = json!({"root":root(&d),"edits":[{"file":"src/a.rs","if_match":snap,"ops":[
        {"from_hash":tag(3),"to_hash":tag(4),"new":"three\nfour"},
        {"at_hash":tag(2),"new":"second"}
    ]}]});
    let good = req.clone();
    req["edits"][0]["ops"][1]["at_hash"] = "2:bad".into();
    let (code, v) = apply(req);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "hashline_mismatch");
    assert_eq!(read(d.path(), "src/a.rs"), "same\r\nsame\r\nline\r\nend");
    let (code, v) = apply(good);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "src/a.rs"),
        "same\r\nsecond\r\nthree\r\nfour"
    );
}

#[test]
fn bounded_regex_is_literal_on_output_and_aborts_when_over_bound() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "a1 a2\r\n");
    let mut req = json!({"root":root(&d),"edits":[{"file":"a","ops":[{"regex":true,"old":"a[0-9]","new":"$1","max_matches":1}]}]});
    let (code, v) = apply(req.clone());
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "count_mismatch");
    assert_eq!(read(d.path(), "a"), "a1 a2\r\n");
    req["edits"][0]["ops"][0]["max_matches"] = 2.into();
    let (code, v) = apply(req);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 2);
    assert_eq!(read(d.path(), "a"), "$1 $1\r\n");
}

fn tag_for(d: &tempfile::TempDir, p: &str) -> String {
    let (code, out, err) = batchx(
        &["probe"],
        &serde_json::json!({"root":root(d),"reads":[{"file":p}]}).to_string(),
    );
    assert_eq!(code, 0, "{err}");
    out.lines()
        .next()
        .unwrap()
        .split_once("if_match=")
        .unwrap()
        .1
        .to_string()
}

#[test]
fn lifecycle_and_undo_restore_exact_bytes_and_refuse_drift() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let call = |args: &[&str], req: &str| batchx_with_state(args, req, Some(state.path()));
    write(d.path(), "old", "export old\r\n");
    write(d.path(), "extra", "remove me\n");
    write(d.path(), "import", "from old\n");
    let req = json!({"root":root(&d),"journal":true,"edits":[
        {"file":"old","if_match":tag_for(&d,"old"),"rename":"new/name","ops":[{"old":"export old","new":"export name"}]},
        {"file":"extra","if_match":tag_for(&d,"extra"),"delete":true},
        {"file":"import","ops":[{"old":"from old","new":"from new/name"}]}
    ]});
    let (code, out, err) = call(&["apply"], &req.to_string());
    assert_eq!(code, 0, "{out} {err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    let id = v["tx_id"].as_str().unwrap();
    assert!(!d.path().join("old").exists() && !d.path().join("extra").exists());
    assert_eq!(read(d.path(), "new/name"), "export name\r\n");
    write(d.path(), "extra", "external edit");
    let (code, out, err) = call(&["undo", id], "");
    assert_eq!(code, 2, "{out} {err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["not_reverted"],
        json!(["extra"])
    );
    assert_eq!(read(d.path(), "import"), "from new/name\n");
    assert_eq!(read(d.path(), "extra"), "external edit");
    fs::remove_file(d.path().join("extra")).unwrap();
    let (code, out, err) = call(&["undo", id], "");
    assert_eq!(code, 0, "{out} {err}");
    assert_eq!(read(d.path(), "old"), "export old\r\n");
    assert_eq!(read(d.path(), "extra"), "remove me\n");
    assert_eq!(read(d.path(), "import"), "from old\n");
    assert!(!d.path().join("new").exists());
    assert_eq!(call(&["undo", id], "").0, 1);
}

#[test]
fn verify_failure_reverts_rename_and_delete() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "old", "contents");
    write(d.path(), "del", "keep me");
    let req = json!({"root":root(&d),"edits":[
        {"file":"old","if_match":tag_for(&d,"old"),"rename":"sub/next"},
        {"file":"del","if_match":tag_for(&d,"del"),"delete":true}
    ],"verify":["test -f sub/next && test ! -e old && test ! -e del && exit 17"],"on_verify_fail":"revert"});
    let (code, v) = apply(req);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["verify"][0]["exit"], 17, "{v}");
    assert_eq!(v["reverted"], 3);
    assert_eq!(read(d.path(), "old"), "contents");
    assert_eq!(read(d.path(), "del"), "keep me");
    assert!(!d.path().join("sub").exists());
}

#[test]
fn structured_edits_preserve_neighbouring_comments_and_format() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "tsconfig.json", "{\r\n  // compiler notes\r\n  \"compilerOptions\": {\r\n    \"strict\": false, // keep this\r\n  },\r\n}\r\n");
    write(
        d.path(),
        "Cargo.toml",
        "# header\n[package]\nname   = 'demo' # keep\nversion = '1.0.0'\n\n[other]\nanswer = 42\n",
    );
    write(d.path(), ".github/workflows/ci.yml", "# pipeline\non: push\njobs:\n  test:\n    # runtime\n    runs-on: ubuntu-22.04 # runner\n    steps: [check, lint]\n    obsolete: true\n");
    let (code, v) = apply(json!({"root":root(&d),"edits":[
        {"file":"tsconfig.json","ops":[{"set":"/compilerOptions/strict","value":true}]},
        {"file":"Cargo.toml","ops":[{"set":"/package/version","value":"1.1.0"},{"set":"/other/more/enabled","value":true}]},
        {"file":".github/workflows/ci.yml","ops":[
            {"set":"/jobs/test/runs-on","value":"ubuntu-latest"},
            {"set":"/jobs/test/steps/-","value":"build"},
            {"delete":"/jobs/test/obsolete"}
        ]}
    ]}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "tsconfig.json"), "{\r\n  // compiler notes\r\n  \"compilerOptions\": {\r\n    \"strict\": true, // keep this\r\n  },\r\n}\r\n");
    let toml = read(d.path(), "Cargo.toml");
    assert!(
        toml.starts_with("# header\n[package]\nname   = 'demo' # keep\nversion = \"1.1.0\"\n"),
        "{toml}"
    );
    assert!(toml.contains("[other.more]\nenabled = true"), "{toml}");
    assert_eq!(read(d.path(), ".github/workflows/ci.yml"), "# pipeline\non: push\njobs:\n  test:\n    # runtime\n    runs-on: ubuntu-latest # runner\n    steps: [check, lint, build]\n");
}

#[test]
fn mcp_stdout_contains_only_protocol_and_edits_real_files() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "before\n");
    write(d.path(), "b", "before\n");
    let packet = |id: u32, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    let call = |id, name, args| packet(id, "tools/call", json!({"name":name,"arguments":args}));
    let frames = [
        packet(1, "initialize", json!({"protocolVersion":"2025-11-25"})),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        packet(2, "tools/list", json!({})),
        call(3, "probe", json!({"reads":[{"file":"a"}]})),
        call(
            4,
            "apply",
            json!({"edits":[{"file":"a","ops":[{"old":"before","new":"after"}]}]}),
        ),
        call(5, "diff_safe", json!({"a":"a","b":"b"})),
        call(
            6,
            "apply",
            json!({"edits":[{"file":"a","ops":[{"old":"after","new":"bad"}]}],"verify":["exit 1"]}),
        ),
        call(7, "probe", json!({"root":"/"})),
    ];
    let raw = frames.iter().map(|v| format!("{v}\n")).collect::<String>();
    let (code, out, err) = batchx(&["mcp", "--root", &root(&d), "--surface", "full"], &raw);
    assert_eq!(code, 0, "{err}");
    let v: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(v.len(), 7);
    assert_eq!(v[0]["result"]["protocolVersion"], "2025-11-25");
    let tools = v[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["probe", "apply", "diff_safe", "undo", "tx_list"]);
    // Codex turns a combinator on an object schema into untyped objects, so the model guesses
    // field names. No object that lists `properties` may carry one.
    fn combinators(v: &Value, at: &str, bad: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, child) in m {
                    let here = format!("{at}/{k}");
                    if m.contains_key("properties")
                        && ["anyOf", "oneOf", "allOf", "if", "then", "else", "not"]
                            .contains(&k.as_str())
                    {
                        bad.push(here.clone());
                    }
                    combinators(child, &here, bad);
                }
            }
            Value::Array(a) => a
                .iter()
                .enumerate()
                .for_each(|(i, c)| combinators(c, &format!("{at}/{i}"), bad)),
            _ => {}
        }
    }
    let mut bad = Vec::new();
    for t in tools {
        combinators(&t["inputSchema"], t["name"].as_str().unwrap(), &mut bad);
    }
    assert!(bad.is_empty(), "{bad:?}");
    let apply_props = &tools[1]["inputSchema"]["properties"];
    assert!(apply_props["edits"].is_object() && apply_props["journal"].is_object());
    // `full` lists everything, legacy forms included.
    assert!(apply_props["each"].is_object() && apply_props["replace"].is_object());
    // Property type unions survive: `glob` may still be a string or an array of strings.
    assert!(
        tools[0]["inputSchema"]["properties"]["searches"]["items"]["properties"]["glob"]["oneOf"]
            .is_array()
    );
    // Strict `--root`: no tool offers a per-call root.
    assert!(tools
        .iter()
        .all(|t| t["inputSchema"]["properties"].get("root").is_none()));
    assert!(v[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("1:before"));
    assert_eq!(v[3]["result"]["structuredContent"]["files_written"], 1);
    assert!(v[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("-after"));
    assert_eq!(v[5]["result"]["isError"], true);
    assert_eq!(v[6]["result"]["isError"], true);
    assert_eq!(read(d.path(), "a"), "after\n");
}

#[test]
fn jsonc_appends_after_inline_comment_and_refuses_invalid_trailing_comma() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    for (comma, result_comma) in [("", ""), (",", ",")] {
        let before = format!("{{\n  \"old\": 1{comma} // belongs to old\n}}\n");
        write(d.path(), "a.jsonc", &before);
        let (code, v) = apply(json!({"root":root(&d), "edits":[{"file":"a.jsonc","ops":[
            {"set":"/new","value":2}
        ]}]}));
        assert_eq!(code, 0, "{v}");
        assert_eq!(
            read(d.path(), "a.jsonc"),
            format!("{{\n  \"old\": 1, // belongs to old\n  \"new\": 2{result_comma}\n}}\n")
        );
    }
    let bad = "{\"a\":1,,}";
    write(d.path(), "a.jsonc", bad);
    let (code, v) = apply(
        json!({"root":root(&d), "edits":[{"file":"a.jsonc","ops":[{"set":"/a","value":2}]}]}),
    );
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "json_parse_error");
    assert_eq!(read(d.path(), "a.jsonc"), bad);
}

/// Zed, VS Code and others keep comments and trailing commas in a plain `.json` file.
#[test]
fn plain_json_with_comments_and_trailing_commas_is_edited_as_jsonc() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let before = "{\n\t\"a\": {\n\t\t\"b\": true,\n\t},\n\t// keep me\n\t\"c\": 1,\n}\n";
    write(d.path(), "settings.json", before);
    let (code, v) = apply(
        json!({"root": root(&d), "edits": [{"file": "settings.json", "ops": [
            {"set": "/a/d", "value": 2}, {"set": "/c", "value": 3}
        ]}]}),
    );
    assert_eq!(code, 0, "{v}");
    let after = read(d.path(), "settings.json");
    assert!(
        after.contains("// keep me") && after.contains("\"d\": 2") && after.contains("\"c\": 3"),
        "{after}"
    );
    assert!(after.contains("\"b\": true,"), "{after}");

    // text that is neither JSON nor JSONC still fails and is left alone
    let bad = "{\"a\":1,,}";
    write(d.path(), "bad.json", bad);
    let (code, v) = apply(
        json!({"root": root(&d), "edits": [{"file": "bad.json", "ops": [
            {"set": "/a", "value": 2}
        ]}]}),
    );
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "json_parse_error");
    assert_eq!(read(d.path(), "bad.json"), bad);
}

#[test]
#[cfg(unix)]
fn mcp_runs_verify_by_default_reverts_a_failed_check_and_no_verify_turns_it_off() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\n");
    let edits = json!([{"file": "a", "ops": [{"old": "one", "new": "two"}]}]);
    let tool_props = |r: &[Value]| -> Value {
        r[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "apply")
            .unwrap()["inputSchema"]["properties"]
            .clone()
    };

    // no flag: verify is listed, a failing check reverts by default, `keep` is still honoured
    let r = mcp_session(
        &["mcp", "--root", &root(&d)],
        &[
            mcp_init(1, false),
            mcp_frame(2, "tools/list", json!({})),
            mcp_call(3, "apply", json!({"edits": edits, "verify": ["exit 1"]})),
            mcp_call(
                4,
                "apply",
                json!({"edits": edits, "verify": ["exit 1"], "on_verify_fail": "keep"}),
            ),
        ],
        None,
        &[],
    );
    let props = tool_props(&r[..]);
    assert!(
        props.get("verify").is_some() && props.get("on_verify_fail").is_some(),
        "{props}"
    );
    let first = &r[2]["result"]["structuredContent"];
    assert_eq!(first["status"], "verify_failed", "{first}");
    assert_eq!(first["reverted"], 1, "{first}");
    assert_eq!(
        read(d.path(), "a"),
        "two\n",
        "keep must leave the edit in place"
    );

    // --no-verify: not listed, refused with a pointer to the host shell, nothing written
    write(d.path(), "a", "one\n");
    let r = mcp_session(
        &["mcp", "--root", &root(&d), "--no-verify"],
        &[
            mcp_init(1, false),
            mcp_frame(2, "tools/list", json!({})),
            mcp_call(3, "apply", json!({"edits": edits, "verify": ["touch ran"]})),
        ],
        None,
        &[],
    );
    assert!(tool_props(&r[..]).get("verify").is_none());
    assert_eq!(r[2]["result"]["isError"], true, "{}", r[2]);
    assert!(
        mcp_text(&r[2]).contains("--no-verify"),
        "{}",
        mcp_text(&r[2])
    );
    assert_eq!(read(d.path(), "a"), "one\n");
    assert!(!d.path().join("ran").exists());

    // an older config that still passes --allow-verify keeps working
    let r = mcp_session(
        &["mcp", "--root", &root(&d), "--allow-verify"],
        &[
            mcp_init(1, false),
            mcp_call(2, "apply", json!({"edits": edits, "verify": ["true"]})),
        ],
        None,
        &[],
    );
    assert_eq!(
        r[1]["result"]["structuredContent"]["status"], "applied",
        "{}",
        r[1]
    );
}

#[test]
fn lifecycle_never_clobbers_existing_destination_or_accepts_stale_source() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "old", "before");
    write(d.path(), "existing", "untouched");
    let tag = tag_for(&d, "old");
    let rename =
        |dest| json!({"root":root(&d), "edits":[{"file":"old","if_match":tag,"rename":dest}]});
    for (dest, kind) in [
        ("existing", "already_exists"),
        (".env", "blocked_secret_file"),
        ("../outside", "outside_root"),
    ] {
        let (code, v) = apply(rename(dest));
        assert_eq!(code, 2, "{v}");
        assert_eq!(v["errors"][0]["kind"], kind, "{v}");
    }
    write(d.path(), "old", "concurrent edit");
    let (code, v) = apply(rename("new"));
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "stale_file");
    assert_eq!(read(d.path(), "old"), "concurrent edit");
    assert_eq!(read(d.path(), "existing"), "untouched");
    assert!(!d.path().join("new").exists());
}

fn hashlines(d: &tempfile::TempDir, file: &str) -> (String, Vec<String>) {
    let probe = serde_json::json!({"root": root(d), "hashlines": true, "reads": [{"file": file}]});
    let (code, out, err) = batchx(&["probe"], &probe.to_string());
    assert_eq!(code, 0, "{err}");
    let snap = out
        .lines()
        .next()
        .unwrap()
        .split_once("if_match=")
        .unwrap()
        .1;
    let tags = out
        .lines()
        .filter_map(|l| l.split_once('|'))
        .map(|(tag, _)| tag.to_string())
        .collect();
    (snap.to_string(), tags)
}

#[test]
fn hashline_ops_resolve_on_the_snapshot_in_any_order_with_inserts() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\ntwo\nthree\nfour\nfive\n");
    let (snap, t) = hashlines(&d, "a.txt");
    // Top-down, with a literal op listed first: hashline ops still address the probed lines.
    let (code, v) = apply(
        json!({"root": root(&d), "edits": [{"file": "a.txt", "if_match": snap, "ops": [
            {"old": "three", "new": "3"},
            {"at_hash": t[0], "new": "ONE"},
            {"at_hash": t[1], "insert_after": "two-and-half\n"},
            {"at_hash": t[3], "insert_before": "before-four"},
            {"from_hash": t[3], "to_hash": t[4], "new": "FOURFIVE"}
        ]}]}),
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 5);
    assert_eq!(
        read(d.path(), "a.txt"),
        "ONE\ntwo\ntwo-and-half\n3\nbefore-four\nFOURFIVE\n"
    );
}

#[test]
fn hashline_overlap_aborts_and_a_mismatch_points_at_the_moved_line() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let body = "one\ntwo\nthree\nfour\nfive\n";
    write(d.path(), "a.txt", body);
    let (snap, t) = hashlines(&d, "a.txt");
    let run = |ops: Value| {
        apply(json!({"root": root(&d), "edits": [{"file": "a.txt", "if_match": snap, "ops": ops}]}))
    };
    let (code, v) = run(json!([
        {"from_hash": t[1], "to_hash": t[2], "new": "x"},
        {"at_hash": t[2], "new": "y"}
    ]));
    assert_eq!(
        (code, v["errors"][0]["kind"].as_str()),
        (2, Some("hashline_overlap")),
        "{v}"
    );
    assert_eq!(v["errors"][0]["op"], 1);
    let (code, v) = run(json!([
        {"from_hash": t[1], "to_hash": t[3], "new": "x"},
        {"at_hash": t[2], "insert_after": "y"}
    ]));
    assert_eq!(
        (code, v["errors"][0]["kind"].as_str()),
        (2, Some("hashline_overlap")),
        "{v}"
    );
    // Right content hash, wrong line number.
    let moved = format!("2:{}", t[3].split_once(':').unwrap().1);
    let (code, v) = run(json!([{"at_hash": moved, "new": "x"}]));
    assert_eq!(
        (code, v["errors"][0]["kind"].as_str()),
        (2, Some("hashline_mismatch")),
        "{v}"
    );
    assert_eq!(v["errors"][0]["matches_at"], json!([4]));
    let hint = v["errors"][0]["hint"].as_str().unwrap();
    assert!(
        hint.contains("line 2 is `two`") && hint.contains(&format!("use `{}`", t[3])),
        "{hint}"
    );
    // No snapshot, no hashline ops.
    let (code, v) = apply(
        json!({"root": root(&d), "edits": [{"file": "a.txt", "ops": [{"at_hash": t[0], "new": "x"}]}]}),
    );
    assert_eq!(
        (code, v["errors"][0]["kind"].as_str()),
        (2, Some("hashline_requires_snapshot")),
        "{v}"
    );
    assert_eq!(read(d.path(), "a.txt"), body);
}

#[test]
fn hashline_insert_after_the_last_unterminated_line_keeps_crlf_and_no_final_newline() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "a\r\nb");
    let (snap, t) = hashlines(&d, "a.txt");
    let (code, v) = apply(
        json!({"root": root(&d), "edits": [{"file": "a.txt", "if_match": snap, "ops": [
            {"at_hash": t[1], "insert_after": "c\nd"},
            {"at_hash": t[0], "insert_before": "top"}
        ]}]}),
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.txt"), "top\r\na\r\nb\r\nc\r\nd");
}

#[test]
fn undo_last_list_dry_run_and_root_scope() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let call = |args: &[&str], req: &str| batchx_with_state(args, req, Some(state.path()));
    let json_out =
        |out: &str| serde_json::from_str::<Value>(out).unwrap_or_else(|_| panic!("{out}"));
    write(d.path(), "a", "one\n");
    write(d.path(), "b", "one\n");
    let mut ids = Vec::new();
    for file in ["a", "b"] {
        let req = json!({"root": root(&d), "journal": true, "edits": [{"file": file, "ops": [{"old": "one", "new": "two"}]}]});
        let (code, out, err) = call(&["apply"], &req.to_string());
        assert_eq!(code, 0, "{out}{err}");
        ids.push(json_out(&out)["tx_id"].as_str().unwrap().to_owned());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let (code, out, err) = call(&["undo", "--list"], "");
    assert_eq!(code, 0, "{err}");
    let listed = json_out(&out);
    let txs = listed["transactions"].as_array().unwrap();
    assert_eq!(txs.len(), 2, "{out}");
    assert_eq!(
        (txs[0]["tx_id"].as_str(), txs[1]["tx_id"].as_str()),
        (Some(&*ids[1]), Some(&*ids[0]))
    );
    assert_eq!(txs[0]["files"], json!(["b"]));
    let (_, out, _) = call(&["undo", "--list", "--root", &root(&other)], "");
    assert_eq!(json_out(&out)["transactions"], json!([]));

    let (code, out, _) = call(&["undo", "--last", "--root", &root(&other)], "");
    assert_eq!(code, 1, "{out}");
    let (code, out, err) = call(&["undo", "--last", "--dry-run"], "");
    assert_eq!(code, 0, "{out}{err}");
    let v = json_out(&out);
    assert_eq!(
        (v["status"].as_str(), v["tx_id"].as_str()),
        (Some("undo_dry_run_ok"), Some(&*ids[1])),
        "{out}"
    );
    assert_eq!(v["files"], json!(["b"]));
    assert_eq!(read(d.path(), "b"), "two\n");

    for (file, id) in [("b", &ids[1]), ("a", &ids[0])] {
        let (code, out, err) = call(&["undo", "--last", "--root", &root(&d)], "");
        assert_eq!(code, 0, "{out}{err}");
        assert_eq!(json_out(&out)["tx_id"].as_str(), Some(id.as_str()));
        assert_eq!(read(d.path(), file), "one\n");
    }
    assert_eq!(call(&["undo", "--last"], "").0, 1);
    // Exactly one target is required.
    assert_eq!(call(&["undo"], "").0, 2);
    assert_eq!(call(&["undo", "--last", "--list"], "").0, 2);
    assert_eq!(call(&["undo", &ids[0], "--last"], "").0, 2);
}

#[cfg(unix)]
fn mcp_session(
    args: &[&str],
    frames: &[Value],
    cwd: Option<&Path>,
    env: &[(&str, &Path)],
) -> Vec<Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_batchx"));
    cmd.env("XDG_STATE_HOME", default_state())
        .env("BATCHX_TELEMETRY", "0")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().unwrap();
    let raw: String = frames.iter().map(|v| format!("{v}\n")).collect();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(raw.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn mcp_frame(id: u32, method: &str, params: Value) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn mcp_call(id: u32, name: &str, args: Value) -> Value {
    mcp_frame(
        id,
        "tools/call",
        serde_json::json!({"name": name, "arguments": args}),
    )
}

fn mcp_init(id: u32, roots: bool) -> Value {
    let capabilities = if roots {
        serde_json::json!({"roots": {}})
    } else {
        serde_json::json!({})
    };
    mcp_frame(
        id,
        "initialize",
        serde_json::json!({"protocolVersion": "2025-11-25", "capabilities": capabilities}),
    )
}

#[cfg(unix)]
fn mcp_initialized() -> Value {
    serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

#[cfg(unix)]
fn mcp_roots_reply(n: u32, dirs: &[&str]) -> Value {
    let roots: Vec<_> = dirs
        .iter()
        .map(|d| serde_json::json!({"uri": format!("file://{d}")}))
        .collect();
    serde_json::json!({"jsonrpc": "2.0", "id": format!("batchx-roots-{n}"), "result": {"roots": roots}})
}

fn mcp_text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"].as_str().unwrap()
}

#[test]
#[cfg(unix)]
fn mcp_core_and_edit_list_a_small_schema_but_accept_every_field() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a", "one\ntwo\n");
    let r = mcp_session(
        &["mcp", "--root", &root(&d)],
        &[
            mcp_init(1, false),
            mcp_call(
                2,
                "apply",
                json!({"diff": true, "durable": true, "replace": [[".", [["a", "one", "uno"]]]]}),
            ),
            mcp_call(
                3,
                "apply",
                json!({"each": [{"after": "!", "at": [["a", "two"]]}]}),
            ),
        ],
        None,
        &[],
    );
    assert_eq!(r[1]["result"]["structuredContent"]["files_written"], 1);
    assert!(mcp_text(&r[1]).contains("+uno"), "{}", mcp_text(&r[1]));
    assert_eq!(r[2]["result"]["structuredContent"]["files_written"], 1);
    assert_eq!(
        std::fs::read_to_string(d.path().join("a")).unwrap(),
        "uno\ntwo!\n"
    );

    let listed = |surface: &str| -> Vec<Value> {
        let r = mcp_session(
            &["mcp", "--root", &root(&d), "--surface", surface],
            &[mcp_init(1, false), mcp_frame(2, "tools/list", json!({}))],
            None,
            &[],
        );
        r[1]["result"]["tools"].as_array().unwrap().clone()
    };
    let size = |tools: &[Value]| serde_json::to_string(tools).unwrap().len();
    let (core, edit, full) = (listed("core"), listed("edit"), listed("full"));
    let names = |tools: &[Value]| -> Vec<String> {
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names(&core), ["probe", "apply", "undo"]);
    assert_eq!(names(&edit), ["apply"]);
    assert_eq!(names(&full).len(), 5);
    // The point of the surfaces: the model pays for these bytes on every turn.
    assert!(size(&core) < 5_000, "core {}", size(&core));
    assert!(size(&edit) < 2_500, "edit {}", size(&edit));
    assert!(size(&core) * 2 < size(&full));
    // No legacy forms, knobs or hashline ops in the schema the model sees.
    let core_apply = serde_json::to_string(&core[1]["inputSchema"]).unwrap();
    for hidden in [
        "\"each\"",
        "\"replace\"",
        "\"diff\"",
        "\"durable\"",
        "\"verify_output\"",
        "at_hash",
        "return_hashlines",
        "$schema",
    ] {
        assert!(!core_apply.contains(hidden), "{hidden} is listed");
    }
    let edit_apply = serde_json::to_string(&edit[0]["inputSchema"]).unwrap();
    for hidden in ["if_match", "\"rename\"", "\"journal\""] {
        assert!(!edit_apply.contains(hidden), "{hidden} is listed");
    }
    // A property that is named like a validator keyword survives.
    assert!(
        core[0]["inputSchema"]["properties"]["searches"]["items"]["properties"]["pattern"]
            .is_object()
    );
    // `resume` is a way to call apply without `edits`, so nothing is required.
    assert!(core[1]["inputSchema"]["required"].is_null());
    // After a reverted verify failure the model must learn that `retry` + `resume` is the fix, not a full resend.
    let core_apply_desc = core[1]["description"].as_str().unwrap();
    assert!(
        core_apply_desc.contains("verify failure"),
        "{core_apply_desc}"
    );
    assert!(
        core_apply_desc.contains("{resume: retry, patch}"),
        "{core_apply_desc}"
    );
    // Tools a surface does not list are refused.
    let r = mcp_session(
        &["mcp", "--root", &root(&d), "--surface", "edit"],
        &[
            mcp_init(1, false),
            mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
        ],
        None,
        &[],
    );
    assert!(
        r[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool"),
        "{}",
        r[1]
    );
}

#[test]
fn mcp_undo_and_tx_list_are_scoped_to_the_root() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a", "before\n");
    write(other.path(), "x", "before\n");
    let req = json!({"root": root(&other), "journal": true, "edits": [{"file": "x", "ops": [{"old": "before", "new": "after"}]}]});
    let (code, out, err) = batchx_with_state(&["apply"], &req.to_string(), Some(state.path()));
    assert_eq!(code, 0, "{out}{err}");
    let foreign = serde_json::from_str::<Value>(&out).unwrap()["tx_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let edit = json!({"journal": true, "edits": [{"file": "a", "ops": [{"old": "before", "new": "after"}]}]});
    let frames = [
        mcp_init(1, false),
        mcp_call(2, "apply", edit),
        mcp_call(3, "tx_list", json!({})),
        mcp_call(4, "undo", json!({"tx_id": foreign})),
        mcp_call(5, "undo", json!({"dry_run": true})),
        mcp_call(6, "undo", json!({})),
        mcp_call(7, "tx_list", json!({})),
        mcp_call(8, "undo", json!({})),
        mcp_call(9, "undo", json!({"root": "/"})),
    ];
    let raw: String = frames.iter().map(|v| format!("{v}\n")).collect();
    let (code, out, err) = batchx_with_state(
        &["mcp", "--root", &root(&d), "--surface", "full"],
        &raw,
        Some(state.path()),
    );
    assert_eq!(code, 0, "{err}");
    let v: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let id = v[1]["result"]["structuredContent"]["tx_id"]
        .as_str()
        .unwrap();
    // The list holds this root's transaction only, not the one made under another root.
    let listed = &v[2]["result"]["structuredContent"]["transactions"];
    assert_eq!(
        (
            listed.as_array().unwrap().len(),
            listed[0]["tx_id"].as_str()
        ),
        (1, Some(id)),
        "{listed}"
    );
    assert_eq!(v[3]["result"]["isError"], true);
    assert!(
        mcp_text(&v[3]).contains("different workspace root"),
        "{}",
        mcp_text(&v[3])
    );
    assert_eq!(
        v[4]["result"]["structuredContent"]["status"],
        "undo_dry_run_ok"
    );
    assert_eq!(v[5]["result"]["structuredContent"]["status"], "undone");
    assert_eq!(
        v[6]["result"]["structuredContent"]["transactions"],
        json!([])
    );
    assert_eq!(v[7]["result"]["isError"], true);
    assert_eq!(v[8]["result"]["isError"], true);
    assert_eq!(read(d.path(), "a"), "before\n");
    assert_eq!(read(other.path(), "x"), "after\n");
}

#[cfg(unix)]
#[test]
fn mcp_uses_client_roots_defers_early_calls_and_refuses_other_directories() {
    use serde_json::json;
    let d1 = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(d1.path(), "a", "alpha\n");
    write(d1.path(), "sub/s", "sub\n");
    write(d2.path(), "b", "beta\n");
    let (r1, r2, out_dir) = (root(&d1), root(&d2), root(&outside));
    let frames = [
        mcp_init(1, true),
        mcp_initialized(),
        // Sent before the client answers roots/list: held until it does.
        mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
        mcp_call(3, "probe", json!({"root": r1, "reads": [{"file": "a"}]})),
        mcp_roots_reply(1, &[&r1, &r2]),
        mcp_call(4, "probe", json!({"root": r2, "reads": [{"file": "b"}]})),
        mcp_call(
            5,
            "probe",
            json!({"root": format!("{r1}/sub"), "reads": [{"file": "s"}]}),
        ),
        mcp_call(
            6,
            "probe",
            json!({"root": out_dir, "reads": [{"file": "a"}]}),
        ),
        mcp_call(
            7,
            "probe",
            json!({"root": "relative", "reads": [{"file": "a"}]}),
        ),
        mcp_call(8, "tx_list", json!({})),
    ];
    let v = mcp_session(&["mcp", "--surface", "full"], &frames, None, &[]);
    assert_eq!(v.len(), 9, "{v:?}");
    assert_eq!(v[1]["method"], "roots/list");
    assert_eq!(v[1]["id"], "batchx-roots-1");
    assert_eq!(
        (v[2]["id"].as_u64(), v[2]["result"]["isError"].as_bool()),
        (Some(2), Some(true))
    );
    assert!(
        mcp_text(&v[2]).contains("several workspace roots"),
        "{}",
        mcp_text(&v[2])
    );
    assert!(mcp_text(&v[3]).contains("1:alpha"), "{}", mcp_text(&v[3]));
    assert!(mcp_text(&v[4]).contains("1:beta"), "{}", mcp_text(&v[4]));
    assert!(mcp_text(&v[5]).contains("1:sub"), "{}", mcp_text(&v[5]));
    assert!(
        mcp_text(&v[6]).contains("outside the workspace roots"),
        "{}",
        mcp_text(&v[6])
    );
    assert!(mcp_text(&v[7]).contains("absolute"), "{}", mcp_text(&v[7]));
    assert_eq!(v[8]["result"]["isError"], false);
    // A client that shares roots sees an optional per-call root in every tool.
    let listed = mcp_session(
        &["mcp"],
        &[mcp_init(1, false), mcp_frame(2, "tools/list", json!({}))],
        Some(d1.path()),
        &[],
    );
    for tool in listed[1]["result"]["tools"].as_array().unwrap() {
        assert!(
            tool["inputSchema"]["properties"]["root"].is_object(),
            "{tool}"
        );
        let required = tool["inputSchema"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!required.iter().any(|r| r == "root"), "{tool}");
    }
}

#[cfg(unix)]
#[test]
fn mcp_follows_roots_list_changed_and_falls_back_to_the_working_directory() {
    use serde_json::json;
    let d1 = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    write(d1.path(), "a", "alpha\n");
    write(d2.path(), "b", "beta\n");
    let (r1, r2) = (root(&d1), root(&d2));
    let frames = [
        mcp_init(1, true),
        mcp_initialized(),
        mcp_roots_reply(1, &[&r1]),
        mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
        json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}),
        mcp_roots_reply(2, &[&r2]),
        mcp_call(3, "probe", json!({"reads": [{"file": "b"}]})),
    ];
    let v = mcp_session(&["mcp"], &frames, None, &[]);
    assert_eq!(v.len(), 5, "{v:?}");
    assert_eq!(
        (v[1]["method"].as_str(), v[1]["id"].as_str()),
        (Some("roots/list"), Some("batchx-roots-1"))
    );
    assert!(mcp_text(&v[2]).contains("1:alpha"), "{}", mcp_text(&v[2]));
    assert_eq!(v[3]["id"], "batchx-roots-2");
    assert!(mcp_text(&v[4]).contains("1:beta"), "{}", mcp_text(&v[4]));

    // No roots capability: the server's own working directory is the workspace, and nothing else.
    let frames = [
        mcp_init(1, false),
        mcp_initialized(),
        mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
        mcp_call(3, "probe", json!({"root": "/", "reads": [{"file": "a"}]})),
    ];
    let v = mcp_session(&["mcp"], &frames, Some(d1.path()), &[]);
    assert_eq!(v.len(), 3, "{v:?}");
    assert!(mcp_text(&v[1]).contains("1:alpha"), "{}", mcp_text(&v[1]));
    assert_eq!(v[2]["result"]["isError"], true);

    // A home directory is too broad to adopt; so is a client whose roots/list fails.
    let frames = [
        mcp_init(1, true),
        mcp_initialized(),
        json!({"jsonrpc": "2.0", "id": "batchx-roots-1", "error": {"code": -32601, "message": "no"}}),
        mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
    ];
    let v = mcp_session(&["mcp"], &frames, Some(d1.path()), &[("HOME", d1.path())]);
    assert_eq!(v.len(), 3, "{v:?}");
    assert_eq!(v[2]["result"]["isError"], true);
    assert!(
        mcp_text(&v[2]).contains("no workspace root"),
        "{}",
        mcp_text(&v[2])
    );
}

#[cfg(unix)]
#[test]
fn mcp_allow_root_serves_a_client_that_shares_no_roots_from_home() {
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join("proj");
    std::fs::create_dir_all(proj.join("app")).unwrap();
    write(&proj.join("app"), "a", "alpha\n");
    let outside = tempfile::tempdir().unwrap();
    let (parent, app) = (
        proj.display().to_string(),
        proj.join("app").display().to_string(),
    );
    let frames = [
        mcp_init(1, false),
        mcp_initialized(),
        mcp_call(2, "probe", json!({"root": app, "reads": [{"file": "a"}]})),
        mcp_call(
            3,
            "probe",
            json!({"root": root(&outside), "reads": [{"file": "a"}]}),
        ),
    ];
    let args = ["mcp", "--allow-root", parent.as_str()];
    let v = mcp_session(&args, &frames, Some(home.path()), &[("HOME", home.path())]);
    assert_eq!(v.len(), 3, "{v:?}");
    assert!(mcp_text(&v[1]).contains("1:alpha"), "{}", mcp_text(&v[1]));
    assert_eq!(v[2]["result"]["isError"], true);
    assert!(
        mcp_text(&v[2]).contains("outside the workspace roots"),
        "{}",
        mcp_text(&v[2])
    );
    // an allowed parent is never a workspace by itself: a call must name a directory inside it
    let frames = [
        mcp_init(1, false),
        mcp_initialized(),
        mcp_call(2, "probe", json!({"reads": [{"file": "a"}]})),
    ];
    let v = mcp_session(&args, &frames, Some(home.path()), &[("HOME", home.path())]);
    assert_eq!(v[1]["result"]["isError"], true, "{v:?}");
    assert!(
        mcp_text(&v[1]).contains("pass `root`"),
        "{}",
        mcp_text(&v[1])
    );
    let (code, _, err) = batchx(&["mcp", "--allow-root", "/nonexistent-x"], "");
    assert_ne!(code, 0);
    assert!(err.contains("does not exist"), "{err}");
}

fn probe_text(req: Value) -> String {
    let (code, out, err) = batchx(&["probe"], &req.to_string());
    assert_eq!(code, 0, "{out}{err}");
    out
}

/// The `if_match` a fresh probe reports for `file`.
fn probe_tag(d: &tempfile::TempDir, file: &str) -> String {
    let out = probe_text(serde_json::json!({"root": root(d), "reads": [{"file": file, "end": 1}]}));
    out.split_once("if_match=")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .to_string()
}

const SEVEN: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

#[test]
fn success_returns_the_next_if_match_and_tagged_lines_so_a_follow_up_needs_no_probe() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", SEVEN);
    let (code, v) = apply(json!({"root": root(&d), "return_hashlines": true,
        "edits": [{"file": "a.txt", "ops": [{"old": "four", "new": "FOUR"}]}]}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["after_tags"]["a.txt"], probe_tag(&d, "a.txt"), "{v}");
    let rows: Vec<&str> = v["after_lines"]["a.txt"]
        .as_str()
        .unwrap()
        .lines()
        .collect();
    assert_eq!(rows.len(), 5, "{v}");
    assert!(
        rows[0].ends_with("|two") && rows[4].ends_with("|six"),
        "{v}"
    );
    let tag = rows[2].strip_suffix("|FOUR").unwrap();
    assert!(tag.starts_with("4:"), "{v}");

    // the second edit uses only what the first reply said
    let (code, v2) = apply(json!({"root": root(&d), "edits": [{"file": "a.txt",
        "if_match": v["after_tags"]["a.txt"], "ops": [{"at_hash": tag, "new": "4"}]}]}));
    assert_eq!(code, 0, "{v2}");
    assert_eq!(read(d.path(), "a.txt"), SEVEN.replace("four", "4"));
    assert_ne!(v2["after_tags"]["a.txt"], v["after_tags"]["a.txt"]);
    assert!(
        v2.get("after_lines").is_none(),
        "tagged lines are opt-in: {v2}"
    );
}

#[test]
fn after_state_is_read_back_after_verify_and_survives_a_failed_check() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", SEVEN);
    // verify rewrites the file, like a formatter would
    let (code, v) = apply(json!({"root": root(&d), "return_hashlines": true,
        "edits": [{"file": "a.txt", "ops": [{"old": "two", "new": "TWO"}]}],
        "verify": ["printf 'appended\\n' >> a.txt", "false"]}));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["status"], "verify_failed");
    assert_eq!(v["after_tags"]["a.txt"], probe_tag(&d, "a.txt"), "{v}");
    let tagged = v["after_lines"]["a.txt"].as_str().unwrap();
    assert!(tagged.contains("|TWO\n"), "{v}");
    // what verify rewrote shows up too: the lines are the final bytes, not what batchx staged
    assert!(tagged.contains("|appended\n"), "{v}");
}

#[test]
fn no_after_state_for_dry_run_revert_delete_or_a_bulk_apply() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", SEVEN);
    let edit = json!([{"file": "a.txt", "ops": [{"old": "one", "new": "1"}]}]);
    let (code, v) = apply(json!({"root": root(&d), "dry_run": true, "edits": edit}));
    assert_eq!(code, 0, "{v}");
    assert!(v.get("after_tags").is_none(), "{v}");
    let (code, v) = apply(json!({"root": root(&d), "edits": edit,
        "verify": ["false"], "on_verify_fail": "revert"}));
    assert_eq!(code, 3, "{v}");
    assert!(
        v.get("after_tags").is_none() && v["reverted"].is_number(),
        "{v}"
    );
    assert_eq!(read(d.path(), "a.txt"), SEVEN);

    write(d.path(), "gone.txt", "x\n");
    write(d.path(), "old.txt", "y\n");
    let (code, v) = apply(json!({"root": root(&d), "edits": [
        {"file": "gone.txt", "if_match": probe_tag(&d, "gone.txt"), "delete": true},
        {"file": "old.txt", "if_match": probe_tag(&d, "old.txt"), "rename": "new.txt"},
        {"file": "made.txt", "create": "z\n"}]}));
    assert_eq!(code, 0, "{v}");
    let tags = v["after_tags"].as_object().unwrap();
    let mut files: Vec<_> = tags.keys().map(String::as_str).collect();
    files.sort_unstable();
    assert_eq!(files, ["made.txt", "new.txt"], "{v}");
    assert_eq!(tags["new.txt"], probe_tag(&d, "new.txt"));

    let many: Vec<Value> = (0..9)
        .map(|i| {
            write(d.path(), &format!("f{i}.ts"), "const a = 1;\n");
            json!({"file": format!("f{i}.ts"), "ops": [{"old": "1", "new": "2"}]})
        })
        .collect();
    let (code, v) = apply(json!({"root": root(&d), "edits": many, "return_hashlines": true}));
    assert_eq!(code, 0, "{v}");
    assert!(
        v.get("after_tags").is_none() && v.get("after_lines").is_none(),
        "{v}"
    );
    assert_eq!(v["after_omitted"], 9);
}

#[test]
fn after_lines_cover_each_hunk_and_are_capped() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let body: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    write(d.path(), "a.txt", &body);
    let (code, v) = apply(
        json!({"root": root(&d), "return_hashlines": true, "edits": [{"file": "a.txt",
        "ops": [{"old": "line 3\n", "new": "three\n"}, {"old": "line 30\n", "new": "thirty\n"}]}]}),
    );
    assert_eq!(code, 0, "{v}");
    let tagged = v["after_lines"]["a.txt"].as_str().unwrap();
    assert_eq!(tagged.matches("--\n").count(), 1, "two hunks: {tagged}");
    assert_eq!(tagged.lines().count(), 5 + 1 + 5, "{tagged}");

    let big: String = (1..=600).map(|i| format!("row number {i}\n")).collect();
    let (code, v) = apply(json!({"root": root(&d), "return_hashlines": true,
        "edits": [{"file": "b.txt", "create": big}]}));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["after_lines_truncated"], true, "{v}");
    assert!(
        v["after_lines"]["b.txt"].as_str().unwrap().len() <= 3000,
        "{v}"
    );
    assert!(v["after_tags"]["b.txt"].is_string(), "{v}");
}

#[test]
fn outline_lists_definitions_with_tags_that_an_edit_accepts() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let mut src = String::from("use std::fs;\n\n");
    for i in 0..300 {
        src.push_str(&format!("fn f{i}() {{\n"));
        for j in 0..13 {
            src.push_str(&format!("    let v{j} = {i} + {j};\n"));
        }
        src.push_str("}\n\n");
    }
    write(d.path(), "src/lib.rs", &src);
    let full = probe_text(json!({"root": root(&d), "max_total_bytes": 1_000_000,
        "reads": [{"file": "src/lib.rs", "start": 1, "end": 5000}]}));

    let out = probe_text(json!({"root": root(&d), "hashlines": true,
        "reads": [{"file": "src/lib.rs", "outline": true, "start": 3, "end": 40}]}));
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("== outline src/lib.rs:3-40 (of 4802, 3 definitions) if_match="),
        "{out}"
    );
    assert!(
        lines[1].ends_with("|fn f0() {") && lines[2].ends_with("|fn f1() {"),
        "{out}"
    );
    assert_eq!(lines.len(), 4, "{out}");

    let whole = probe_text(json!({"root": root(&d), "hashlines": true,
        "reads": [{"file": "src/lib.rs", "outline": true}]}));
    assert!(
        whole.contains("(of 4802, 300 definitions)") && !whole.contains("more;"),
        "{whole}"
    );
    assert!(
        whole.len() * 5 < full.len(),
        "an outline is much smaller than the text: {} vs {}",
        whole.len(),
        full.len()
    );

    // outline tags are line tags: jump straight to f2 and rename it
    let header = lines[0].split_once("if_match=").unwrap().1;
    let f2 = whole.lines().find(|l| l.ends_with("|fn f2() {")).unwrap();
    let tag = f2.split_once('|').unwrap().0;
    let (code, v) = apply(json!({"root": root(&d), "edits": [{"file": "src/lib.rs",
        "if_match": header, "ops": [{"at_hash": tag, "new": "fn renamed() {"}]}]}));
    assert_eq!(code, 0, "{v}");
    assert!(read(d.path(), "src/lib.rs").contains("fn renamed() {\n    let v0 = 2 + 0;"));
    assert_ne!(header, probe_tag(&d, "src/lib.rs"));

    let plain = probe_text(json!({"root": root(&d),
        "reads": [{"file": "src/lib.rs", "outline": true, "end": 3}]}));
    assert!(
        plain.lines().nth(1).unwrap().starts_with("3:fn f0() {"),
        "{plain}"
    );
}

#[test]
fn outline_says_so_for_unsupported_and_secret_files_and_caps_rows() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "notes.xyz", "fn nothing() {}\n");
    write(d.path(), ".env", "TOKEN=sekrit\n");
    let rows: String = (0..400).map(|i| format!("## Section {i}\n")).collect();
    write(d.path(), "big.md", &rows);
    let out = probe_text(
        json!({"root": root(&d), "max_total_bytes": 60000, "reads": [
        {"file": "notes.xyz", "outline": true}, {"file": ".env", "outline": true},
        {"file": "big.md", "outline": true}]}),
    );
    assert!(
        out.contains("== outline notes.xyz: no outline rules for this file type"),
        "{out}"
    );
    assert!(out.contains("[redacted secret file"), "{out}");
    assert!(!out.contains("sekrit"), "{out}");
    assert!(
        out.contains("(of 400, 400 definitions)")
            && out.contains("... (+100 more; narrow with start/end)"),
        "{out}"
    );
}

fn git(d: &tempfile::TempDir, args: &[&str]) {
    let o = Command::new("git")
        .current_dir(d.path())
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(&d, &["init", "-q"]);
    write(d.path(), "src/a.ts", "const a = 1;\nconst b = 2;\n");
    write(d.path(), "src/b.ts", "export const b = 1;\n");
    write(d.path(), ".env", "TOKEN=old-secret\n");
    git(&d, &["add", "."]);
    git(&d, &["commit", "-q", "-m", "init"]);
    d
}

#[test]
fn git_diff_shows_the_working_tree_without_secrets_and_counts_untracked_files() {
    use serde_json::json;
    let d = repo();
    write(d.path(), "src/a.ts", "const a = 1;\nconst b = 3;\n");
    write(d.path(), "src/b.ts", "export const b = 2;\n");
    write(d.path(), ".env", "TOKEN=new-secret\n");
    write(d.path(), "src/new.ts", "fresh\n");
    let out = probe_text(json!({"root": root(&d), "git_diff": true}));
    assert!(out.starts_with("== git diff (2 files, "), "{out}");
    assert!(
        out.contains("1 secret files skipped, 1 untracked files not shown"),
        "{out}"
    );
    assert!(out.contains("-const b = 2;\n+const b = 3;"), "{out}");
    assert!(out.contains("+export const b = 2;"), "{out}");
    assert!(!out.contains("secret") || !out.contains("-secret"), "{out}");
    assert!(
        !out.contains("old-secret") && !out.contains("new-secret"),
        "{out}"
    );
    assert!(!out.lines().any(|l| l.starts_with("index ")), "{out}");

    let only =
        probe_text(json!({"root": root(&d), "git_diff": {"paths": ["src/a.ts"], "context": 0}}));
    assert!(only.starts_with("== git diff (1 files, "), "{only}");
    assert!(
        only.contains("+const b = 3;") && !only.contains("export const b"),
        "{only}"
    );
    assert!(
        !only.lines().any(|l| l.starts_with(" const a")),
        "context 0: {only}"
    );

    let none = probe_text(json!({"root": root(&d), "git_diff": false, "git_status": false}));
    assert_eq!(none, "");
}

#[test]
fn git_diff_staged_cap_clean_and_bad_input() {
    use serde_json::json;
    let d = repo();
    let clean = probe_text(json!({"root": root(&d), "git_diff": true}));
    assert_eq!(clean, "== git diff (clean)\n");

    let body: String = (0..120).map(|i| format!("row {i}\n")).collect();
    write(d.path(), "src/a.ts", &body);
    git(&d, &["add", "src/a.ts"]);
    let unstaged = probe_text(json!({"root": root(&d), "git_diff": true}));
    assert_eq!(
        unstaged, "== git diff (clean)\n",
        "staged changes are not in a plain git diff"
    );
    let capped = probe_text(json!({"root": root(&d), "max_total_bytes": 60000,
        "git_diff": {"staged": true, "max_lines": 20}}));
    assert!(
        capped.starts_with("== git diff --cached (1 files, "),
        "{capped}"
    );
    assert!(
        capped.contains("... (+")
            && capped.contains(" more lines; narrow with git_diff.paths or raise max_lines)"),
        "{capped}"
    );
    assert!(capped.lines().count() <= 22, "{capped}");

    for bad in [
        json!({"paths": ["../x"]}),
        json!({"paths": [".git/config"]}),
    ] {
        let out = probe_text(json!({"root": root(&d), "git_diff": bad}));
        assert!(out.contains("is not a path inside the root"), "{out}");
    }
    let (code, out, err) = batchx(
        &["probe"],
        &json!({"root": root(&d), "git_diff": {"zzz": 1}}).to_string(),
    );
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("invalid git_diff"), "{err}");
}

/// `batchx init ...` run in `dir` with a private home, so no real agent config is read or written.
fn init_in(dir: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_batchx"))
        .env("XDG_STATE_HOME", default_state())
        .env("BATCHX_TELEMETRY", "0")
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("CODEX_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .arg("init")
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        // init prints paths with the platform separator; the assertions below spell them with `/`
        String::from_utf8_lossy(&o.stdout).replace('\\', "/"),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

const AGENT_FLAGS: [&str; 4] = ["--claude", "--codex", "--cursor", "--opencode"];

#[test]
fn init_without_an_agent_still_prints_the_rules() {
    let d = tempfile::tempdir().unwrap();
    let (code, out, _) = init_in(d.path(), d.path(), &[]);
    assert_eq!(code, 0);
    assert!(out.starts_with("## Editing with batchx"), "{out}");
    assert!(
        out.contains("after_tags") && out.contains("`apply`"),
        "{out}"
    );
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
}

#[test]
fn init_wires_every_agent_once_and_a_rerun_changes_nothing() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    write(proj.path(), "AGENTS.md", "# Mine\n\nkeep this line\n");
    write(
        proj.path(),
        "opencode.json",
        "{\n  // my theme\n  \"theme\": \"dracula\"\n}\n",
    );

    let mut dry = vec!["--dry-run"];
    dry.extend(AGENT_FLAGS);
    let (code, out, err) = init_in(proj.path(), home.path(), &dry);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("would create .mcp.json") && out.contains("would update AGENTS.md"),
        "{out}"
    );
    assert_eq!(read(proj.path(), "AGENTS.md"), "# Mine\n\nkeep this line\n");
    assert!(!proj.path().join(".mcp.json").exists());

    let (code, out, err) = init_in(proj.path(), home.path(), &AGENT_FLAGS);
    assert_eq!(code, 0, "{err}");
    for line in [
        "created .mcp.json",
        "created CLAUDE.md",
        "created .codex/config.toml",
        "updated AGENTS.md",
        "created .cursor/mcp.json",
        "created .cursor/rules/batchx.mdc",
        "updated opencode.json",
    ] {
        assert!(
            out.lines().any(|l| l == line),
            "missing `{line}` in:\n{out}"
        );
    }
    let mcp: Value = serde_json::from_str(&read(proj.path(), ".mcp.json")).unwrap();
    assert_eq!(
        mcp["mcpServers"]["batchx"],
        serde_json::json!({"command": "batchx", "args": ["mcp"]})
    );
    let cursor: Value = serde_json::from_str(&read(proj.path(), ".cursor/mcp.json")).unwrap();
    assert_eq!(cursor, mcp);
    assert_eq!(
        read(proj.path(), ".codex/config.toml"),
        "[mcp_servers.batchx]\ncommand = \"batchx\"\nargs = [\"mcp\"]\n"
    );
    let opencode = read(proj.path(), "opencode.json");
    assert!(
        opencode.contains("// my theme") && opencode.contains("\"theme\": \"dracula\""),
        "{opencode}"
    );
    let parsed: Value = serde_json::from_str(&opencode.replace("// my theme", "")).unwrap();
    assert_eq!(
        parsed["mcp"]["batchx"]["command"],
        serde_json::json!(["batchx", "mcp"])
    );
    // Codex and OpenCode share AGENTS.md: one block, the user's text intact
    let agents = read(proj.path(), "AGENTS.md");
    assert!(
        agents.starts_with("# Mine\n\nkeep this line\n\n<!-- batchx:start -->"),
        "{agents}"
    );
    assert_eq!(agents.matches("batchx:start").count(), 1, "{agents}");
    assert!(read(proj.path(), ".cursor/rules/batchx.mdc").starts_with("---\n"));
    assert!(read(proj.path(), "CLAUDE.md").contains("## Editing with batchx"));
    assert!(
        !home.path().join(".codex").exists(),
        "project scope never touches the home"
    );

    let before: Vec<String> = [
        ".mcp.json",
        "CLAUDE.md",
        ".codex/config.toml",
        "AGENTS.md",
        "opencode.json",
        ".cursor/mcp.json",
    ]
    .iter()
    .map(|f| read(proj.path(), f))
    .collect();
    let (code, out, _) = init_in(proj.path(), home.path(), &AGENT_FLAGS);
    assert_eq!(code, 0);
    assert!(
        out.lines().filter(|l| l.starts_with("unchanged ")).count() == 7,
        "{out}"
    );
    assert!(
        !out.contains("created") && !out.contains("updated"),
        "{out}"
    );
    let after: Vec<String> = [
        ".mcp.json",
        "CLAUDE.md",
        ".codex/config.toml",
        "AGENTS.md",
        "opencode.json",
        ".cursor/mcp.json",
    ]
    .iter()
    .map(|f| read(proj.path(), f))
    .collect();
    assert_eq!(before, after);
}

#[test]
fn init_keeps_a_customised_entry_unless_forced_and_can_pin_the_binary_path() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let custom = r#"{"mcpServers":{"batchx":{"command":"batchx","args":["mcp","--allow-verify"]},"other":{"command":"x"}}}"#;
    write(proj.path(), ".mcp.json", custom);
    write(
        proj.path(),
        ".codex/config.toml",
        "[mcp_servers.batchx]\ncommand = \"/opt/batchx\"\nargs = [\"mcp\"]\n",
    );

    let (code, out, _) = init_in(proj.path(), home.path(), &["--claude", "--codex"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("unchanged .mcp.json") && out.contains("kept .mcp.json"),
        "{out}"
    );
    assert!(out.contains("kept config.toml"), "{out}");
    assert_eq!(read(proj.path(), ".mcp.json"), custom);

    let (code, _, err) = init_in(
        proj.path(),
        home.path(),
        &["--claude", "--codex", "--force", "--absolute"],
    );
    assert_eq!(code, 0, "{err}");
    let mcp: Value = serde_json::from_str(&read(proj.path(), ".mcp.json")).unwrap();
    let command = mcp["mcpServers"]["batchx"]["command"].as_str().unwrap();
    assert!(
        Path::new(command).is_absolute() && command.contains("batchx"),
        "{command}"
    );
    assert_eq!(
        mcp["mcpServers"]["batchx"]["args"],
        serde_json::json!(["mcp"])
    );
    assert_eq!(mcp["mcpServers"]["other"]["command"], "x");
    assert!(read(proj.path(), ".codex/config.toml").contains(command));
}

#[test]
fn init_global_writes_user_files_and_never_prints_or_loses_other_settings() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let existing = "# tokens live here\nmodel = \"gpt\"\n[mcp_servers.other]\ncommand = \"o\"\nenv = { API_KEY = \"sekrit-value\" }\n";
    write(home.path(), ".codex/config.toml", existing);
    let mut args = vec!["--global"];
    args.extend(AGENT_FLAGS);
    let (code, out, err) = init_in(proj.path(), home.path(), &args);
    assert_eq!(code, 0, "{err}");
    assert!(
        !out.contains("sekrit-value") && !err.contains("sekrit-value"),
        "{out}{err}"
    );
    let codex = read(home.path(), ".codex/config.toml");
    assert!(codex.starts_with(existing), "{codex}");
    assert!(codex.contains("[mcp_servers.batchx]"));
    for f in [
        ".claude/CLAUDE.md",
        ".codex/AGENTS.md",
        ".cursor/mcp.json",
        ".config/opencode/opencode.json",
        ".config/opencode/AGENTS.md",
    ] {
        assert!(home.path().join(f).is_file(), "{f} missing");
    }
    assert!(
        !home.path().join(".claude.json").exists(),
        "~/.claude.json is never edited"
    );
    assert!(
        out.contains("claude mcp add --scope user batchx -- batchx mcp"),
        "{out}"
    );
    assert_eq!(
        fs::read_dir(proj.path()).unwrap().count(),
        0,
        "global init leaves the project alone"
    );
}

#[test]
fn init_wires_antigravity_omp_and_zed_with_their_own_entries() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let h = home.path().display().to_string();
    let json = |dir: &Path, f: &str| -> Value { serde_json::from_str(&read(dir, f)).unwrap() };

    // project scope: omp and zed have project files; antigravity has no project-level server
    let (code, out, err) = init_in(
        proj.path(),
        home.path(),
        &["--antigravity", "--omp", "--zed"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        json(proj.path(), ".omp/mcp.json")["mcpServers"]["batchx"],
        serde_json::json!({"command": "batchx", "args": ["mcp"]})
    );
    assert_eq!(
        json(proj.path(), ".zed/settings.json")["context_servers"]["batchx"],
        serde_json::json!({"command": "batchx", "args": ["mcp", "--surface", "edit"]})
    );
    assert_eq!(
        read(proj.path(), "AGENTS.md")
            .matches("batchx:start")
            .count(),
        1
    );
    assert!(
        out.contains("antigravity: its MCP servers are user-level only"),
        "{out}"
    );
    assert!(!home.path().join(".gemini").exists());

    // global scope: both Antigravity configs allow the home directory unless told otherwise
    let (code, _, err) = init_in(
        proj.path(),
        home.path(),
        &["--global", "--antigravity", "--omp", "--zed"],
    );
    assert_eq!(code, 0, "{err}");
    for f in [
        ".gemini/antigravity-ide/mcp_config.json",
        ".gemini/config/mcp_config.json",
    ] {
        assert_eq!(
            json(home.path(), f)["mcpServers"]["batchx"],
            serde_json::json!({"command": "batchx", "args": ["mcp", "--allow-root", h]}),
            "{f}"
        );
    }
    assert!(read(home.path(), ".gemini/GEMINI.md").contains("## Editing with batchx"));
    assert!(read(home.path(), ".omp/agent/AGENTS.md").contains("batchx:start"));
    assert!(json(home.path(), ".omp/agent/mcp.json")["mcpServers"]["batchx"].is_object());
    assert!(
        json(home.path(), ".config/zed/settings.json")["context_servers"]["batchx"].is_object()
    );

    let (wa, wb) = (h.clone() + "-a", h.clone() + "-b");
    // --allow-root narrows the entry, and a stale one is replaced only with --force
    let (code, out, err) = init_in(
        proj.path(),
        home.path(),
        &[
            "--global",
            "--antigravity",
            "--allow-root",
            wa.as_str(),
            "--allow-root",
            wb.as_str(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("kept mcp_config.json"), "{out}");
    let (code, _, err) = init_in(
        proj.path(),
        home.path(),
        &[
            "--global",
            "--antigravity",
            "--force",
            "--allow-root",
            wa.as_str(),
            "--allow-root",
            wb.as_str(),
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        json(home.path(), ".gemini/config/mcp_config.json")["mcpServers"]["batchx"]["args"],
        serde_json::json!([
            "mcp",
            "--allow-root",
            wa.as_str(),
            "--allow-root",
            wb.as_str()
        ])
    );
    let (code, _, err) = init_in(
        proj.path(),
        home.path(),
        &["--global", "--antigravity", "--allow-root", "rel"],
    );
    assert_eq!(code, 1);
    assert!(
        err.contains("--allow-root must be an absolute path"),
        "{err}"
    );
    let (code, _, _) = init_in(
        proj.path(),
        home.path(),
        &["--claude", "--allow-root", "/x"],
    );
    assert_eq!(code, 2, "--allow-root belongs to --antigravity");
}

#[test]
fn init_refuses_bad_input_without_writing() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (code, _, err) = init_in(proj.path(), home.path(), &["--global"]);
    assert_eq!(code, 2, "an option that needs an agent flag: {err}");

    let (code, _, err) = init_in(home.path(), home.path(), &["--claude"]);
    assert_eq!(code, 1);
    assert!(err.contains("not a project directory"), "{err}");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);

    write(proj.path(), ".mcp.json", "{ not json");
    write(
        proj.path(),
        "CLAUDE.md",
        "<!-- batchx:start -->\nhalf a block\n",
    );
    let (code, _, err) = init_in(proj.path(), home.path(), &["--claude"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(".mcp.json is not valid JSON") || err.contains("unbalanced"),
        "{err}"
    );
    assert_eq!(read(proj.path(), ".mcp.json"), "{ not json");

    fs::remove_file(proj.path().join(".mcp.json")).unwrap();
    let (code, _, err) = init_in(proj.path(), home.path(), &["--claude"]);
    assert_eq!(code, 1);
    assert!(err.contains("unbalanced"), "{err}");
    assert!(
        !proj.path().join(".mcp.json").exists(),
        "nothing is written when any file fails to plan"
    );
}

#[cfg(unix)]
#[test]
fn init_writes_through_a_symlinked_rules_file() {
    let proj = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    write(proj.path(), "AGENTS.md", "# Shared\n");
    std::os::unix::fs::symlink("AGENTS.md", proj.path().join("CLAUDE.md")).unwrap();
    let (code, _, err) = init_in(proj.path(), home.path(), &["--claude"]);
    assert_eq!(code, 0, "{err}");
    assert!(fs::symlink_metadata(proj.path().join("CLAUDE.md"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(read(proj.path(), "AGENTS.md").starts_with("# Shared\n\n<!-- batchx:start -->"));
}

/// The MCP Registry entry and the binstall layout must follow the crate, or a release publishes a
/// `server.json` that names a version crates.io does not have.
#[test]
fn server_json_and_binstall_metadata_follow_the_crate_version() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let server: Value =
        serde_json::from_str(&fs::read_to_string(root.join("server.json")).unwrap()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(server["version"], version);
    let pkg = &server["packages"][0];
    assert_eq!(pkg["registryType"], "cargo");
    assert_eq!(pkg["identifier"], env!("CARGO_PKG_NAME"));
    assert_eq!(pkg["version"], version);
    assert_eq!(pkg["packageArguments"][0]["value"], "mcp");
    assert!(server["description"].as_str().unwrap().len() <= 100);

    // the registry verifies ownership by this exact visible string in the crate's README
    let name = server["name"].as_str().unwrap();
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    assert!(
        readme.contains(&format!("mcp-name: {name}")),
        "README lacks `mcp-name: {name}`"
    );

    // binstall: the archive and directory names scripts/package-release.sh builds
    let cargo = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let release = fs::read_to_string(root.join("scripts/package-release.sh")).unwrap();
    assert!(
        release.contains("name=batchx-$tag-$target"),
        "release archive naming changed"
    );
    assert!(cargo.contains("/releases/download/v{ version }/batchx-v{ version }-{ target }.tar.gz"));
    assert!(cargo.contains("bin-dir = \"batchx-v{ version }-{ target }/{ bin }{ binary-ext }\""));
}

// ---- 0.6: fewer rewrites after a failed apply ----

fn apply_in_state(req: Value, state: &Path) -> (i32, Value) {
    let (code, out, err) = batchx_with_state(&["apply"], &req.to_string(), Some(state));
    let v = serde_json::from_str(&out).unwrap_or_else(|_| panic!("stdout not JSON: {out} / {err}"));
    (code, v)
}

#[test]
fn count_all_changes_every_occurrence_and_still_needs_one() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "foo(1);\nfoo(2);\nfoo(3);\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "foo(", "new": "bar(", "count": "all"}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["replacements"], 3);
    assert_eq!(read(d.path(), "a.ts"), "bar(1);\nbar(2);\nbar(3);\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "missing", "new": "x", "count": "all"}]}]
    }));
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "count_mismatch");
}

#[test]
fn a_wrong_count_hint_names_the_right_count_and_all() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x();\nx();\nx();\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "x();", "new": "y();", "count": 2}]}]
    }));
    assert_eq!(code, 2, "{v}");
    let hint = v["errors"][0]["hint"].as_str().unwrap();
    assert!(
        hint.contains("count: 3") && hint.contains("\"all\""),
        "{hint}"
    );
}

#[test]
fn max_matches_bounds_a_literal_op() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x();\nx();\n");
    let run = |max: u64| {
        apply(serde_json::json!({
            "root": root(&d),
            "edits": [{"file": "a.ts", "ops": [{"old": "x();", "new": "y();", "max_matches": max}]}]
        }))
    };
    let (code, v) = run(1);
    assert_eq!(code, 2, "{v}");
    assert!(v["errors"][0]["hint"]
        .as_str()
        .unwrap()
        .contains("max_matches"));
    let (code, v) = run(5);
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "y();\ny();\n");
}

#[test]
fn word_renames_whole_identifiers_only() {
    let d = tempfile::tempdir().unwrap();
    write(
        d.path(),
        "a.ts",
        "use(a); user(b); reuse(c); $use; use_it(); use\n",
    );
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "use", "new": "take", "word": true}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "a.ts"),
        "take(a); user(b); reuse(c); $take; use_it(); take\n"
    );
    assert_eq!(v["replacements"], 3);
}

#[test]
fn word_with_a_symbol_edge_anchors_only_the_word_side() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "foo(1); xfoo(2); foo(3);\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "foo(", "new": "bar(", "word": true}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "bar(1); xfoo(2); bar(3);\n");
}

#[test]
fn invalid_regex_points_at_the_literal_alternative() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "f(a)\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "f(", "new": "g(", "regex": true, "count": 1}]}]
    }));
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "invalid_regex");
    assert!(v["errors"][0]["hint"]
        .as_str()
        .unwrap()
        .contains("count: \"all\""));
}

#[test]
fn a_unique_to_ends_the_range_at_any_length_and_a_long_one_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let mut big = String::from("start();\n");
    for i in 0..250 {
        big.push_str(&format!("  line{i}();\n"));
    }
    big.push_str("end();\n");
    write(d.path(), "b.ts", &big);
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "b.ts", "ops": [{"from": "start();", "to": "end();", "new": "gone();"}]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "b.ts"), "gone();\n");
    assert!(v["notes"][0].as_str().unwrap().contains("252 lines"), "{v}");
}

#[test]
fn a_lines_count_off_by_a_little_is_accepted_when_one_end_is_that_close() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "n.ts", NESTED);
    // The whole function spans 6 lines; 7 is within tolerance of line 7 (6 lines) only.
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "n.ts", "ops": [
            {"from": "function f() {", "to": "}", "new": "function g() {}", "lines": 7}
        ]}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        read(d.path(), "n.ts"),
        "head();\nfunction g() {}\ntail();\n"
    );
    assert!(v["notes"][0].as_str().unwrap().contains("not the 7"), "{v}");
    // Far off and ambiguous: still refused.
    write(d.path(), "n.ts", NESTED);
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "n.ts", "ops": [
            {"from": "function f() {", "to": "}", "new": "x", "lines": 30}
        ]}]
    }));
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["kind"], "range_lines_mismatch");
}

#[test]
fn near_miss_request_shapes_are_read_and_reported() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\ntwo\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "file": "a.ts",
        "ops": [{"old": "one", "new": "1"}],
        "verify": "grep -q 1 a.ts"
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "1\ntwo\n");
    let notes = v["notes"].to_string();
    assert!(
        notes.contains("top-level `file`") && notes.contains("`verify` string"),
        "{v}"
    );

    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"path": "a.ts", "old": "two", "new": "2", "count": "1"}]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "1\n2\n");
}

#[test]
fn an_abort_returns_a_retry_id_and_resume_with_a_patch_applies_it() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x();\nx();\nx();\n");
    write(d.path(), "b.ts", "keep\n");
    let (code, v) = apply_in_state(
        serde_json::json!({
            "root": root(&d),
            "edits": [
                {"file": "b.ts", "ops": [{"old": "keep", "new": "kept"}]},
                {"file": "a.ts", "ops": [{"old": "x();", "new": "y();", "count": 2}]}
            ]
        }),
        state.path(),
    );
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["errors"][0]["at"], "/edits/1/ops/0", "{v}");
    let retry = v["retry"].as_str().unwrap().to_owned();
    assert_eq!(retry.len(), 12);
    assert_eq!(read(d.path(), "a.ts"), "x();\nx();\nx();\n");

    let (code, v) = apply_in_state(
        serde_json::json!({
            "resume": retry,
            "patch": [{"set": "/edits/1/ops/0/count", "value": "all"}]
        }),
        state.path(),
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "y();\ny();\ny();\n");
    assert_eq!(read(d.path(), "b.ts"), "kept\n");
}

#[test]
fn resume_rejects_an_unknown_id_and_a_patch_without_resume() {
    let state = tempfile::tempdir().unwrap();
    let (code, out, err) = batchx_with_state(
        &["apply"],
        r#"{"resume":"0123456789ab"}"#,
        Some(state.path()),
    );
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("unknown or expired"), "{err}");
    let (code, _, err) = batchx_with_state(
        &["apply"],
        r#"{"patch":[],"edits":[{"file":"a","ops":[]}]}"#,
        Some(state.path()),
    );
    assert_eq!(code, 1);
    assert!(err.contains("`patch` needs `resume`"), "{err}");
    let (code, _, err) =
        batchx_with_state(&["apply"], r#"{"resume":"../../x"}"#, Some(state.path()));
    assert_eq!(code, 1);
    assert!(err.contains("12-character"), "{err}");
}

#[test]
fn a_reverted_verify_failure_is_resumable_and_a_kept_one_is_not() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let req = |mode: &str| {
        serde_json::json!({
            "root": root(&d),
            "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}],
            "verify": ["grep -q three a.ts"],
            "on_verify_fail": mode
        })
    };
    let (code, v) = apply_in_state(req("keep"), state.path());
    assert_eq!(code, 3, "{v}");
    assert!(v["retry"].is_null(), "{v}");
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply_in_state(req("revert"), state.path());
    assert_eq!(code, 3, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "one\n");
    let retry = v["retry"].as_str().expect("retry id").to_owned();
    let (code, v) = apply_in_state(
        serde_json::json!({"resume": retry, "patch": [
            {"set": "/edits/0/ops/0/new", "value": "three"}
        ]}),
        state.path(),
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "three\n");
}

#[test]
fn a_reverted_verify_failure_hint_resumes_by_appending_the_missing_edit() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    write(d.path(), "b.ts", "x\n");
    let req = serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "two"}]}],
        "verify": ["grep -q y b.ts"],
        "on_verify_fail": "revert"
    });
    let (code, v) = apply_in_state(req, state.path());
    assert_eq!(code, 3, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "one\n");
    assert!(
        v["resume_hint"].as_str().unwrap().contains("/edits/-"),
        "{v}"
    );
    let retry = v["retry"].as_str().expect("retry id").to_owned();
    // The hint's fix: append the missing edit, keep the first one in the batch.
    let (code, v) = apply_in_state(
        serde_json::json!({"resume": retry, "patch": [
            {"set": "/edits/-", "value": {"file": "b.ts", "ops": [{"old": "x", "new": "y"}]}}
        ]}),
        state.path(),
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(read(d.path(), "a.ts"), "two\n");
    assert_eq!(read(d.path(), "b.ts"), "y\n");
}

#[test]
fn partial_writes_the_good_files_and_lists_the_rest() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "good.ts", "a\n");
    write(d.path(), "bad.ts", "b\n");
    let req = |partial: bool| {
        serde_json::json!({
            "root": root(&d),
            "partial": partial,
            "edits": [
                {"file": "good.ts", "ops": [{"old": "a", "new": "A"}]},
                {"file": "bad.ts", "ops": [{"old": "missing", "new": "x"}]}
            ]
        })
    };
    let (code, v) = apply(req(false));
    assert_eq!(code, 2, "{v}");
    assert_eq!(read(d.path(), "good.ts"), "a\n");
    let (code, v) = apply(req(true));
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["status"], "partial");
    assert_eq!(v["files_written"], 1);
    assert_eq!(v["skipped"][0]["file"], "bad.ts");
    assert_eq!(read(d.path(), "good.ts"), "A\n");
    assert_eq!(read(d.path(), "bad.ts"), "b\n");
    // Nothing good to write: still an abort.
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "partial": true,
        "edits": [{"file": "bad.ts", "ops": [{"old": "missing", "new": "x"}]}]
    }));
    assert_eq!(code, 2, "{v}");
}

#[test]
fn the_call_log_feeds_stats_and_can_be_turned_off() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "x();\nx();\n");
    let env = [
        ("XDG_STATE_HOME", state.path().to_str().unwrap()),
        ("BATCHX_TELEMETRY", "1"),
        ("BATCHX_AGENT", "test"),
    ];
    let bad = serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "x();", "new": "y();"}]}]
    })
    .to_string();
    let good = serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.ts", "ops": [{"old": "x();", "new": "y();", "count": "all"}]}],
        "verify": "true"
    })
    .to_string();
    batchx_env(&["apply"], &bad, &env);
    batchx_env(&["apply"], &good, &env);
    let probe = serde_json::json!({"root": root(&d), "reads": [{"file": "a.ts"}]}).to_string();
    batchx_env(&["probe"], &probe, &env);
    let (code, out, err) = batchx_env(&["stats", "--json"], "", &env);
    assert_eq!(code, 0, "{err}");
    let s: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(s["calls"], 3, "{s}");
    assert_eq!(s["apply"]["outcomes"]["aborted"], 1, "{s}");
    assert_eq!(s["apply"]["outcomes"]["applied"], 1, "{s}");
    assert_eq!(s["apply"]["error_kinds"][0]["kind"], "count_mismatch");
    assert_eq!(s["apply"]["normalized"], 1);
    assert!(s["apply"]["bytes_resent_after_failure"].as_u64().unwrap() > 50);
    assert_eq!(s["by_agent"][0]["agent"], "cli:test");
    let log = fs::read_to_string(state.path().join("batchx/calls.jsonl")).unwrap();
    assert!(!log.contains("a.ts") && !log.contains("x();"), "{log}");
    let (_, text, _) = batchx_env(&["stats"], "", &env);
    assert!(
        text.contains("apply outcomes: ") && text.contains("count_mismatch"),
        "{text}"
    );

    let quiet = tempfile::tempdir().unwrap();
    let off = [
        ("XDG_STATE_HOME", quiet.path().to_str().unwrap()),
        ("BATCHX_TELEMETRY", "0"),
    ];
    batchx_env(&["apply"], &good, &off);
    assert!(!quiet.path().join("batchx/calls.jsonl").exists());
}

#[test]
fn a_no_op_or_empty_old_names_its_own_fix() {
    let d = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    write(d.path(), "a.ts", "one\n");
    let (code, v) = apply_in_state(
        serde_json::json!({"root": root(&d), "edits": [{"file": "a.ts", "ops": [{"old": "one", "new": "one"}]}]}),
        state.path(),
    );
    assert_ne!(code, 0, "{v}");
    let hint = v["errors"][0]["hint"].as_str().unwrap();
    assert!(hint.contains("identical"), "{hint}");
    assert_eq!(read(d.path(), "a.ts"), "one\n");
    let (code, v) = apply_in_state(
        serde_json::json!({"root": root(&d), "edits": [{"file": "a.ts", "ops": [{"old": "", "new": "x"}]}]}),
        state.path(),
    );
    assert_ne!(code, 0, "{v}");
    let hint = v["errors"][0]["hint"].as_str().unwrap();
    assert!(hint.contains("old is empty"), "{hint}");
}

/// The serial and parallel staging paths must write the same bytes and report the same errors for
/// the same request: a CRLF file, an LF file, a no-op edit, and a miss that aborts the batch.
#[test]
fn serial_and_parallel_staging_agree_on_bytes_and_errors() {
    let run = |serial: bool, dir: &Path| -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_batchx"));
        cmd.arg("apply");
        if serial {
            cmd.env("BATCHX_SERIAL_STAGE", "1");
        } else {
            cmd.env_remove("BATCHX_SERIAL_STAGE");
        }
        let child = cmd
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let req = serde_json::json!({
            "root": dir.to_string_lossy(),
            "edits": [
                {"file": "crlf.txt", "ops": [{"old": "one", "new": "1"}]},
                {"file": "lf.txt", "ops": [{"old": "two", "new": "2"}]},
                {"file": "same.txt", "ops": [{"old": "x", "new": "x"}]},
                {"file": "miss.txt", "ops": [{"old": "absent", "new": "y"}]}
            ]
        });
        let mut child = child;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(req.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let snapshot = |dir: &Path| -> Vec<(String, Vec<u8>)> {
        ["crlf.txt", "lf.txt", "same.txt", "miss.txt"]
            .iter()
            .map(|f| (f.to_string(), fs::read(dir.join(f)).unwrap()))
            .collect()
    };
    let seed = |dir: &Path| {
        fs::write(dir.join("crlf.txt"), b"one\r\nkeep\r\n").unwrap();
        fs::write(dir.join("lf.txt"), b"two\nkeep\n").unwrap();
        fs::write(dir.join("same.txt"), b"x\n").unwrap();
        fs::write(dir.join("miss.txt"), b"nothing here\n").unwrap();
    };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    seed(a.path());
    seed(b.path());
    let (code_par, out_par) = run(false, a.path());
    let (code_ser, out_ser) = run(true, b.path());
    // The error names the same file and kind on both paths; ids and timings are not compared.
    let kinds = |out: &str| -> Vec<(String, String)> {
        let v: Value = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
        v["errors"]
            .as_array()
            .map(|errs| {
                errs.iter()
                    .map(|e| {
                        (
                            e["file"].as_str().unwrap_or("").into(),
                            e["kind"].as_str().unwrap_or("").into(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(code_par, code_ser, "parallel {out_par} / serial {out_ser}");
    assert_eq!(kinds(&out_par), kinds(&out_ser), "{out_par} / {out_ser}");
    assert_eq!(snapshot(a.path()), snapshot(b.path()));
}

#[test]
fn argv_verify_runs_without_a_shell_and_expands_touched_once() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    write(d.path(), "b.txt", "two\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [
            {"file": "a.txt", "ops": [{"old": "one", "new": "1"}]},
            {"file": "b.txt", "ops": [{"old": "two", "new": "2"}]}
        ],
        "verify": [["echo", "$HOME", "x|y", "{touched}"]]
    }));
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["status"], "applied", "{v}");
    assert_eq!(v["verify"][0]["tail"], "$HOME x|y a.txt b.txt", "{v}");
    assert_eq!(read(d.path(), "a.txt"), "1\n");
    assert_eq!(read(d.path(), "b.txt"), "2\n");
}

#[test]
fn argv_verify_failure_reverts_like_a_shell_check() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "1"}]}],
        "verify": [["false"]],
        "on_verify_fail": "revert"
    }));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["status"], "verify_failed", "{v}");
    assert_eq!(v["reverted"], 1, "{v}");
    assert_eq!(v["verify"][0]["exit"], 1, "{v}");
    assert_eq!(v["verify"][0]["cmd"], "false", "{v}");
    assert_eq!(read(d.path(), "a.txt"), "one\n");
}

#[test]
fn argv_verify_missing_program_is_a_failed_check_and_reverts() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let (code, v) = apply(serde_json::json!({
        "root": root(&d),
        "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "1"}]}],
        "verify": [["batchx-no-such-checker", "{touched}"]],
        "on_verify_fail": "revert"
    }));
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["status"], "verify_failed", "{v}");
    assert!(v["verify"][0]["exit"].is_null(), "{v}");
    let tail = v["verify"][0]["tail"].as_str().unwrap();
    assert!(tail.contains("failed to spawn verify command"), "{v}");
    assert_eq!(read(d.path(), "a.txt"), "one\n");
}

#[test]
fn argv_verify_is_checked_before_anything_is_written() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.txt", "one\n");
    let cases = [
        (serde_json::json!([[]]), "needs a program"),
        (
            serde_json::json!([["{touched}"]]),
            "cannot use {touched} as its program",
        ),
        (
            serde_json::json!([["echo", "x{touched}"]]),
            "must be a whole item",
        ),
    ];
    for (verify, hint) in cases {
        let req = serde_json::json!({
            "root": root(&d),
            "edits": [{"file": "a.txt", "ops": [{"old": "one", "new": "1"}]}],
            "verify": verify
        });
        let (code, out, err) = batchx(&["apply"], &req.to_string());
        assert_ne!(code, 0, "{out}{err}");
        assert!(err.contains(hint), "{err}");
        assert_eq!(read(d.path(), "a.txt"), "one\n");
    }
}
