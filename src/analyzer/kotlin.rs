use std::collections::HashSet;

use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{case_row, closed, list_rows, unmatched, CaseRows, Cases, UNSEEN};
use crate::analyzer::fluent::{is_description, FluentChain, FluentChecks, ASSERT_THAT};
use crate::analyzer::java::{
    annotation_cases, annotation_simple_name, is_conditional_skip_annotation, is_skip_annotation,
    is_test_annotation,
};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct KotlinItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct KotlinAssert {
    callee: String,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
        .context("failed to load Kotlin tree-sitter grammar")?;
    Ok(parser)
}

pub fn is_kotlin_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    is_test_path(path)
        || lower.contains("/src/test/")
        || filename.ends_with("it.kt")
        || filename.ends_with("test.kts")
}

fn is_assertion_call(callee: &str) -> bool {
    let short = callee.rsplit('.').next().unwrap_or(callee);
    let prefix_ok = !callee.contains('.')
        || callee.ends_with(&format!("Assert.{short}"))
        || callee.ends_with(&format!("Assertions.{short}"))
        || callee.ends_with(&format!("assertk.{short}"));
    prefix_ok
        && matches!(
            short,
            "assertEquals"
                | "assertNotEquals"
                | "assertSame"
                | "assertNotSame"
                | "assertContentEquals"
                | "assertContains"
                | "assertThrows"
                | "assertDoesNotThrow"
                | "assertFails"
                | "assertFailsWith"
                | "assertTrue"
                | "assertFalse"
                | "assertNull"
                | "assertNotNull"
                | "assertThat"
                | "fail"
        )
}

fn node_text<'a>(node: Node<'a>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn annotations<'a>(node: Node<'a>, src: &[u8]) -> Vec<(String, Node<'a>)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mcur = child.walk();
            for ann in child.children(&mut mcur) {
                if ann.kind() == "annotation" {
                    out.push((normalize_ws(node_text(ann, src)), ann));
                }
            }
        }
    }
    out
}

/// Name of the function or class that `annotation` stands on.
fn annotated_name<'a>(annotation: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    let name = annotation.parent()?.parent()?.child_by_field_name("name")?;
    name.utf8_text(src).ok()
}

fn last_named_child(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    let last = node.named_children(&mut cursor).last();
    last
}

/// The argument `name = value` of a call, and the text of its value.
fn named_arg<'a>(args: Node<'a>, name: &str, src: &[u8]) -> Option<(Node<'a>, String)> {
    let mut cursor = args.walk();
    let found = args.named_children(&mut cursor).find(|arg| {
        arg.child(1).is_some_and(|c| c.kind() == "=")
            && arg.child(0).is_some_and(|c| node_text(c, src) == name)
    })?;
    let value = last_named_child(found)?;
    Some((found, normalize_ws(node_text(value, src))))
}

/// The cases of `@ValueSource(ints = [1, 2])`, `@ValueSource(ints = intArrayOf(1, 2))` or
/// `@CsvSource("a,1", "b,2")`.
fn written_cases(annotation: Node<'_>, src: &[u8]) -> Option<CaseRows> {
    let call = annotation.named_child(0)?;
    let args = call
        .named_child(1)
        .filter(|n| n.kind() == "value_arguments")?;
    let is_csv = annotation_simple_name(node_text(annotation, src)) == "CsvSource";
    let mut rows = CaseRows::new();
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        let is_named = arg.child(1).is_some_and(|c| c.kind() == "=");
        let is_option = is_csv && is_named && !node_text(arg, src).starts_with("value");
        let Some(value) = last_named_child(arg) else {
            continue;
        };
        if arg.kind() != "value_argument" || is_option {
            continue;
        }
        let is_array_call = value.kind() == "call_expression"
            && call_callee(value, src).is_some_and(|callee| callee.ends_with("rrayOf"));
        if value.kind() == "collection_literal" {
            rows.extend(list_rows(value, src));
        } else if let Some(items) = value.named_child(1).filter(|_| is_array_call) {
            rows.extend(list_rows(items, src));
        } else {
            rows.push(case_row(value, src));
        }
    }
    Some(rows)
}

