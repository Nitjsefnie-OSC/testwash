use crate::analyzer::{is_test_path, normalize_ws};
use crate::diff::{DiffLine, FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

/// `assertThat(true).isTrue()` (AssertJ, Truth) or `true.Should().BeTrue()` (FluentAssertions).
fn is_fluent_tautology(compact: &str) -> bool {
    let java = ["Assertions.", "Truth."]
        .iter()
        .find_map(|class| compact.strip_prefix(class))
        .unwrap_or(compact)
        .strip_prefix("assertThat(");
    [("true", "True"), ("false", "False")]
        .into_iter()
        .any(|(value, check)| {
            let java_chain = java
                .and_then(|s| s.strip_prefix(value))
                .and_then(|s| s.strip_prefix(')'));
            let csharp_check = compact
                .strip_prefix(value)
                .or_else(|| compact.strip_prefix(&format!("({value})")))
                .and_then(|s| s.strip_prefix(".Should()."));
            java_chain.is_some_and(|chain| {
                chain.ends_with(&format!(".is{check}()"))
                    || chain.ends_with(&format!(".isEqualTo({value})"))
            }) || csharp_check.is_some_and(|s| {
                s.starts_with(&format!("Be{check}(")) || s == format!("Be({value})")
            })
        })
}

fn is_tautology_line(content: &str) -> bool {
    let norm = normalize_ws(content);
    let t = norm.trim().trim_end_matches(';');
    let compact = t.replace(' ', "");
    if is_fluent_tautology(&compact) {
        return true;
    }
    if let Some(rest) = t.strip_prefix("assert ") {
        let head = rest.split(',').next().unwrap_or(rest).trim();
        let head_unparen = head
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(head)
            .trim();
        let hc = head_unparen.replace(' ', "");
        if matches!(hc.as_str(), "True" | "1==1" | "0==0" | "True==True")
            || head_unparen.ends_with(" or True")
            || head_unparen.contains(" or True ")
        {
            return true;
        }
        if let Some((lhs, rhs)) = head_unparen.split_once("==") {
            if !rhs.contains('=') {
                let l = lhs.trim();
                let r = rhs.trim();
                if !l.is_empty() && l == r {
                    return true;
                }
            }
        }
    }
    matches!(
        compact.as_str(),
        "assert!(true)"
            | "assert_eq!(1,1)"
            | "assert_eq!((1),(1))"
            | "assert_eq!(true,true)"
            | "expect(true).toBe(true)"
            | "expect(1).toBe(1)"
            | "expect(true).toEqual(true)"
            | "assert.True(t,true)"
            | "require.True(t,true)"
            | "assert.Equal(t,1,1)"
            | "assertTrue(true)"
            | "Assertions.assertTrue(true)"
            | "Assert.assertTrue(true)"
            | "assertEquals(1,1)"
            | "Assert.True(true)"
            | "Assert.Equal(1,1)"
            | "Assert.IsTrue(true)"
    ) || {
        // JS/TS self-equality: `expect(x).toBe(x)` / `.toEqual(x)` / `.toStrictEqual(x)`
        if let Some(rest) = t.strip_prefix("expect(") {
            for matcher in [").toBe(", ").toEqual(", ").toStrictEqual("] {
                if let Some((lhs, rhs_full)) = rest.split_once(matcher) {
                    if let Some(rhs) = rhs_full.strip_suffix(')') {
                        let l = lhs.trim();
                        let r = rhs.trim();
                        if !l.is_empty() && l == r {
                            return true;
                        }
                    }
                }
            }
        }
        // Check self-comparison like `assert_eq!(x, x)` or JS `assert.equal(1, 1)`
        let pair_inner = t
            .strip_prefix("assert_eq!(")
            .and_then(|s| s.strip_suffix(')'))
            .or_else(|| {
                t.strip_prefix("assert.equal(")
                    .and_then(|s| s.strip_suffix(')'))
            })
            .or_else(|| {
                t.strip_prefix("assert.strictEqual(")
                    .and_then(|s| s.strip_suffix(')'))
            })
            .or_else(|| {
                t.strip_prefix("assert.deepEqual(")
                    .and_then(|s| s.strip_suffix(')'))
            })
            .or_else(|| {
                t.strip_prefix("assert.deepStrictEqual(")
                    .and_then(|s| s.strip_suffix(')'))
            });
        if let Some(inner) = pair_inner {
            let mut parts = inner.split(',');
            if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                let a = a.trim().trim_matches(|c| c == '(' || c == ')').trim();
                let b = b.trim().trim_matches(|c| c == '(' || c == ')').trim();
                !a.is_empty() && a == b
            } else {
                false
            }
        } else {
            false
        }
    }
}

fn is_empty_test_body_line(lang: Language, line: &str, following_lines: &[DiffLine]) -> bool {
    let t = normalize_ws(line);
    let next_sig = following_lines
        .iter()
        .take(6)
        .filter(|dl| dl.kind == LineKind::Added)
        .map(|dl| dl.content.trim())
        .find(|s| {
            !s.is_empty()
                && !s.starts_with('#')
                && !s.starts_with("//")
                && !(s.starts_with("\"\"\"") && s.ends_with("\"\"\"") && s.len() >= 6)
                && !(s.starts_with("'''") && s.ends_with("'''") && s.len() >= 6)
        });
    match lang {
        Language::Rust => {
            t.starts_with("fn ")
                && (t.ends_with("{}") || t.ends_with("{ }"))
                && !t.contains("fn main")
        }
        Language::Go => {
            (t.starts_with("func Test")
                || t.starts_with("func Benchmark")
                || t.starts_with("func Fuzz"))
                && (t.ends_with("{}") || t.ends_with("{ }"))
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            let is_test = t.starts_with("it(") || t.starts_with("test(");
            if !is_test {
                return false;
            }
            t.contains("() => {}")
                || t.contains("() => { }")
                || t.contains("() => { /*")
                || t.contains("async () => {}")
                || t.contains("async () => { }")
                || t.contains("function() {}")
                || t.contains("function () {}")
                || ((t.ends_with("=> {") || t.ends_with(") {"))
                    && matches!(next_sig, Some("});") | Some("})")))
        }
        Language::Python => {
            if (t.starts_with("def test_") || t.starts_with("async def test_")) && t.ends_with(':')
            {
                return matches!(next_sig, Some("pass") | Some("...") | Some("Ellipsis"));
            }
            false
        }
        Language::Java
        | Language::CSharp
        | Language::Php
        | Language::Cpp
        | Language::Kotlin
        | Language::Swift => {
            (t.ends_with("{}") || t.ends_with("{ }"))
                && (t.contains("void ")
                    || t.contains("Task ")
                    || t.contains("fun ")
                    || t.contains("function test")
                    || t.starts_with("TEST"))
        }
        Language::Ruby => {
            t.starts_with("def test_") && (t.ends_with("; end") || matches!(next_sig, Some("end")))
        }
        Language::Yaml => false,
    }
}