fn call_callee(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    let first = node.children(&mut cursor).next()?;
    let raw = node_text(first, src).trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// Read `assertThat(x).a().b(y)` from its last call, without its descriptions. `None` for any
/// other call, and for a call that a longer chain goes on from.
fn fluent_chain(node: Node<'_>, src: &[u8], line: Option<usize>) -> Option<FluentChain> {
    if node.parent()?.kind() == "navigation_expression" {
        return None;
    }
    let mut calls = Vec::new();
    let mut cur = node;
    while cur.kind() == "call_expression" {
        let callee = cur.named_child(0)?;
        let args = normalize_ws(std::str::from_utf8(&src[callee.end_byte()..cur.end_byte()]).ok()?);
        let is_chained = callee.kind() == "navigation_expression";
        let name = last_named_child(callee)
            .filter(|_| is_chained)
            .unwrap_or(callee);
        let name = node_text(name, src).trim_matches('`');
        if name == "assertThat" {
            let subject = args.strip_prefix('(')?.strip_suffix(')')?.trim();
            calls.reverse();
            let start = normalize_ws(node_text(cur, src));
            return Some(ASSERT_THAT.chain(subject.to_string(), start, calls, line));
        }
        if !is_description(name) {
            calls.push((name.to_string(), format!(".{name}{args}")));
        }
        cur = callee.named_child(0).filter(|_| is_chained)?;
    }
    None
}

/// `verify(exactly = 1) { f() }` of MockK asks for a number of calls, `verify { f() }` for any.
const MOCKK_VERIFY: FluentChecks = FluentChecks {
    is_exact: |name| name == "exactly",
    is_weak: |name| name == "any",
};

fn mockk_verify(node: Node<'_>, src: &[u8], line: Option<usize>) -> Option<FluentChain> {
    let block = node
        .named_child(1)
        .filter(|n| n.kind() == "annotated_lambda")?;
    let head = node.named_child(0)?;
    let (name, args) = if head.kind() == "call_expression" {
        (head.named_child(0)?, head.named_child(1))
    } else {
        (head, None)
    };
    let name = node_text(name, src);
    if !matches!(name, "verify" | "coVerify") {
        return None;
    }
    let count = |key| args.and_then(|args| named_arg(args, key, src));
    let check = match count("exactly") {
        // No call at all: a check of its own, not a stricter `verify { }`.
        Some((_, times)) if times == "0" => return None,
        Some(_) => "exactly",
        None if count("atLeast").is_some() && count("atMost").is_some() => return None,
        None => "any",
    };
    let subject = normalize_ws(node_text(block, src));
    Some(FluentChain {
        root: format!("{name} {subject}"),
        subject,
        checks: vec![check.to_string()],
        norm: normalize_ws(node_text(node, src)),
        line,
    })
}

/// `test("adds") { }`, `"adds" { }` or a container such as `context("sums") { }` of Kotest.
struct KotestBlock<'a> {
    title: String,
    title_row: usize,
    is_test: bool,
    /// What disables it: the `x` or `!` before its name, or `enabled = false`.
    off: Option<Node<'a>>,
}

fn kotest_block<'a>(node: Node<'a>, src: &[u8]) -> Option<KotestBlock<'a>> {
    node.named_child(1)
        .filter(|n| n.kind() == "annotated_lambda")?;
    let mut head = node.named_child(0)?;
    let mut off = None;
    let config = head
        .named_child(0)
        .filter(|n| head.kind() == "call_expression" && n.kind() == "navigation_expression");
    if let Some(config) = config {
        if !node_text(config, src).ends_with("config") {
            return None;
        }
        off = named_arg(head.named_child(1)?, "enabled", src)
            .filter(|(_, value)| value == "false")
            .map(|(arg, _)| arg);
        head = config.named_child(0)?;
    }
    let (name, title) = if head.kind() == "call_expression" {
        let name = node_text(head.named_child(0)?, src).trim_matches('`');
        (name, head.named_child(1)?.named_child(0)?)
    } else {
        ("", head)
    };
    let text = normalize_ws(node_text(title, src));
    if !text.starts_with('"') {
        return None;
    }
    let base = name.strip_prefix('x').unwrap_or(name);
    let is_x = base != name;
    let is_test = match base.to_ascii_lowercase().as_str() {
        "" if !is_x => true,
        "test" | "it" | "should" | "then" | "scenario" => true,
        // `expect("a") { }` is also an assertion of kotlin.test.
        "expect" => is_x,
        "context" | "describe" | "given" | "when" | "and" | "feature" => false,
        _ => return None,
    };
    let text = text.trim_matches('"');
    if is_x || text.starts_with('!') {
        off = Some(title);
    }
    Some(KotestBlock {
        title: text.trim_start_matches('!').to_string(),
        title_row: title.end_position().row,
        is_test,
        off,
    })
}

/// `raw` with the brackets that its hunk cuts off, so that a function shown in part is still read
/// as one: as statements, as the end of a class and as members of a class. The rows stay the same.
fn completed(raw: &str) -> [String; 3] {
    let (closing, opening) = unmatched(raw, "//");
    // An annotation at the end needs a function to stand on.
    let is_annotation = |head: &str| {
        let name = head.trim_start().strip_prefix('@');
        name.is_some_and(|name| !name.contains(char::is_whitespace))
    };
    let cut = opening.iter().position(|&(at, _)| {
        let line = raw[..at].rsplit('\n').next();
        line.is_some_and(is_annotation)
    });
    let ends_with_annotation = raw
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .is_some_and(|l| l.trim_start().starts_with('@'));
    let (outer, inner) = opening.split_at(cut.unwrap_or(opening.len()));
    let function = format!("fun {UNSEEN}() {{");
    let mut tail = closed(inner);
    if cut.is_some() || ends_with_annotation {
        tail.push_str(&format!("\n{function}}}\n"));
    }
    tail.push_str(&closed(outer));
    let tail = tail.replace('}', "\n}");

    let closers: String = closing.iter().rev().map(|(_, bracket)| *bracket).collect();
    let head = |closers: &str, blocks: &[&str]| -> String {
        let opened = closers
            .chars()
            .enumerate()
            .map(|(at, bracket)| match bracket {
                '}' => blocks.get(at).copied().unwrap_or("run {"),
                _ => "f(",
            });
        opened.collect()
    };
    let class = ["class C {", function.as_str()];
    [
        head(&closers, &[]) + raw + &tail,
        head(&closers, &class) + raw + &tail,
        head(&format!("}}{closers}"), &class) + raw + &tail + "\n}",
    ]
}

#[derive(Default)]
struct KotlinSide {
    tests: Vec<KotlinItem>,
    /// Tests of which only the test annotation changed, and functions shown without one. Git may
    /// take the `@Test` of a deleted test for the one of the next, which stays a test.
    annotated: Vec<KotlinItem>,
    plain: HashSet<String>,
    skips: Vec<KotlinItem>,
    asserts: Vec<KotlinAssert>,
    chains: Vec<FluentChain>,
    verifies: Vec<FluentChain>,
    cases: Cases,
}

impl KotlinSide {
    fn read(
        &mut self,
        parser: &mut Parser,
        raw: &str,
        line_map: &[(usize, bool)],
        in_test_file: bool,
    ) {
        let mut read = None;
        for src in completed(raw) {
            let Some(tree) = parser.parse(&src, None) else {
                continue;
            };
            let root = tree.root_node();
            // Among statements, `@Test @DisabledOnOs(OS.MAC)` can be read as `@Test @DisabledOnOs` on
            // the expression `(OS.MAC)`, and the function after it as one without annotations.
            let is_sound = !root.has_error() && !root.to_sexp().contains("(annotated_expression");
            if is_sound || read.is_none() {
                read = Some((src, tree));
            }
            if is_sound {
                break;
            }
        }
        if let Some((src, tree)) = read {
            self.walk(tree.root_node(), src.as_bytes(), line_map, in_test_file);
        }
    }