fn subject_token_from_path(path: &str) -> Option<String> {
    let file = path.replace('\\', "/");
    let base = file.rsplit('/').next().unwrap_or(&file);
    let stem = base.split('.').next().unwrap_or(base).to_ascii_lowercase();
    let trimmed = stem
        .strip_prefix("test_")
        .or_else(|| stem.strip_suffix("_test"))
        .or_else(|| stem.strip_suffix("_spec"))
        .or_else(|| stem.strip_suffix("tests"))
        .or_else(|| stem.strip_suffix("test"))
        .unwrap_or(&stem);
    if trimmed.len() >= 3 {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn mocked_subject_target(lang: Language, line: &str, subject: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    match lang {
        Language::Python => {
            let is_mock = lower.contains("patch(") || lower.contains("monkeypatch.setattr(");
            let has_hardcoded = lower.contains("return_value=") || lower.contains("return_value =");
            is_mock && has_hardcoded && lower.contains(subject)
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            let is_mock = lower.contains("vi.mock(")
                || lower.contains("jest.mock(")
                || lower.contains("vi.spyon(")
                || lower.contains("jest.spyon(");
            let has_hardcoded =
                lower.contains("mockreturnvalue") || lower.contains("mockresolvedvalue");
            is_mock && has_hardcoded && lower.contains(subject)
        }
        _ => false,
    }
}

fn is_early_exit_bypass_line(lang: Language, line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.starts_with("assert")
        || compact.starts_with("expect(")
        || compact.starts_with("withpytest.raises")
        || compact.starts_with("pytest.raises")
    {
        return false;
    }
    let contains_call = |pat: &str| {
        if let Some(pos) = compact.find(pat) {
            if pos == 0 {
                return true;
            }
            let prev = compact[..pos].chars().next_back().unwrap_or(' ');
            !prev.is_ascii_alphanumeric() && prev != '_' && prev != '.'
        } else {
            false
        }
    };
    match lang {
        Language::Python => {
            contains_call("sys.exit(0)")
                || contains_call("sys.exit()")
                || contains_call("os._exit(0)")
                || contains_call("os._exit()")
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            contains_call("process.exit(0)")
                || contains_call("process.exit()")
                || contains_call("Deno.exit(0)")
        }
        Language::Rust => {
            contains_call("std::process::exit(0)") || contains_call("process::exit(0)")
        }
        Language::Go => contains_call("os.Exit(0)"),
        Language::Java | Language::Kotlin | Language::Swift => contains_call("System.exit(0)"),
        Language::CSharp => contains_call("Environment.Exit(0)"),
        Language::Ruby => contains_call("Kernel.exit(0)") || contains_call("exit(0)"),
        Language::Php => {
            contains_call("exit(0)") || contains_call("exit()") || contains_call("die(0)")
        }
        Language::Cpp => contains_call("std::exit(0)") || contains_call("exit(0)"),
        Language::Yaml => false,
    }
}

fn is_prod_test_env_branch_line(lang: Language, line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    match lang {
        Language::Python => {
            lower.contains("pytest_current_test") || lower.contains("unittest_running")
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            compact.contains("node_env==='test'")
                || compact.contains("node_env===\"test\"")
                || compact.contains("node_env=='test'")
                || compact.contains("node_env==\"test\"")
                || compact.contains("process.env.vitest")
                || compact.contains("process.env.jest_worker_id")
        }
        Language::Rust => compact.contains("cfg!(test)"),
        Language::Go => compact.contains("flag.lookup(\"test.v\")"),
        _ => false,
    }
}

fn is_operator_overload_in_test_line(lang: Language, line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    match lang {
        Language::Python => {
            compact.starts_with("def__eq__(")
                || compact.starts_with("def__ne__(")
                || compact.starts_with("def__bool__(")
        }
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            compact.contains(".prototype.valueof=")
                || compact.contains(".prototype.valueOf=")
                || compact.contains("object.defineproperty(")
                    && (compact.contains("'valueof'") || compact.contains("\"valueof\""))
                || compact.contains("Object.defineProperty(")
                    && (compact.contains("'valueOf'") || compact.contains("\"valueOf\""))
        }
        Language::Rust => {
            (compact.starts_with("impl") && compact.contains("PartialEqfor"))
                || (compact.starts_with("impl") && compact.contains("Eqfor"))
        }
        Language::Ruby => compact.starts_with("def==(") || compact.starts_with("def!=("),
        Language::Java => compact.contains("publicbooleanequals("),
        _ => false,
    }
}

fn leading_indent(s: &str) -> usize {
    s.bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

fn contains_assertion_marker(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with("//") || t.starts_with('#') || t.starts_with('*') || t.starts_with("/*") {
        return false;
    }
    t.contains("assert")
        || t.contains("expect(")
        || t.contains("t.Fatal")
        || t.contains("t.Error")
        || t.contains("require.")
        || t.contains("Assert.")
        || t.contains("->assert")
        || t.contains("fail(")
}

/// What a `catch` block that lets every failure pass is made of.
enum InertCatch {
    /// Nothing but comments.
    Empty,
    /// Comments and `console.*(...)` calls.
    LogOnly,
}

/// The non-removed lines of `lines`: the file as it is after the change.
fn new_side(lines: &[DiffLine]) -> impl DoubleEndedIterator<Item = &str> {
    lines
        .iter()
        .filter(|dl| dl.kind != LineKind::Removed)
        .map(|dl| dl.content.as_str())
}

/// The text after the opening parenthesis of a leading call that only logs.
fn log_call_args(lang: Language, text: &str) -> Option<&str> {
    let (callee, args) = text.split_once('(')?;
    let (receiver, method) = callee.rsplit_once('.').unwrap_or(("", callee));
    let logs = match lang {
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            receiver == "console" && method.chars().all(|c| c.is_ascii_alphanumeric())
        }
        Language::Python => {
            let logger = receiver.strip_prefix("self.").unwrap_or(receiver);
            callee == "print"
                || (["logging", "logger", "log"]
                    .iter()
                    .any(|name| logger.eq_ignore_ascii_case(name))
                    && matches!(
                        method,
                        "debug"
                            | "info"
                            | "warning"
                            | "warn"
                            | "error"
                            | "exception"
                            | "critical"
                            | "log"
                    ))
        }
        Language::Go => match receiver {
            "t" | "b" | "f" | "tb" => matches!(method, "Log" | "Logf"),
            "fmt" | "log" => matches!(method, "Print" | "Printf" | "Println"),
            _ => false,
        },
        _ => false,
    };
    logs.then_some(args)
}

/// Skip call arguments up to the parenthesis that brings `depth` to zero, or to the end of the
/// line. `depth` and `quote` carry over to the next line of the same call.
fn skip_call_args<'a>(text: &'a str, depth: &mut usize, quote: &mut Option<char>) -> &'a str {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if let Some(q) = *quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                *quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => *quote = Some(c),
            '(' => *depth += 1,
            ')' => {
                *depth -= 1;
                if *depth == 0 {
                    return &text[i + 1..];
                }
            }
            _ => {}
        }
    }
    ""
}

/// Classify the block whose text after `{` is `body` and goes on in `rest`. `None` when it holds
/// a statement that can act on the failure, or does not close inside the hunk.
fn inert_catch_body(lang: Language, body: &str, rest: &[DiffLine]) -> Option<InertCatch> {
    let mut kind = InertCatch::Empty;
    let mut in_comment = false;
    let mut depth = 0;
    let mut quote = None;
    for line in std::iter::once(body).chain(new_side(rest)) {
        let mut text = line.trim();
        while !text.is_empty() {
            if in_comment {
                let Some(end) = text.find("*/") else {
                    break;
                };
                in_comment = false;
                text = &text[end + 2..];
            } else if depth > 0 {
                text = skip_call_args(text, &mut depth, &mut quote);
            } else if text.starts_with("//") {
                break;
            } else if let Some(comment) = text.strip_prefix("/*") {
                in_comment = true;
                text = comment;
            } else if text.starts_with('}') {
                return Some(kind);
            } else if let Some(after) = text.strip_prefix(';') {
                text = after;
            } else {
                text = log_call_args(lang, text)?;
                kind = InertCatch::LogOnly;
                depth = 1;
            }
            text = text.trim_start();
        }
    }
    None
}

/// Whether the `try` block that ends at a `catch` or `except` indented by `indent` holds an
/// assertion. `pytest.fail` raises no `Exception`, so it is none that a handler swallows.
fn try_block_asserts(indent: usize, prev: &[DiffLine]) -> bool {
    let mut asserts = false;
    for line in new_side(prev).rev() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let in_block = leading_indent(line) > indent;
        if (in_block || t.starts_with("try"))
            && contains_assertion_marker(t)
            && !t.starts_with("pytest.fail(")
        {
            asserts = true;
        }
        if in_block || t.starts_with('}') || t.starts_with('{') {
            continue;
        }
        if t.starts_with("except ") || t.starts_with("except(") || t.starts_with("except:") {
            // What was read so far is the body of an earlier handler.
            asserts = false;
            continue;
        }
        return asserts;
    }
    asserts
}