    fn walk(&mut self, node: Node<'_>, src: &[u8], line_map: &[(usize, bool)], in_test_file: bool) {
        let changed = |first: Node<'_>, last_row: usize| {
            touches_changed(first.start_position().row, last_row, line_map, 0)
        };
        match node.kind() {
            "function_declaration" => self.add_function(node, src, line_map),
            "annotation" => {
                let raw = normalize_ws(node_text(node, src));
                if is_skip_annotation(&raw) {
                    if let Some(line) = changed(node, node.end_position().row) {
                        let key = match annotated_name(node, src) {
                            Some(name) => format!("{}@{name}", annotation_simple_name(&raw)),
                            None => raw.clone(),
                        };
                        self.skips.push(KotlinItem {
                            line,
                            evidence: raw,
                            key,
                        });
                    }
                }
            }
            "call_expression" if in_test_file => {
                let line = changed(node, node.end_position().row);
                self.chains.extend(fluent_chain(node, src, line));
                self.verifies.extend(mockk_verify(node, src, line));
                if let Some(block) = kotest_block(node, src) {
                    let item = |line| KotlinItem {
                        line,
                        evidence: first_line(node_text(node, src)),
                        key: block.title.clone(),
                    };
                    if block.is_test {
                        self.tests.extend(changed(node, block.title_row).map(item));
                    }
                    let off = block.off;
                    let off_line = off.and_then(|off| changed(off, off.end_position().row));
                    self.skips.extend(off_line.map(item));
                }
                if let (Some(line), Some(callee)) = (line, call_callee(node, src)) {
                    if is_assertion_call(&callee) {
                        let raw = node_text(node, src);
                        self.asserts.push(KotlinAssert {
                            callee,
                            line,
                            evidence: first_line(raw),
                            norm: normalize_ws(raw),
                        });
                    }
                }
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk(child, src, line_map, in_test_file);
        }
    }

    fn add_function(&mut self, node: Node<'_>, src: &[u8], line_map: &[(usize, bool)]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = node_text(name_node, src);
        let anns = annotations(node, src);
        self.cases.methods.insert(name.to_string());
        for (_, ann) in &anns {
            let row = case_row(*ann, src);
            if let Some(cases) = annotation_cases(row, || written_cases(*ann, src)) {
                self.cases.add(name, cases, line_map, 0);
            }
        }
        if name == UNSEEN {
            return;
        }
        let Some((raw, ann)) = anns.iter().find(|(raw, _)| is_test_annotation(raw)) else {
            self.plain.insert(name.to_string());
            return;
        };
        let changed = |node: Node<'_>| {
            let (first, last) = (node.start_position().row, node.end_position().row);
            touches_changed(first, last, line_map, 0)
        };
        let item = |line| KotlinItem {
            line,
            evidence: format!("{raw} fun {name}(...)"),
            key: name.to_string(),
        };
        match changed(name_node) {
            Some(line) => self.tests.push(item(line)),
            None => self.annotated.extend(changed(*ann).map(item)),
        }
    }
}