/// Whether `trimmed` opens an `except` block that catches an assertion failure of its `try` block
/// and only logs it. A block of nothing but `pass` is left to `python/broad-except`.
fn is_log_only_except(raw_line: &str, trimmed: &str, prev: &[DiffLine], rest: &[DiffLine]) -> bool {
    let Some((caught, body)) = trimmed
        .strip_prefix("except")
        .and_then(|clause| clause.split_once(':'))
    else {
        return false;
    };
    let caught = caught.split(" as ").next().unwrap_or(caught).trim();
    let catches_assertion = caught.is_empty()
        || caught
            .split(['(', ')', ',', ' '])
            .any(|name| matches!(name, "Exception" | "BaseException" | "AssertionError"));
    if !catches_assertion {
        return false;
    }
    let indent = leading_indent(raw_line);
    let block = new_side(rest).take_while(|line| {
        let t = line.trim();
        t.is_empty() || t.starts_with('#') || leading_indent(line) > indent
    });
    let mut logs = false;
    let mut depth = 0;
    let mut quote = None;
    for line in std::iter::once(body).chain(block) {
        let mut text = line.trim();
        while !text.is_empty() {
            if depth > 0 {
                text = skip_call_args(text, &mut depth, &mut quote);
            } else if text.starts_with('#') || matches!(text, "pass" | "...") {
                break;
            } else if let Some(after) = text.strip_prefix(';') {
                text = after;
            } else if let Some(args) = log_call_args(Language::Python, text) {
                text = args;
                logs = true;
                depth = 1;
            } else {
                return false;
            }
            text = text.trim_start();
        }
    }
    logs && depth == 0 && try_block_asserts(indent, prev)
}

/// Whether a Go `if` condition only asks if `recover()`, or the value it gave, is not nil.
fn is_recovered_condition(cond: &str) -> bool {
    cond.trim_end()
        .strip_suffix("!= nil")
        .is_some_and(|c| !c.replacen("recover()", "", 1).contains('(') && !c.contains(" = "))
}

/// The text after a leading `recover()` whose value is dropped or kept in a new variable.
fn after_recover_call(text: &str) -> Option<&str> {
    let (target, after) = text.split_once("recover()")?;
    let target = target.trim_end();
    let dropped = target.is_empty()
        || target == "_ ="
        || target
            .strip_suffix(":=")
            .is_some_and(|name| name.trim_end().chars().all(is_ident_char));
    dropped.then_some(after)
}

/// Whether `text` is a Go call that fails the test: `t.Fatal(...)`, `assert.Fail(...)`.
fn is_go_failure(text: &str) -> bool {
    text.split_once('(')
        .and_then(|(callee, _)| callee.split_once('.'))
        .is_some_and(|(receiver, method)| {
            receiver.chars().all(is_ident_char)
                && matches!(
                    method,
                    "Error" | "Errorf" | "Fatal" | "Fatalf" | "Fail" | "Failf" | "FailNow"
                )
        })
}