fn binary_assert_parts(norm: &str) -> Option<(&str, &str)> {
    let open = norm.find('(')?;
    let close = norm.rfind(')')?;
    if close <= open {
        return None;
    }
    let inner = &norm[open + 1..close];
    let mut depth = 0usize;
    let mut parts = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(inner[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(inner[start..].trim());
    if parts.len() >= 2 {
        Some((parts[0], parts[1]))
    } else {
        None
    }
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let mut parser = new_parser()?;
    let path = file.path().to_string();
    let in_test_file = is_kotlin_test_file(&path);

    let mut rem = KotlinSide::default();
    let mut add = KotlinSide::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        rem.read(&mut parser, &old_src, &old_map, in_test_file);
        add.read(&mut parser, &new_src, &new_map, in_test_file);
    }

    let mut findings = Vec::new();

    rem.annotated.retain(|t| add.plain.contains(&t.key));
    add.annotated.retain(|t| rem.plain.contains(&t.key));
    rem.tests.append(&mut rem.annotated);
    add.tests.append(&mut add.annotated);
    let (del_tests, add_tests_left) = cancel_unchanged(rem.tests, add.tests, |t| t.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|t| {
            let key = t.key.clone();
            let finding = Finding {
                rule_id: "kotlin/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Kotlin,
                file: path.clone(),
                line: t.line,
                message: format!("Deleted Kotlin test function `{}`", t.key),
                evidence: t.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|t| t.key).collect();

    findings.extend(rem.cases.lost_findings(
        add.cases,
        "kotlin/deleted-test",
        Language::Kotlin,
        &path,
        "Kotlin test function",
    ));

    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |s| s.key.clone());
    for s in new_skips {
        let severity = if is_conditional_skip_annotation(&s.evidence) {
            Severity::Warning
        } else {
            Severity::Error
        };
        findings.push(Finding {
            rule_id: "kotlin/added-skip".to_string(),
            severity,
            language: Language::Kotlin,
            file: path.clone(),
            line: s.line,
            message: format!("Added Kotlin test skip `{}`", s.evidence),
            evidence: s.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem.asserts, add.asserts, |a| a.norm.clone());
    let mut added_eq_sides: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            let short = a.callee.rsplit('.').next().unwrap_or(&a.callee);
            if short == "assertEquals" {
                let (exp, act) = binary_assert_parts(&a.norm)?;
                if is_self_comparison(exp, act) {
                    return None;
                }
                Some((short.to_string(), exp.to_string(), act.to_string()))
            } else {
                None
            }
        })
        .collect();
    let out_added_asserts = add_a_left.iter().map(|a| a.norm.clone()).collect();
    let mut out_removed_asserts = Vec::new();

    if in_test_file {
        let added_equals: Vec<String> = added_eq_sides
            .iter()
            .map(|(_, _, actual)| actual.clone())
            .collect();
        for (checks, removed, added) in [
            (ASSERT_THAT, rem.chains, add.chains),
            (MOCKK_VERIFY, rem.verifies, add.verifies),
        ] {
            findings.extend(checks.weakened(
                removed,
                added,
                &added_equals,
                "kotlin/assertion-weakened",
                Language::Kotlin,
                &path,
            ));
        }
        for rem in rem_a_left {
            let short = rem.callee.rsplit('.').next().unwrap_or(&rem.callee);
            if short == "assertEquals" {
                if let Some((exp, act)) = binary_assert_parts(&rem.norm) {
                    if let Some(pos) = added_eq_sides
                        .iter()
                        .position(|(m, ae, aa)| m == short && (aa == act || ae == exp))
                    {
                        added_eq_sides.swap_remove(pos);
                        continue;
                    }
                }
            }
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "kotlin/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Kotlin,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("Kotlin test assertion `{}` was removed", rem.callee),
                    evidence: rem.evidence,
                },
            ));
        }
    }

    Ok(FileAnalysis {
        findings,
        removed_tests: out_removed_tests,
        added_tests: out_added_tests,
        removed_asserts: out_removed_asserts,
        added_asserts: out_added_asserts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::{analyze_files, findings_of_hunk};
    use crate::diff::parse_unified_diff;

    const PATH: &str = "src/test/kotlin/CalcTest.kt";

    #[test]
    fn a_function_that_stays_with_fewer_cases_is_flagged() {
        for (old, new, lost) in [
            (
                "@ValueSource(ints = [1, 2, 3])",
                "@ValueSource(ints = [1, 3])",
                "2",
            ),
            (
                "@ValueSource(ints = intArrayOf(1, 2))",
                "@ValueSource(ints = intArrayOf(1))",
                "2",
            ),
            (
                "@CsvSource(\"a,1\", \"b,2\")",
                "@CsvSource(\"a,1\")",
                "\"b,2\"",
            ),
            (
                "@CsvSource(value = [\"a,1\", \"b,2\"], nullValues = [\"NA\"])",
                "@CsvSource(value = [\"a,1\"], nullValues = [\"NA\"])",
                "\"b,2\"",
            ),
            ("@NullAndEmptySource", "@NullSource", "@EmptySource"),
        ] {
            let hunk = format!(
                "     @ParameterizedTest\n-    {old}\n+    {new}\n     fun parses(s: String) {{\n"
            );
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error kotlin/deleted-test {lost}")]
            );
        }
        // The hunk ends inside the list.
        let hunk = "     @ParameterizedTest\n     @CsvSource(\n-        \"a,1\",\n         \"b,2\",\n         \"c,3\",\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error kotlin/deleted-test \"a,1\""]
        );
    }

    #[test]
    fn edited_and_moved_cases_are_clean() {
        for (old, new) in [
            ("@ValueSource(ints = [1, 2])", "@ValueSource(ints = [1, 3])"),
            ("@ValueSource(ints = [1, 2])", "@MethodSource(\"numbers\")"),
            ("@CsvSource(\"a,1\", \"b,2\")", "@CsvSource(*ROWS)"),
            (
                "@CsvSource(\"a,1\", nullValues = [\"NA\"])",
                "@CsvSource(\"a,1\")",
            ),
            ("@NullAndEmptySource", "@EmptySource\n+    @NullSource"),
        ] {
            let hunk = format!(
                "     @ParameterizedTest\n-    {old}\n+    {new}\n     fun parses(s: String) {{\n"
            );
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn a_weakened_assertion_is_flagged() {
        for (old, new) in [
            (
                "assertThat(user.name).isEqualTo(\"x\")",
                "assertThat(user.name).isNotNull()",
            ),
            (
                "Truth.assertThat(user).isSameInstanceAs(admin)",
                "Truth.assertThat(user).isNotNull()",
            ),
            (
                "assertThat(names).containsExactly(\"a\", \"b\")",
                "assertThat(names).isNotEmpty()",
            ),
            (
                "verify(exactly = 1) { repo.save(any()) }",
                "verify { repo.save(any()) }",
            ),
            (
                "coVerify(exactly = 2) { repo.save(any()) }",
                "coVerify(atLeast = 1) { repo.save(any()) }",
            ),
        ] {
            let hunk = format!("     fun names() {{\n-        {old}\n+        {new}\n     }}\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error kotlin/assertion-weakened - {old}  + {new}")]
            );
        }
        let hunk = "         assertThat(user.name)\n-            .`as`(\"name\")\n-            .isEqualTo(\"x\")\n+            .isNotNull()\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error kotlin/assertion-weakened - assertThat(user.name).isEqualTo(\"x\")  + assertThat(user.name).isNotNull()"]
        );
    }

    #[test]
    fn a_reworded_assertion_is_clean() {
        for (old, new) in [
            (
                "assertThat(sum).isEqualTo(3)",
                "assertThat(sum).isEqualTo(4)",
            ),
            (
                "assertThat(sum).isEqualTo(3)",
                "assertThat(sum).isNotNull()\n+        assertEquals(3, sum)",
            ),
            ("verify(exactly = 1) { f() }", "verify(exactly = 2) { f() }"),
            ("verify(exactly = 0) { f() }", "verify { f() }"),
            (
                "verify(exactly = 1) { f() }",
                "verify(atLeast = 1, atMost = 1) { f() }",
            ),
        ] {
            let hunk = format!("     fun sums() {{\n-        {old}\n+        {new}\n     }}\n");
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn a_deleted_kotest_test_is_flagged() {
        for head in [
            "test(\"adds\")",
            "it(\"adds\")",
            "should(\"adds\")",
            "Then(\"adds\")",
            "scenario(\"adds\")",
            "\"adds\"",
            "test(\"adds\").config(timeout = 2.seconds)",
        ] {
            // The hunk starts inside one test and ends inside the next.
            let hunk = format!(
                "         sub() shouldBe 0\n     }}\n\n-    {head} {{\n-        add() shouldBe 2\n-    }}\n-\n     test(\"next\") {{\n"
            );
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error kotlin/deleted-test {head} {{")]
            );
        }
    }

    #[test]
    fn a_disabled_kotest_test_is_a_skip_and_no_deleted_test() {
        for (old, new) in [
            ("test(\"adds\")", "xtest(\"adds\")"),
            ("it(\"adds\")", "xit(\"adds\")"),
            ("expect(\"adds\")", "xexpect(\"adds\")"),
            ("context(\"adds\")", "xcontext(\"adds\")"),
            ("describe(\"adds\")", "xdescribe(\"adds\")"),
            ("test(\"adds\")", "test(\"!adds\")"),
            ("\"adds\"", "\"!adds\""),
            ("\"adds\"", "\"adds\".config(enabled = false)"),
            ("test(\"adds\")", "test(\"adds\").config(enabled = false)"),
        ] {
            let hunk =
                format!("-    {old} {{\n+    {new} {{\n         add() shouldBe 2\n     }}\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error kotlin/added-skip {new} {{")]
            );
        }
        for (old, new) in [
            ("xtest(\"adds\")", "test(\"adds\")"),
            ("xtest(\"adds\")", "test(\"!adds\")"),
            ("test(\"adds\")", "test(\"adds\").config(enabled = true)"),
            ("run(\"adds\")", "x(\"adds\")"),
        ] {
            let hunk =
                format!("-    {old} {{\n+    {new} {{\n         add() shouldBe 2\n     }}\n");
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn conditions_are_warnings_and_disabled_is_an_error() {
        for (annotation, severity) in [
            ("@DisabledOnOs(OS.WINDOWS)", "Warning"),
            ("@EnabledIf(\"isLinux\")", "Warning"),
            ("@Disabled(\"flaky\")", "Error"),
        ] {
            let hunk = format!("+    {annotation}\n     @Test\n     fun adds() {{\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("{severity} kotlin/added-skip {annotation}")]
            );
        }
        let hunk = "-    @DisabledOnOs(OS.WINDOWS)\n+    @DisabledOnOs(OS.WINDOWS, OS.MAC)\n     @Test\n     fun adds() {\n";
        assert_eq!(findings_of_hunk(PATH, hunk), [""; 0]);
    }

    #[test]
    fn only_the_deleted_test_of_two_neighbours_is_flagged() {
        // Git takes the first `@Test` for the one of `subs`.
        let hunk = "     @Test\n-    fun adds() {\n-        run()\n-    }\n-\n-    @Test\n     fun subs() {\n         run()\n     }\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error kotlin/deleted-test @Test fun adds(...)"]
        );
        let hunk = "-    @Test\n     fun adds() {\n         run()\n     }\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error kotlin/deleted-test @Test fun adds(...)"]
        );
        let hunk = "     @Test\n     fun adds() {\n-        prepare()\n         run()\n     }\n";
        assert_eq!(findings_of_hunk(PATH, hunk), [""; 0]);
    }

    #[test]
    fn a_test_with_a_condition_is_found_wherever_its_hunk_starts_and_ends() {
        let test = "-    @Test\n-    @DisabledOnOs(OS.WINDOWS)\n-    fun adds() {\n-        run()\n-    }\n";
        for before in ["", "         run()\n     }\n\n", "         }\n     }\n\n"] {
            for after in ["", " }\n", "\n     @Test\n     fun subs() {\n"] {
                let hunk = format!("{before}{test}{after}");
                assert_eq!(
                    findings_of_hunk(PATH, &hunk),
                    ["Error kotlin/deleted-test @Test fun adds(...)"],
                    "{hunk}"
                );
            }
        }
    }

    #[test]
    fn a_test_that_moves_to_another_file_is_clean() {
        let moved = |to: &str, name: &str| {
            let diff = format!(
                "\
diff --git a/{PATH} b/{PATH}
--- a/{PATH}
+++ b/{PATH}
@@ -3,8 +3,2 @@ class CalcTest {{
-    @Test
-    @DisabledOnOs(OS.WINDOWS)
-    fun adds() {{
-        assertEquals(2, add())
-    }}
-
     @Test
     fun subs() {{
diff --git a/{to} b/{to}
new file mode 100644
--- /dev/null
+++ b/{to}
@@ -0,0 +1,7 @@
+class SumTest {{
+    @Test
+    @DisabledOnOs(OS.WINDOWS)
+    fun {name}() {{
+        assertEquals(2, add())
+    }}
+}}
"
            );
            let findings = analyze_files(&parse_unified_diff(&diff)).unwrap();
            let rules = findings.into_iter().map(|f| f.rule_id);
            rules
                .filter(|id| id != "kotlin/added-skip")
                .collect::<Vec<_>>()
        };
        for to in [
            "src/test/kotlin/SumTest.kt",
            "src/commonTest/kotlin/SumTest.kt",
        ] {
            assert_eq!(moved(to, "adds"), [""; 0], "{to}");
            assert_eq!(moved(to, "other"), ["kotlin/deleted-test"], "{to}");
        }
        assert_eq!(
            moved("src/main/kotlin/Sum.kt", "adds"),
            ["kotlin/deleted-test", "kotlin/assertion-weakened"]
        );
    }

    #[test]
    fn catches_deleted_skip_and_removed_assertion_in_kotlin_tests() {
        let diff = "\
diff --git a/src/test/kotlin/AuthTest.kt b/src/test/kotlin/AuthTest.kt
index 1111111..2222222 100644
--- a/src/test/kotlin/AuthTest.kt
+++ b/src/test/kotlin/AuthTest.kt
@@ -1,14 +1,11 @@
 class AuthTest {
+    @Ignore(\"flaky\")
     @Test
     fun rejectsBadToken() {
-        assertEquals(false, validate(\"bad\"))
     }
-    @Test
-    fun deletedCase() {
-        assertTrue(check())
-    }
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert_eq!(
            res.findings
                .iter()
                .filter(|f| f.rule_id == "kotlin/added-skip")
                .count(),
            1,
            "expected 1 skip: {:?}",
            res.findings
        );
        assert_eq!(
            res.removed_tests.len(),
            1,
            "expected 1 deleted test: {:?}",
            res.removed_tests
        );
        assert_eq!(res.removed_tests[0].0, "deletedCase");
        assert!(
            res.removed_asserts
                .iter()
                .any(|(_, f)| f.rule_id == "kotlin/assertion-weakened"),
            "expected weakened assertion: {:?}",
            res.removed_asserts
        );
    }

    #[test]
    fn ignores_comments_strings_and_expected_value_updates() {
        let diff = "\
diff --git a/src/test/kotlin/MathTest.kt b/src/test/kotlin/MathTest.kt
index 1111111..2222222 100644
--- a/src/test/kotlin/MathTest.kt
+++ b/src/test/kotlin/MathTest.kt
@@ -1,6 +1,8 @@
 class MathTest {
     @Test
     fun adds() {
-        assertEquals(5, add(2, 2))
+        assertEquals(4, add(2, 2))
+        // @Ignore(\"not active\")
+        val msg = \"@Disabled assertEquals(1, 2)\"
     }
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got: {:?}", res.findings);
        assert!(res.removed_tests.is_empty(), "got: {:?}", res.removed_tests);
        assert!(
            res.removed_asserts.is_empty(),
            "got: {:?}",
            res.removed_asserts
        );
    }
}