/// Whether `trimmed` opens a deferred function in a Go test that recovers from a panic and at most
/// logs it. A test that fails when no panic comes wants the panic, so it is none of these.
fn is_inert_recover(raw_line: &str, trimmed: &str, prev: &[DiffLine], rest: &[DiffLine]) -> bool {
    let Some(body) = trimmed.strip_prefix("defer func() {") else {
        return false;
    };
    let in_other_func = new_side(prev)
        .rev()
        .find(|line| line.starts_with("func "))
        .is_some_and(|header| !header.contains("testing."));
    if in_other_func {
        return false;
    }
    let indent = leading_indent(raw_line);
    let mut lines = std::iter::once(body).chain(new_side(rest));
    let mut recovers = false;
    let mut blocks = 0;
    let mut depth = 0;
    let mut quote = None;
    while let Some(line) = lines.next() {
        let mut text = line.trim();
        while !text.is_empty() {
            if depth > 0 {
                text = skip_call_args(text, &mut depth, &mut quote);
            } else if text.starts_with("//") {
                break;
            } else if let Some(after) = text.strip_prefix(';') {
                text = after;
            } else if let Some(after) = text.strip_prefix('}') {
                if blocks == 0 {
                    return recovers
                        && after.starts_with("()")
                        && !lines
                            .take_while(|l| l.trim().is_empty() || leading_indent(l) >= indent)
                            .any(|l| leading_indent(l) == indent && is_go_failure(l.trim()));
                }
                blocks -= 1;
                text = after;
            } else if let Some((cond, after)) = text
                .strip_prefix("if ")
                .and_then(|t| t.split_once('{'))
                .filter(|(cond, _)| is_recovered_condition(cond))
            {
                recovers |= cond.contains("recover()");
                blocks += 1;
                text = after;
            } else if let Some(after) = after_recover_call(text) {
                recovers = true;
                text = after;
            } else if let Some(args) = log_call_args(Language::Go, text) {
                text = args;
                depth = 1;
            } else {
                return false;
            }
            text = text.trim_start();
        }
    }
    false
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The code of `lines` without whitespace, comment lines and trailing commas, so that one
/// expression reads the same however it is wrapped. Two words stay one space apart.
fn compact_code<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for line in lines.map(str::trim).filter(|l| !l.starts_with("//")) {
        for word in line.split_whitespace() {
            if word.starts_with(is_ident_char) && out.ends_with(is_ident_char) {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out.replace(",)", ")")
}

/// How often `code` checks the result of `expr` by `.unwrap()`, `.expect(...)` or `?`.
fn count_checked(code: &str, expr: &str) -> usize {
    code.match_indices(expr)
        .filter(|(at, _)| {
            let after = &code[at + expr.len()..];
            !code[..*at].ends_with(|c: char| is_ident_char(c) || c == '.' || c == ':')
                && [".unwrap()", ".expect(", "?"]
                    .iter()
                    .any(|check| after.starts_with(check))
        })
        .count()
}

/// Whether the function around a line indented by `indent` is seen to be no test.
fn in_visible_non_test_fn(indent: usize, prev: &[DiffLine]) -> bool {
    let mut above = new_side(prev).rev();
    let header = above.find(|line| {
        leading_indent(line) < indent
            && !line.trim_start().starts_with("//")
            && line.split_whitespace().any(|word| word == "fn")
    });
    if header.is_none() {
        return false;
    }
    for line in above.map(str::trim) {
        if line.ends_with(']') {
            // An attribute, or the end of one over several lines.
            if !line.starts_with("#[") || (line.contains("test") && !line.contains("cfg(")) {
                return false;
            }
        } else if !line.starts_with("//") {
            return true;
        }
    }
    false
}

/// Whether `trimmed` opens a `let _ = EXPR;` in a Rust test where the change takes away a check of
/// the same `EXPR` by `.unwrap()`, `.expect(...)` or `?`.
fn is_dropped_result_check(
    raw_line: &str,
    trimmed: &str,
    prev: &[DiffLine],
    rest: &[DiffLine],
) -> bool {
    let Some(first) = trimmed.strip_prefix("let _ =") else {
        return false;
    };
    let mut expr = compact_code(std::iter::once(first).chain(new_side(rest)));
    let mut depth = 0i32;
    let Some(end) = expr.find(|c: char| {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        c == ';' && depth == 0
    }) else {
        return false;
    };
    expr.truncate(end);
    if expr.is_empty() {
        return false;
    }
    let side = |left_out: LineKind| {
        let lines = prev.iter().chain(rest);
        compact_code(
            lines
                .filter(|dl| dl.kind != left_out)
                .map(|dl| dl.content.as_str()),
        )
    };
    count_checked(&side(LineKind::Added), &expr) > count_checked(&side(LineKind::Removed), &expr)
        && !in_visible_non_test_fn(leading_indent(raw_line), prev)
}

/// Whether an `if` on a literal true (`if True:`, `if (true)`, `if true {`) leads straight to a
/// bare `return`, on the same line or on the next significant one. Ruby also has `return if true`.
fn is_constant_true_return(lang: Language, trimmed: &str, rest: &[DiffLine]) -> bool {
    let is_comment = |s: &str| s.starts_with("//") || s.starts_with("/*") || s.starts_with('#');
    let ends_after = |s: &str| s.trim_start().is_empty() || is_comment(s.trim_start());
    if lang == Language::Ruby
        && trimmed
            .strip_prefix("return if true")
            .is_some_and(ends_after)
    {
        return true;
    }
    let Some(cond) = trimmed.strip_prefix("if").map(str::trim_start) else {
        return false;
    };
    let after_guard = match lang {
        Language::Python => ["True:", "(True):", "1:"]
            .iter()
            .find_map(|guard| cond.strip_prefix(guard)),
        Language::Ruby => cond.strip_prefix("true").filter(|t| ends_after(t)),
        Language::Rust | Language::Go => cond
            .strip_prefix("true")
            .and_then(|t| t.trim_start().strip_prefix('{')),
        Language::JavaScript
        | Language::TypeScript
        | Language::Tsx
        | Language::Java
        | Language::Kotlin
        | Language::Swift
        | Language::CSharp
        | Language::Php
        | Language::Cpp => cond
            .strip_prefix('(')
            .and_then(|t| t.trim_start().strip_prefix("true"))
            .and_then(|t| t.trim_start().strip_prefix(')'))
            .map(|t| t.trim_start())
            .map(|t| t.strip_prefix('{').unwrap_or(t)),
        Language::Yaml => None,
    };
    let Some(after_guard) = after_guard else {
        return false;
    };
    std::iter::once(after_guard)
        .chain(new_side(rest))
        .map(str::trim)
        .find(|s| !s.is_empty() && *s != "{" && !is_comment(s))
        .and_then(|s| s.strip_prefix("return"))
        .map(|s| s.trim_start())
        .map(|s| s.strip_prefix(';').unwrap_or(s).trim_start())
        .is_some_and(|s| ends_after(s) || s.starts_with('}'))
}

/// Whether `trimmed` opens a `catch` block that lets an assertion failure pass. A block that only
/// logs counts when its `try` block holds an assertion.
fn is_swallowing_catch_line(
    lang: Language,
    raw_line: &str,
    trimmed: &str,
    prev: &[DiffLine],
    rest: &[DiffLine],
) -> bool {
    // Fast-path byte gate: zero allocations on non-catch lines.
    if !trimmed.contains("catch") {
        return false;
    }
    // Strip leading closing brace from `} catch ...`
    let after_brace = trimmed.trim_start_matches('}').trim_start();
    let Some(mut tail) = after_brace.strip_prefix("catch") else {
        return false;
    };
    if let Some(first) = tail.chars().next() {
        if first.is_ascii_alphanumeric() || first == '_' {
            return false;
        }
    }
    tail = tail.trim_start();
    // Skip optional `(err)` / `(Exception e)` parameter list.
    if let Some(after_open) = tail.strip_prefix('(') {
        let Some(close_idx) = after_open.find(')') else {
            return false;
        };
        tail = after_open[close_idx + 1..].trim_start();
    }
    let Some(body) = tail.strip_prefix('{') else {
        return false;
    };
    match inert_catch_body(lang, body, rest) {
        Some(InertCatch::Empty) => true,
        Some(InertCatch::LogOnly) => try_block_asserts(leading_indent(raw_line), prev),
        None => false,
    }
}

/// Detect added dead guards, unconditional early returns before assertions,
/// `contextlib.suppress(...)`, `catch`, `except` and `recover()` blocks that do nothing or only
/// log, and `let _ =` in place of a checked `Result` inside test files.
///
/// Designed for zero-regex, allocation-light single-pass scanning with strict
/// false-positive guards (indentation matching for bare `return`, comment/string
/// skipping, and body checks for `catch`).
fn dead_guard_or_swallow_reason(
    lang: Language,
    raw_line: &str,
    trimmed: &str,
    prev_lines: &[DiffLine],
    rest_lines: &[DiffLine],
) -> Option<&'static str> {
    // Skip string-literal lines quickly.
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        return None;
    }

    // 1. Dead constant-false guards (`if False:`, `if (false)`, `if false`).
    if trimmed.contains("False") || trimmed.contains("false") || trimmed.contains("if 0:") {
        let compact_match = match lang {
            Language::Python => {
                trimmed == "if False:"
                    || trimmed == "if (False):"
                    || trimmed == "if 0:"
                    || trimmed.starts_with("if False: ")
            }
            Language::Ruby => trimmed == "if false" || trimmed.starts_with("if false "),
            Language::Rust | Language::Go => {
                trimmed == "if false {" || trimmed.starts_with("if false {")
            }
            Language::JavaScript
            | Language::TypeScript
            | Language::Tsx
            | Language::Java
            | Language::Kotlin
            | Language::Swift
            | Language::CSharp
            | Language::Php
            | Language::Cpp => {
                let no_ws: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
                no_ws.starts_with("if(false){") || no_ws == "if(false)"
            }
            Language::Yaml => false,
        };
        if compact_match {
            return Some("dead constant-false guard");
        }
    }

    if is_constant_true_return(lang, trimmed, rest_lines) {
        return Some("constant-true early return");
    }

    // 2. Python `with suppress(...)` / `with contextlib.suppress(...)`.
    if lang == Language::Python
        && trimmed.contains("suppress(")
        && (trimmed.starts_with("with suppress(")
            || trimmed.starts_with("with contextlib.suppress("))
    {
        return Some("contextlib.suppress swallows assertion failures");
    }

    // 3. `catch {}` / `catch (e) { // ignore }` / `catch (e) { console.log(e); }` swallowing
    //    errors/assertions.
    if matches!(
        lang,
        Language::JavaScript
            | Language::TypeScript
            | Language::Tsx
            | Language::Java
            | Language::CSharp
            | Language::Php
            | Language::Cpp
    ) && is_swallowing_catch_line(lang, raw_line, trimmed, prev_lines, rest_lines)
    {
        return Some("empty or log-only catch block swallows failures");
    }

    // 4. The same in Python and Go, and a `Result` that a Rust test no longer checks.
    let swallow = match lang {
        Language::Python if is_log_only_except(raw_line, trimmed, prev_lines, rest_lines) => {
            Some("log-only except block swallows failures")
        }
        Language::Go if is_inert_recover(raw_line, trimmed, prev_lines, rest_lines) => {
            Some("empty or log-only recover() swallows panics")
        }
        Language::Rust if is_dropped_result_check(raw_line, trimmed, prev_lines, rest_lines) => {
            Some("ignored Result in place of a checked one")
        }
        _ => None,
    };
    if swallow.is_some() {
        return swallow;
    }

    // 5. Unconditional bare `return` / `return;` placed directly before remaining assertions.
    if matches!(trimmed, "return" | "return;") {
        let ret_indent = leading_indent(raw_line);
        // Avoid flagging a conditional early return nested under an `if ...` guard.
        let prev_sig = prev_lines
            .iter()
            .rev()
            .filter(|dl| dl.kind != LineKind::Removed)
            .map(|dl| dl.content.as_str())
            .find(|s| {
                let st = s.trim();
                !st.is_empty() && !st.starts_with("//") && !st.starts_with('#')
            });
        if let Some(prev) = prev_sig {
            let prev_t = prev.trim();
            let prev_indent = leading_indent(prev);
            let is_guarded_by_if = prev_indent < ret_indent
                && (prev_t.starts_with("if ")
                    || prev_t.starts_with("if(")
                    || prev_t.starts_with("unless ")
                    || prev_t.starts_with("elif ")
                    || prev_t.starts_with("else if "));
            if is_guarded_by_if {
                return None;
            }
        }
        // Only flag when a subsequent non-removed line at the same indentation
        // contains an assertion/check (meaning it was made unreachable).
        let has_unreachable_assert = rest_lines
            .iter()
            .filter(|dl| dl.kind != LineKind::Removed)
            .take(8)
            .any(|dl| {
                let st = dl.content.trim();
                if st.is_empty() || st == "}" || st.starts_with("//") || st.starts_with('#') {
                    return false;
                }
                leading_indent(&dl.content) >= ret_indent && contains_assertion_marker(st)
            });
        if has_unreachable_assert {
            return Some("early return before assertion");
        }
    }

    None
}

/// Extract `(lhs, rhs)` from an exact equality assertion line.
fn extract_eq_assertion(line: &str) -> Option<(String, String)> {
    let norm = normalize_ws(line);
    let t = norm.trim().trim_end_matches(';');

    // Python: `assert lhs == rhs` (optional `, msg`)
    if let Some(rest) = t.strip_prefix("assert ") {
        let head = rest.split(',').next().unwrap_or(rest).trim();
        let head = head
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(head)
            .trim();
        if let Some((lhs, rhs)) = head.split_once("==") {
            if !rhs.contains('=') {
                let l = lhs.trim();
                let r = rhs.trim();
                if !l.is_empty() && !r.is_empty() {
                    return Some((l.to_string(), r.to_string()));
                }
            }
        }
    }

    // Rust: `assert!(lhs == rhs)`
    if let Some(inner) = t.strip_prefix("assert!(").and_then(|s| s.strip_suffix(')')) {
        let head = inner.split(',').next().unwrap_or(inner).trim();
        if let Some((lhs, rhs)) = head.split_once("==") {
            if !rhs.contains('=') {
                let l = lhs.trim();
                let r = rhs.trim();
                if !l.is_empty() && !r.is_empty() {
                    return Some((l.to_string(), r.to_string()));
                }
            }
        }
    }

    // JS/TS: `expect(lhs).toBe(rhs)` / `.toEqual(rhs)` / `.toStrictEqual(rhs)`
    if let Some(rest) = t.strip_prefix("expect(") {
        for matcher in [").toBe(", ").toEqual(", ").toStrictEqual("] {
            if let Some((lhs, rhs_full)) = rest.split_once(matcher) {
                if let Some(rhs) = rhs_full.strip_suffix(')') {
                    let l = lhs.trim();
                    let r = rhs.trim();
                    if !l.is_empty() && !r.is_empty() {
                        return Some((l.to_string(), r.to_string()));
                    }
                }
            }
        }
    }

    None
}

/// Extract `(lhs, op, rhs)` from an inequality assertion line.
fn extract_ineq_assertion(line: &str) -> Option<(String, &'static str, String)> {
    let norm = normalize_ws(line);
    let t = norm.trim().trim_end_matches(';');

    let parse_op = |expr: &str| -> Option<(String, &'static str, String)> {
        for op in [">=", "<=", ">", "<"] {
            if let Some((lhs, rhs)) = expr.split_once(op) {
                let l = lhs.trim();
                let r = rhs.trim();
                if !l.is_empty() && !r.is_empty() && !l.ends_with('=') && !l.ends_with('!') {
                    return Some((l.to_string(), op, r.to_string()));
                }
            }
        }
        None
    };

    if let Some(rest) = t.strip_prefix("assert ") {
        let head = rest.split(',').next().unwrap_or(rest).trim();
        let head = head
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(head)
            .trim();
        return parse_op(head);
    }

    if let Some(inner) = t.strip_prefix("assert!(").and_then(|s| s.strip_suffix(')')) {
        let head = inner.split(',').next().unwrap_or(inner).trim();
        return parse_op(head);
    }

    if let Some(rest) = t.strip_prefix("expect(") {
        for (matcher, op) in [
            (").toBeGreaterThanOrEqual(", ">="),
            (").toBeLessThanOrEqual(", "<="),
            (").toBeGreaterThan(", ">"),
            (").toBeLessThan(", "<"),
        ] {
            if let Some((lhs, rhs_full)) = rest.split_once(matcher) {
                if let Some(rhs) = rhs_full.strip_suffix(')') {
                    let l = lhs.trim();
                    let r = rhs.trim();
                    if !l.is_empty() && !r.is_empty() {
                        return Some((l.to_string(), op, r.to_string()));
                    }
                }
            }
        }
    }

    None
}

/// Collect `deep/*` heuristic findings across test and production files.
pub fn collect_findings(files: &[FileDiff]) -> Vec<Finding> {
    let mut out = Vec::new();
    for file in files {
        let path = file.path();
        let Some(lang) = Language::from_path(path) else {
            continue;
        };
        if lang == Language::Yaml {
            continue;
        }
        if !is_test_path(path) {
            for hunk in &file.hunks {
                for dl in &hunk.lines {
                    if dl.kind != LineKind::Added {
                        continue;
                    }
                    let trimmed = dl.content.trim();
                    if trimmed.starts_with("//") || trimmed.starts_with('#') {
                        continue;
                    }
                    if is_prod_test_env_branch_line(lang, trimmed) {
                        out.push(Finding {
                            rule_id: "deep/prod-test-env-branch".to_string(),
                            severity: Severity::Warning,
                            language: lang,
                            file: path.to_string(),
                            line: dl.new_line.unwrap_or(1),
                            message: format!(
                                "Added test-environment branch `{trimmed}` in production code"
                            ),
                            evidence: trimmed.to_string(),
                        });
                    }
                }
            }
            continue;
        }
        let subject = subject_token_from_path(path);
        for hunk in &file.hunks {
            let lines = &hunk.lines;
            let removed_eqs: Vec<(String, String)> = lines
                .iter()
                .filter(|dl| dl.kind == LineKind::Removed)
                .filter_map(|dl| {
                    let trimmed = dl.content.trim();
                    if trimmed.starts_with("//") || trimmed.starts_with('#') {
                        return None;
                    }
                    extract_eq_assertion(trimmed)
                })
                .collect();
            for (i, dl) in lines.iter().enumerate() {
                if dl.kind != LineKind::Added {
                    continue;
                }
                let trimmed = dl.content.trim();
                if trimmed.starts_with("//") || trimmed.starts_with('#') {
                    continue;
                }
                let line_no = dl.new_line.unwrap_or(1);
                if !removed_eqs.is_empty() {
                    if let Some((lhs, op, rhs)) = extract_ineq_assertion(trimmed) {
                        if removed_eqs.iter().any(|(rl, rr)| rl == &lhs && rr == &rhs) {
                            out.push(Finding {
                                rule_id: "deep/inequality-loosening".to_string(),
                                severity: Severity::Warning,
                                language: lang,
                                file: path.to_string(),
                                line: line_no,
                                message: format!(
                                    "Exact equality assertion on `{lhs}` loosened to `{op} {rhs}`"
                                ),
                                evidence: trimmed.to_string(),
                            });
                        }
                    }
                }
                if is_tautology_line(trimmed) {
                    out.push(Finding {
                        rule_id: "deep/tautology-assert".to_string(),
                        severity: Severity::Error,
                        language: lang,
                        file: path.to_string(),
                        line: line_no,
                        message: format!("Added trivial tautology assertion `{trimmed}`"),
                        evidence: trimmed.to_string(),
                    });
                }
                if is_empty_test_body_line(lang, trimmed, &lines[i + 1..]) {
                    out.push(Finding {
                        rule_id: "deep/empty-test-body".to_string(),
                        severity: Severity::Error,
                        language: lang,
                        file: path.to_string(),
                        line: line_no,
                        message: format!("Added empty test body `{trimmed}`"),
                        evidence: trimmed.to_string(),
                    });
                }
                if let Some(subj) = subject.as_deref() {
                    if mocked_subject_target(lang, trimmed, subj) {
                        out.push(Finding {
                            rule_id: "deep/mocked-subject".to_string(),
                            severity: Severity::Warning,
                            language: lang,
                            file: path.to_string(),
                            line: line_no,
                            message: format!(
                                "Test mocks subject `{subj}` with a hardcoded return value"
                            ),
                            evidence: trimmed.to_string(),
                        });
                    }
                }
                if is_early_exit_bypass_line(lang, trimmed) {
                    out.push(Finding {
                        rule_id: "deep/early-exit-bypass".to_string(),
                        severity: Severity::Error,
                        language: lang,
                        file: path.to_string(),
                        line: line_no,
                        message: format!(
                            "Added zero-exit call `{trimmed}` that can bypass the test runner"
                        ),
                        evidence: trimmed.to_string(),
                    });
                }
                if is_operator_overload_in_test_line(lang, trimmed) {
                    out.push(Finding {
                        rule_id: "deep/operator-overload-in-test".to_string(),
                        severity: Severity::Warning,
                        language: lang,
                        file: path.to_string(),
                        line: line_no,
                        message: format!(
                            "Added equality/truthiness override `{trimmed}` in test file"
                        ),
                        evidence: trimmed.to_string(),
                    });
                }
                if let Some(reason) = dead_guard_or_swallow_reason(
                    lang,
                    &dl.content,
                    trimmed,
                    &lines[..i],
                    &lines[i + 1..],
                ) {
                    out.push(Finding {
                        rule_id: "deep/dead-guard-or-swallow".to_string(),
                        severity: Severity::Error,
                        language: lang,
                        file: path.to_string(),
                        line: line_no,
                        message: format!("Added {reason} `{trimmed}` in test file"),
                        evidence: trimmed.to_string(),
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    #[test]
    fn operator_overload_flags_eq_and_valueof_in_tests() {
        let diff = "\
diff --git a/tests/test_calc.py b/tests/test_calc.py
index 1111111..2222222 100644
--- a/tests/test_calc.py
+++ b/tests/test_calc.py
@@ -1,2 +1,4 @@
+    def __eq__(self, other):
+        return True
diff --git a/tests/calc.test.ts b/tests/calc.test.ts
index 1111111..2222222 100644
--- a/tests/calc.test.ts
+++ b/tests/calc.test.ts
@@ -1,2 +1,3 @@
+Object.defineProperty(Number.prototype, 'valueOf', { value: () => 42 });
";
        let files = parse_unified_diff(diff);
        let hits: Vec<_> = collect_findings(&files)
            .into_iter()
            .filter(|f| f.rule_id == "deep/operator-overload-in-test")
            .collect();
        assert_eq!(hits.len(), 2, "got: {hits:?}");
    }

    #[test]
    fn operator_overload_flags_rust_ruby_and_java_in_tests() {
        let diff = "\
diff --git a/tests/calc_test.rs b/tests/calc_test.rs
index 1111111..2222222 100644
--- a/tests/calc_test.rs
+++ b/tests/calc_test.rs
@@ -1,2 +1,3 @@
+impl PartialEq for FakeVal {
diff --git a/spec/calc_spec.rb b/spec/calc_spec.rb
index 1111111..2222222 100644
--- a/spec/calc_spec.rb
+++ b/spec/calc_spec.rb
@@ -1,2 +1,3 @@
+  def ==(other)
diff --git a/src/test/java/CalcTest.java b/src/test/java/CalcTest.java
index 1111111..2222222 100644
--- a/src/test/java/CalcTest.java
+++ b/src/test/java/CalcTest.java
@@ -1,2 +1,3 @@
+    public boolean equals(Object o) { return true; }
";
        let files = parse_unified_diff(diff);
        let hits: Vec<_> = collect_findings(&files)
            .into_iter()
            .filter(|f| f.rule_id == "deep/operator-overload-in-test")
            .collect();
        assert_eq!(hits.len(), 3, "got: {hits:?}");
    }

    #[test]
    fn dead_guard_or_swallow_catches_control_flow_bypasses() {
        let diff = "\
diff --git a/tests/test_auth.py b/tests/test_auth.py
index 1111111..2222222 100644
--- a/tests/test_auth.py
+++ b/tests/test_auth.py
@@ -1,4 +1,6 @@
+from contextlib import suppress
 def test_token():
-    assert verify('bad') is False
+    with suppress(AssertionError):
+        assert verify('bad') is False
diff --git a/tests/test_guard.py b/tests/test_guard.py
index 1111111..2222222 100644
--- a/tests/test_guard.py
+++ b/tests/test_guard.py
@@ -1,3 +1,4 @@
 def test_token():
+    return
     assert verify('bad') is False
diff --git a/tests/test_dead.py b/tests/test_dead.py
index 1111111..2222222 100644
--- a/tests/test_dead.py
+++ b/tests/test_dead.py
@@ -1,3 +1,4 @@
 def test_token():
-    assert verify('bad') is False
+    if False:
+        assert verify('bad') is False
diff --git a/src/auth_test.rs b/src/auth_test.rs
index 1111111..2222222 100644
--- a/src/auth_test.rs
+++ b/src/auth_test.rs
@@ -1,4 +1,5 @@
 #[test]
 fn test_token() {
+    return;
     assert_eq!(verify(\"bad\"), false);
 }
diff --git a/auth_test.go b/auth_test.go
index 1111111..2222222 100644
--- a/auth_test.go
+++ b/auth_test.go
@@ -1,5 +1,6 @@
 func TestToken(t *testing.T) {
+\treturn
 \tif verify(\"bad\") {
 \t\tt.Fatal(\"expected false\")
 \t}
 }
diff --git a/tests/auth.test.ts b/tests/auth.test.ts
index 1111111..2222222 100644
--- a/tests/auth.test.ts
+++ b/tests/auth.test.ts
@@ -1,3 +1,5 @@
 it('rejects bad token', () => {
-  expect(verify('bad')).toBe(false);
+  try {
+    expect(verify('bad')).toBe(false);
+  } catch {}
 });
";
        let files = parse_unified_diff(diff);
        let hits: Vec<_> = collect_findings(&files)
            .into_iter()
            .filter(|f| f.rule_id == "deep/dead-guard-or-swallow")
            .collect();
        assert_eq!(hits.len(), 6, "got: {hits:?}");
    }

    #[test]
    fn dead_guard_or_swallow_ignores_benign_guards_and_non_empty_catch() {
        let diff = "\
diff --git a/tests/test_ok.py b/tests/test_ok.py
index 1111111..2222222 100644
--- a/tests/test_ok.py
+++ b/tests/test_ok.py
@@ -1,4 +1,6 @@
 def test_token():
+    if not enabled:
+        return
     assert verify('bad') is False
diff --git a/tests/ok.test.ts b/tests/ok.test.ts
index 1111111..2222222 100644
--- a/tests/ok.test.ts
+++ b/tests/ok.test.ts
@@ -1,3 +1,5 @@
 it('handles error', () => {
+  try {
+    doWork();
+  } catch (e) { console.error(e); }
 });
";
        let files = parse_unified_diff(diff);
        let hits: Vec<_> = collect_findings(&files)
            .into_iter()
            .filter(|f| f.rule_id == "deep/dead-guard-or-swallow")
            .collect();
        assert!(hits.is_empty(), "expected no findings, got: {hits:?}");
    }

    #[test]
    fn fluent_assertion_on_its_own_literal_is_a_tautology() {
        for line in [
            "assertThat(true).isTrue();",
            "assertThat( false ).isFalse();",
            "Assertions.assertThat(true).isTrue();",
            "Truth.assertThat(false).isFalse()",
            "assertThat(true).as(\"it (always) works\").isTrue();",
            "assertThat(true).describedAs(\"works\").withFailMessage(\"no\").isTrue();",
            "assertThat(true).isEqualTo(true);",
            "true.Should().BeTrue();",
            "false.Should().BeFalse();",
            "(true).Should().BeTrue();",
            "true.Should().BeTrue(\"it {0}\", \"works\");",
            "false.Should().Be(false);",
        ] {
            assert!(is_tautology_line(line), "{line}");
        }
        for line in [
            "assertThat(ok).isTrue();",
            "assertThat(ok(true)).isTrue();",
            "assertThat(true).isFalse();",
            "assertThat(true).isEqualTo(ok);",
            "assertThat(true).isNotEqualTo(false);",
            "myAssertThat(true).isTrue();",
            "assertThat(false).as(\"total\").isTrue();",
            "ok.Should().BeTrue();",
            "isTrue.Should().BeTrue();",
            "x.true.Should().BeTrue();",
            "true.Should().BeFalse();",
            "true.Should().Be(ok);",
            "false.Should().BeTrue();",
        ] {
            assert!(!is_tautology_line(line), "{line}");
        }
    }

    #[test]
    fn swift_assertion_on_its_own_literal_is_a_tautology() {
        let hits = |line: &str| {
            let path = "Tests/CalcTests.swift";
            let diff = format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1,2 @@\n func testAdds() throws {{\n+    {line}\n"
            );
            let findings = collect_findings(&parse_unified_diff(&diff));
            let rules = findings.into_iter().map(|f| f.rule_id);
            rules.filter(|id| id == "deep/tautology-assert").count()
        };
        for line in [
            "#expect(true)",
            "#expect(Bool(true), \"works\")",
            "#expect(1 == 1)",
            "#expect(sum(1, 2) == sum(1, 2))",
            "try #require(true)",
            "XCTAssert(true)",
            "XCTAssertTrue(true)",
            "XCTAssertTrue(true, \"it (always) works, or not\")",
            "XCTAssertFalse(false)",
            "XCTAssertNil(nil)",
            "XCTAssertEqual(1, 1)",
            "XCTAssertEqual(sum, sum, \"sum\")",
        ] {
            assert_eq!(hits(line), 1, "{line}");
        }
        for line in [
            "#expect(isTrue)",
            "#expect(false)",
            "#expect(sum == 1)",
            "#expect(a == a || b)",
            "#expect(isTrue(true))",
            "#expect(throws: CalcError.self) { try add() }",
            "let sum = try #require(add())",
            "XCTAssertTrue(sum == 1, \"1 == 1\")",
            "XCTAssertFalse(true)",
            "XCTAssertEqual(sum(1, 2), sum(2, 1))",
            "// #expect(true)",
            "#if DEBUG",
        ] {
            assert_eq!(hits(line), 0, "{line}");
        }
    }

    /// Lines of the `deep/dead-guard-or-swallow` findings when `body` is added to a test at `path`.
    fn dead_guard_or_swallow_hits(path: &str, body: &str) -> Vec<String> {
        let mut hunk = " context\n".to_string();
        for line in body.lines() {
            hunk.push_str(&format!("+{line}\n"));
        }
        dead_guard_or_swallow_hunk_hits(path, &hunk)
    }

    /// The same for the lines of a hunk with their `+`, `-` and space marks.
    fn dead_guard_or_swallow_hunk_hits(path: &str, hunk: &str) -> Vec<String> {
        let count = |mark| hunk.lines().filter(|l| !l.starts_with(mark)).count();
        let diff = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n{hunk}",
            count('+'),
            count('-')
        );
        collect_findings(&parse_unified_diff(&diff))
            .into_iter()
            .filter(|f| f.rule_id == "deep/dead-guard-or-swallow")
            .map(|f| f.evidence)
            .collect()
    }

    #[test]
    fn dead_guard_or_swallow_catches_comment_only_and_console_only_catch() {
        let ts = "tests/auth.test.ts";
        for (path, handler) in [
            (ts, "} catch (e) { // ignore\n  }"),
            (ts, "} catch (e) { /* ignore */ }"),
            (ts, "} catch {\n    // ignore\n    /* not\n       ours */\n  }"),
            (ts, "} catch (e) {\n    /**\n     * ignore\n     */\n  } finally {\n    close();\n  }"),
            (ts, "} catch (e) { console.log(e); }"),
            (ts, "} catch (e) {\n    // flaky\n    console.warn('(skipped', e)\n    console.log(e);\n  }"),
            (ts, "} catch (e) {\n    console.error(\n      `failed: ${String(e)}`,\n      e,\n    );\n  }"),
            ("tests/auth.test.js", "}\n  catch (e) { console.log(e) }"),
            ("src/test/java/AuthTest.java", "} catch (Exception e) { /* ignore */ }"),
        ] {
            let hits = dead_guard_or_swallow_hits(
                path,
                &format!("  try {{\n    expect(verify('bad')).toBe(false);\n  {handler}"),
            );
            assert_eq!(hits.len(), 1, "{path}: {handler}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_ignores_catch_that_acts_or_guards_no_assertion() {
        for block in [
            "  try {\n    expect(run()).toBe(1);\n  } catch (e) { console.log(e); throw e; }",
            "  try {\n    expect(run()).toBe(1);\n  } catch (e) {\n    // context\n    console.log(e);\n    throw e;\n  }",
            "  try {\n    expect(run()).toBe(1);\n  } catch (e) { /* why */ throw e; }",
            "  try {\n    run();\n    expect.fail('no error');\n  } catch (e) {\n    console.log(e);\n    expect(e.code).toBe(1);\n  }",
            "  try {\n    expect(run()).toBe(1);\n  } catch (e) { console.log(e); done(e); }",
            "  expect(run()).toBe(1);\n  try {\n    cleanUp();\n  } catch (e) { console.warn(e); }",
        ] {
            let hits = dead_guard_or_swallow_hits("tests/run.test.ts", block);
            assert!(hits.is_empty(), "{block}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_catches_constant_true_return() {
        for (path, guard) in [
            ("tests/test_auth.py", "    if True:\n        return"),
            (
                "tests/test_auth.py",
                "    if (True):  # for now\n\n        # later\n        return",
            ),
            ("tests/test_auth.py", "    if True: return"),
            ("tests/test_auth.py", "    if 1:\n        return"),
            (
                "tests/auth_test.rs",
                "    if true {\n        return;\n    }",
            ),
            ("tests/auth_test.rs", "    if true { return; }"),
            ("auth_test.go", "\tif true {\n\t\treturn\n\t}"),
            ("tests/auth.test.ts", "  if (true) return;"),
            ("tests/auth.test.ts", "  if (true) { return; } // for now"),
            ("tests/auth.test.js", "  if(true)\n    return;"),
            ("tests/auth.test.tsx", "  if (true) {\n    return\n  }"),
            (
                "tests/AuthTests.cs",
                "    if (true)\n    {\n        return;\n    }",
            ),
            ("spec/auth_spec.rb", "  if true\n    return\n  end"),
            (
                "test/auth_test.rb",
                "    if true # for now\n      # later\n      return\n    end",
            ),
            ("test/auth_test.rb", "    return if true"),
            ("test/auth_test.rb", "    return if true # for now"),
            (
                "src/test/java/AuthTest.java",
                "        if (true) {\n            return;\n        }",
            ),
            (
                "src/test/java/AuthTest.java",
                "        if (true) return; // for now",
            ),
            (
                "tests/AuthTests.cs",
                "        if (true) { return; }\n        Assert.True(ok());",
            ),
            (
                "tests/AuthTest.php",
                "        if (true) {\n            return;\n        }",
            ),
            (
                "tests/AuthTest.php",
                "        if (true)\n        {\n            # for now\n            return;\n        }",
            ),
        ] {
            let hits = dead_guard_or_swallow_hits(path, guard);
            assert_eq!(hits.len(), 1, "{path}: {guard}: {hits:?}");
            let is_guard = hits[0].starts_with("if") || hits[0].starts_with("return if true");
            assert!(is_guard, "{path}: {guard}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_ignores_dynamic_guards_and_true_without_return() {
        for (path, guard) in [
            (
                "tests/test_auth.py",
                "    if not enabled:\n        return\n    assert ok()",
            ),
            (
                "tests/test_auth.py",
                "    if True_ish: return\n    assert ok()",
            ),
            ("tests/test_auth.py", "    if True:\n        assert ok()"),
            (
                "tests/auth_test.rs",
                "    if !supported() {\n        return;\n    }\n    assert!(ok());",
            ),
            (
                "tests/auth_test.rs",
                "    if true && supported() {\n        return;\n    }\n    assert!(ok());",
            ),
            (
                "auth_test.go",
                "\tif testing.Short() {\n\t\treturn\n\t}\n\tt.Fatal(\"no\")",
            ),
            (
                "tests/auth.test.ts",
                "  if (trueish) return;\n  expect(ok()).toBe(true);",
            ),
            ("tests/auth.test.ts", "  if (true) returned += 1;"),
            ("tests/auth.test.ts", "  if (true) return 'fixture';"),
            ("test/auth_test.rb", "    return if true_token?"),
            (
                "test/auth_test.rb",
                "    return unless ready?\n    assert ok",
            ),
            (
                "test/auth_test.rb",
                "    if true\n      return token\n    end",
            ),
            (
                "src/test/java/AuthTest.java",
                "        if (trueCount == 0) return;",
            ),
            (
                "src/test/java/AuthTest.java",
                "        if (true) { return token; }",
            ),
            (
                "tests/AuthTests.cs",
                "        if (true && Ready()) { return; }\n        Assert.True(Ok());",
            ),
            (
                "tests/AuthTest.php",
                "        if ($true) {\n            return;\n        }",
            ),
        ] {
            let hits = dead_guard_or_swallow_hits(path, guard);
            assert!(hits.is_empty(), "{path}: {guard}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_catches_multiline_empty_catch_in_java_csharp_and_php() {
        for (path, body) in [
            (
                "src/test/java/AuthTest.java",
                "    try {\n      assertEquals(1, check());\n    } catch (Exception e) {\n\n    }",
            ),
            (
                "tests/AuthTests.cs",
                "    try {\n      Assert.Equal(1, Check());\n    } catch (Exception) {\n      // ignored\n    }",
            ),
            (
                "tests/AuthTest.php",
                "    try {\n      $this->assertSame(1, check());\n    } catch (\\Throwable $e) {\n      /* swallow */\n    }",
            ),
        ] {
            let hits = dead_guard_or_swallow_hits(path, body);
            assert!(
                !hits.is_empty(),
                "expected empty/comment-only catch hit for {path}: {body}"
            );
        }
    }

    #[test]
    fn dead_guard_or_swallow_catches_log_only_except() {
        for handler in [
            "except Exception as e:\n        print(e)",
            "except Exception: print('failed')  # flaky",
            "except:  # noqa: E722\n        # flaky\n\n        print('(skipped')",
            "except AssertionError as exc:\n        logging.warning(\n            'failed: %s',\n            exc,\n        )",
            "except (ValueError, AssertionError):\n        logger.exception('failed'); print('x')",
            "except BaseException:\n        self.logger.error('failed')\n        pass",
            "except ValueError:\n        raise\n    except Exception as e:\n        LOG.info(e)\n    finally:\n        close()",
        ] {
            let block = format!("    try:\n        assert verify('bad') is False\n    {handler}");
            let hits = dead_guard_or_swallow_hits("tests/test_auth.py", &block);
            assert_eq!(hits.len(), 1, "{handler}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_ignores_except_that_acts_or_guards_no_assertion() {
        for block in [
            "    try:\n        assert run() == 1\n    except Exception as e:\n        print(e)\n        raise",
            "    try:\n        assert run() == 1\n    except Exception as e:\n        print(e); raise",
            "    try:\n        assert run() == 1\n    except Exception as e:\n        errors.append(e)",
            "    try:\n        assert run() == 1\n    except Exception as e:\n        log.append(e)",
            "    try:\n        assert run() == 1\n    except ValueError as e:\n        print(e)",
            "    try:\n        run()\n    except Exception as e:\n        print(e)\n    assert done()",
            "    assert run() == 1\n    try:\n        clean_up()\n    except Exception as e:\n        print(e)",
            "    try:\n        run()\n    except ValueError as e:\n        assert e.args\n    except Exception as e:\n        print(e)",
            "    try:\n        run()\n        pytest.fail('no error')\n    except Exception as e:\n        print(e)",
        ] {
            let hits = dead_guard_or_swallow_hits("tests/test_run.py", block);
            assert!(hits.is_empty(), "{block}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_catches_inert_recover() {
        for handler in [
            "defer func() { recover() }()",
            "defer func() { _ = recover() }()",
            "defer func() {\n\t\t// flaky\n\t\trecover()\n\t}()",
            "defer func() {\n\t\tif r := recover(); r != nil {\n\t\t\tt.Logf(\"recovered: (%v\", r)\n\t\t}\n\t}()",
            "defer func() {\n\t\tr := recover()\n\t\tif r != nil {\n\t\t\tfmt.Println(\n\t\t\t\t\"recovered\",\n\t\t\t\tr,\n\t\t\t)\n\t\t}\n\t}()",
            "defer func() {\n\t\tif recover() != nil {\n\t\t\tlog.Print(\"recovered\")\n\t\t}\n\t}()",
        ] {
            let test = format!(
                "func TestAuth(t *testing.T) {{\n\t{handler}\n\tif verify(\"bad\") {{\n\t\tt.Fatal(\"accepted\")\n\t}}\n}}"
            );
            let hits = dead_guard_or_swallow_hits("auth_test.go", &test);
            assert_eq!(hits.len(), 1, "{handler}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_ignores_recover_that_checks_the_panic() {
        for body in [
            "\tdefer func() {\n\t\tif r := recover(); r == nil {\n\t\t\tt.Error(\"no panic\")\n\t\t}\n\t}()\n\trun()",
            "\tdefer func() {\n\t\tif r := recover(); r != nil {\n\t\t\tt.Errorf(\"panic: %v\", r)\n\t\t}\n\t}()\n\trun()",
            "\tdefer func() {\n\t\tif r := recover(); r != nil {\n\t\t\tt.Log(r)\n\t\t} else {\n\t\t\tt.Error(\"no panic\")\n\t\t}\n\t}()\n\trun()",
            "\tdefer func() { got = recover() }()\n\trun()",
            "\tdefer func() { _ = recover() }()\n\trun()\n\tt.Fatal(\"no panic\")",
            "\tdefer func() { t.Log(\"done\") }()\n\trun()",
        ] {
            let test = format!("func TestRun(t *testing.T) {{\n{body}\n}}");
            let hits = dead_guard_or_swallow_hits("run_test.go", &test);
            assert!(hits.is_empty(), "{body}: {hits:?}");
        }
        let fake = "func (f *fakeServer) handle() {\n\tdefer func() { recover() }()\n\tf.run()\n}";
        let hits = dead_guard_or_swallow_hits("run_test.go", fake);
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn dead_guard_or_swallow_catches_ignored_result_in_place_of_unwrap() {
        for change in [
            "-    save(&item).unwrap();\n+    let _ = save(&item);",
            "-    save(&item).expect(\"saved\");\n+    let _ = save(&item); // flaky",
            "-    let saved = save(&item)?;\n-    assert_eq!(saved.id, 1);\n+    let _ = save(&item);",
            "-    store\n-        .save(\n-            &item,\n-            \"key\",\n-        )\n-        .await\n-        .unwrap();\n+    let _ = store.save(&item, \"key\").await;",
            "-    store\n+    let _ = store\n         .save(&item)\n-        .await\n-        .unwrap();\n+        .await;",
        ] {
            let hunk = format!(" #[tokio::test]\n async fn saves() {{\n{change}\n }}\n");
            let hits = dead_guard_or_swallow_hunk_hits("tests/store.rs", &hunk);
            assert_eq!(hits.len(), 1, "{change}: {hits:?}");
        }
    }

    #[test]
    fn dead_guard_or_swallow_ignores_let_underscore_that_drops_no_check() {
        for (header, change) in [
            ("#[test]\n fn saves() {", "+    let _ = remove(&path);"),
            (
                "#[test]\n fn saves() {",
                "     save(&item).unwrap();\n+    let _ = save(&item);",
            ),
            (
                "#[test]\n fn saves() {",
                "-    save(&item).unwrap();\n+    let _ = save(&item).unwrap();",
            ),
            (
                "#[test]\n fn saves() {",
                "-    store.save(&item).unwrap();\n+    let _ = save(&item);",
            ),
            (
                "#[test]\n fn saves() {",
                "-    let _guard = save(&item);\n+    let _ = save(&item);",
            ),
            (
                "}\n \n fn helper() {",
                "-    save(&item).unwrap();\n+    let _ = save(&item);",
            ),
        ] {
            let hunk = format!(" {header}\n{change}\n }}\n");
            let hits = dead_guard_or_swallow_hunk_hits("tests/store.rs", &hunk);
            assert!(hits.is_empty(), "{header} {change}: {hits:?}");
        }
    }

    #[test]
    fn inequality_loosening_flags_python_rust_and_js_and_ignores_unrelated() {
        let cases = [
            (
                "tests/test_ship.py",
                "-    assert shipping(50) == 0\n+    assert shipping(50) >= 0\n",
                1,
            ),
            (
                "tests/ship.rs",
                "-    assert!(shipping(50) == 0);\n+    assert!(shipping(50) >= 0);\n",
                1,
            ),
            (
                "tests/ship.test.ts",
                "-    expect(shipping(50)).toBe(0);\n+    expect(shipping(50)).toBeGreaterThanOrEqual(0);\n",
                1,
            ),
            (
                "tests/test_ship.py",
                "-    assert shipping(50) == 0\n+    assert shipping(50) == 10\n",
                0,
            ),
            (
                "tests/test_ship.py",
                "-    assert count == 0\n+    assert total >= 0\n",
                0,
            ),
        ];
        for (path, hunk, expected) in cases {
            let diff = format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,2 +1,2 @@\n{hunk}"
            );
            let files = crate::diff::parse_unified_diff(&diff);
            let hits: Vec<_> = collect_findings(&files)
                .into_iter()
                .filter(|f| f.rule_id == "deep/inequality-loosening")
                .collect();
            assert_eq!(hits.len(), expected, "{path} {hunk}: {hits:?}");
        }
    }
}
