use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{Case, CaseKind, Cases};
use crate::analyzer::fluent::{FluentChain, FluentChecks};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct CsItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct CsAssert {
    callee: String,
    line: usize,
    evidence: String,
    norm: String,
}

const DUMMY_METHOD: &str = "__tw_dummy__";

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
        .context("failed to load C# tree-sitter grammar")?;
    Ok(parser)
}

pub fn is_csharp_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    is_test_path(path) || filename.ends_with("tests.cs") || filename.ends_with("test.cs")
}

fn attr_simple_name(raw: &str) -> &str {
    let head = raw.trim().split('(').next().unwrap_or(raw.trim()).trim();
    let short = head.rsplit('.').next().unwrap_or(head);
    short.strip_suffix("Attribute").unwrap_or(short)
}

fn is_test_attr(name: &str) -> bool {
    matches!(
        attr_simple_name(name),
        "Fact" | "Theory" | "Test" | "TestCase" | "TestMethod" | "DataTestMethod"
    )
}

fn case_kind(attr: &str) -> Option<CaseKind> {
    match attr_simple_name(attr) {
        "TestCase" | "InlineData" | "DataRow" => Some(CaseKind::Case),
        "Fact" | "Test" | "TestMethod" => Some(CaseKind::PlainTest),
        name if name.ends_with("Data") || name.ends_with("Source") => Some(CaseKind::Source),
        _ => None,
    }
}

fn is_skip_attr(raw: &str) -> bool {
    let simple = attr_simple_name(raw);
    if simple == "Ignore" {
        return true;
    }
    if matches!(
        simple,
        "Fact" | "Theory" | "Test" | "TestCase" | "TestMethod"
    ) {
        let compact = raw.replace(' ', "");
        return compact.contains("Skip=") || compact.contains("Skip:=");
    }
    false
}

fn extract_skip_arg(raw: &str) -> String {
    let Some((_, rest)) = raw.split_once('(') else {
        return String::new();
    };
    let rest = rest
        .rsplit_once(')')
        .map(|(inner, _)| inner)
        .unwrap_or(rest);
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&rest[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&rest[start..]);
    for part in parts {
        let p = part.trim();
        let compact = p.replace(' ', "");
        if compact.starts_with("Skip=") || compact.starts_with("Skip:=") {
            return compact;
        }
    }
    String::new()
}

fn is_skip_call(callee: &str) -> bool {
    matches!(callee, "Assert.Ignore") || callee.ends_with(".Assert.Ignore")
}

fn is_assertion_call(callee: &str) -> bool {
    matches!(
        callee,
        "Assert.Equal"
            | "Assert.NotEqual"
            | "Assert.StrictEqual"
            | "Assert.Same"
            | "Assert.NotSame"
            | "Assert.True"
            | "Assert.False"
            | "Assert.Null"
            | "Assert.NotNull"
            | "Assert.Empty"
            | "Assert.NotEmpty"
            | "Assert.Contains"
            | "Assert.DoesNotContain"
            | "Assert.Throws"
            | "Assert.ThrowsAsync"
            | "Assert.AreEqual"
            | "Assert.AreNotEqual"
            | "Assert.IsTrue"
            | "Assert.IsFalse"
            | "Assert.IsNull"
            | "Assert.IsNotNull"
            | "Assert.That"
            | "Assert.Fail"
            | "CollectionAssert.AreEqual"
    )
}

/// FluentAssertions checks that `csharp/assertion-weakened` compares.
const FLUENT_CHECKS: FluentChecks = FluentChecks {
    is_exact: |name| {
        matches!(
            name,
            "Be" | "Equal" | "BeEquivalentTo" | "BeSameAs" | "HaveValue" | "Contain"
        )
    },
    is_weak: |name| {
        matches!(
            name,
            "NotBeNull" | "NotBeEmpty" | "NotBeNullOrEmpty" | "BeOfType" | "BeAssignableTo"
        )
    },
};

/// Read `x.Should().A().And.B(y)` from its last call. `None` for any other call, and for a call
/// that a longer chain goes on from.
fn fluent_chain(node: Node<'_>, src: &[u8], line: Option<usize>) -> Option<FluentChain> {
    let goes_on = node.parent().is_some_and(|p| {
        p.kind() == "member_access_expression" && p.child_by_field_name("expression") == Some(node)
    });
    if goes_on {
        return None;
    }
    let text = |n: Node<'_>| n.utf8_text(src).map(normalize_ws).ok();
    let mut calls = Vec::new();
    let mut cur = node;
    loop {
        // `args` stays empty for a property such as `.And` or `.Which`.
        let mut args = String::new();
        if cur.kind() == "invocation_expression" {
            args = text(cur.child_by_field_name("arguments")?)?;
            cur = cur.child_by_field_name("function")?;
        }
        if cur.kind() != "member_access_expression" {
            return None;
        }
        let name = text(cur.child_by_field_name("name")?)?;
        cur = cur.child_by_field_name("expression")?;
        if name == "Should" && !args.is_empty() {
            let subject = text(cur)?;
            let start = format!("{subject}.Should{args}");
            calls.reverse();
            return Some(FLUENT_CHECKS.chain(subject, start, calls, line));
        }
        if name != "And" {
            let bare = name.split('<').next().unwrap_or(&name).to_string();
            calls.push((bare, format!(".{name}{args}")));
        }
    }
}

fn method_attributes<'a>(node: Node<'a>, src: &'a [u8]) -> Vec<(Node<'a>, String)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "attribute_list" {
            let mut acursor = child.walk();
            for achild in child.children(&mut acursor) {
                if achild.kind() == "attribute" {
                    if let Ok(text) = achild.utf8_text(src) {
                        out.push((achild, normalize_ws(text)));
                    }
                }
            }
        }
    }
    out
}

fn is_literal_expr(s: &str) -> bool {
    let t = s.trim();
    matches!(t, "true" | "false" | "null" | "\"\"" | "''")
        || (t.starts_with('"') && t.ends_with('"'))
        || (t.starts_with("@\"") && t.ends_with('"'))
        || (t.starts_with('\'') && t.ends_with('\''))
        || t.trim_end_matches(['L', 'l', 'M', 'm', 'F', 'f', 'D', 'd'])
            .parse::<f64>()
            .is_ok()
}

/// Extract `(expected, actual)` arguments from `Assert.Equal(expected, actual)` / `Assert.AreEqual(...)`.
fn cs_assert_expected_actual(node_norm: &str) -> Option<(&str, &str)> {
    let (_, rest) = node_norm.split_once('(')?;
    let rest = rest.strip_suffix(')')?;
    let mut depth = 0usize;
    let mut commas = Vec::new();
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => commas.push(idx),
            _ => {}
        }
    }
    if commas.is_empty() {
        return None;
    }
    let expected = rest[..commas[0]].trim();
    let actual_end = commas.get(1).copied().unwrap_or(rest.len());
    let actual = rest[commas[0] + 1..actual_end].trim();
    Some((expected, actual))
}

#[derive(Default)]
struct CsSideItems {
    tests: Vec<CsItem>,
    skips: Vec<CsItem>,
    asserts: Vec<CsAssert>,
    chains: Vec<FluentChain>,
    cases: Cases,
}

fn extract_side_items(
    parser: &mut Parser,
    raw_snippet: &str,
    line_map: &[(usize, bool)],
    out: &mut CsSideItems,
) {
    if raw_snippet.trim().is_empty() {
        return;
    }

    let has_member = raw_snippet.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with('[')
            || t.starts_with("public ")
            || t.starts_with("private ")
            || t.starts_with("internal ")
            || t.starts_with("static ")
            || t.starts_with("void ")
            || t.starts_with("async ")
            || t.starts_with("class ")
            || t.starts_with("namespace ")
    });
    // A hunk may end between the attributes of a method: give them one to stand on.
    let ends_with_attr = raw_snippet
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .is_some_and(|l| l.trim_start().starts_with('['));
    let padded = format!("{raw_snippet}\nvoid {DUMMY_METHOD}() {{}}\n");
    let raw_snippet = if ends_with_attr {
        padded.as_str()
    } else {
        raw_snippet
    };
    let (snippet, row_offset) = if has_member {
        let has_type = raw_snippet
            .lines()
            .any(|l| l.trim_start().contains("class "));
        if has_type {
            (format!("{raw_snippet}\n"), 0usize)
        } else {
            (format!("class _Tw {{\n{raw_snippet}\n}}\n"), 1usize)
        }
    } else {
        (
            format!("class _Tw {{\nvoid __tw__() {{\n{raw_snippet}\n}}\n}}\n"),
            2usize,
        )
    };

    let Some(tree) = parser.parse(&snippet, None) else {
        return;
    };

    let src = snippet.as_bytes();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let start_row = node.start_position().row;
        let end_row = node.end_position().row;
        match node.kind() {
            "string_literal"
            | "verbatim_string_literal"
            | "raw_string_literal"
            | "character_literal"
            | "comment" => continue,
            "method_declaration" => {
                let attrs = method_attributes(node, src);
                let method = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(src).ok())
                    .unwrap_or_default();
                out.cases.methods.insert(method.to_string());
                for (attr_node, text) in &attrs {
                    let line = touches_changed(
                        attr_node.start_position().row,
                        attr_node.end_position().row,
                        line_map,
                        row_offset,
                    );
                    if let (Some(kind), Some(line)) = (case_kind(text), line) {
                        out.cases.changed.push(Case {
                            kind,
                            method: method.to_string(),
                            text: text.clone(),
                            line,
                        });
                    }
                }
                let has_test =
                    method != DUMMY_METHOD && attrs.iter().any(|(_, text)| is_test_attr(text));
                if has_test {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        if let Ok(name) = name_node.utf8_text(src) {
                            let attr_touches = attrs.iter().any(|(attr_node, text)| {
                                is_test_attr(text)
                                    && case_kind(text) != Some(CaseKind::Case)
                                    && touches_changed(
                                        attr_node.start_position().row,
                                        attr_node.end_position().row,
                                        line_map,
                                        row_offset,
                                    )
                                    .is_some()
                            });
                            let name_line = touches_changed(
                                name_node.start_position().row,
                                name_node.end_position().row,
                                line_map,
                                row_offset,
                            );
                            if let Some(line_no) = name_line.or_else(|| {
                                if attr_touches {
                                    attrs
                                        .iter()
                                        .filter(|(_, text)| {
                                            is_test_attr(text)
                                                && case_kind(text) != Some(CaseKind::Case)
                                        })
                                        .find_map(|(attr_node, _)| {
                                            touches_changed(
                                                attr_node.start_position().row,
                                                attr_node.end_position().row,
                                                line_map,
                                                row_offset,
                                            )
                                        })
                                } else {
                                    None
                                }
                            }) {
                                out.tests.push(CsItem {
                                    line: line_no,
                                    evidence: format!("[Test] void {name}(...)"),
                                    key: name.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "attribute" => {
                if let Ok(text) = node.utf8_text(src) {
                    let norm = normalize_ws(text);
                    if is_skip_attr(&norm) {
                        if let Some(line_no) =
                            touches_changed(start_row, end_row, line_map, row_offset)
                        {
                            let skip_key =
                                format!("{}::{}", attr_simple_name(&norm), extract_skip_arg(&norm));
                            out.skips.push(CsItem {
                                line: line_no,
                                evidence: format!("[{norm}]"),
                                key: skip_key,
                            });
                        }
                        continue;
                    }
                }
            }
            "invocation_expression" => {
                let changed_line = touches_changed(start_row, end_row, line_map, row_offset);
                out.chains.extend(fluent_chain(node, src, changed_line));
                if let Some(func) = node.child_by_field_name("function") {
                    if let Ok(callee) = func.utf8_text(src) {
                        let callee = normalize_ws(callee).replace(' ', "");
                        if is_skip_call(&callee) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(&callee);
                                let norm = normalize_ws(text);
                                out.skips.push(CsItem {
                                    line: line_no,
                                    evidence: norm.clone(),
                                    key: callee,
                                });
                                continue;
                            }
                        } else if is_assertion_call(&callee) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(&callee);
                                let norm = normalize_ws(text);
                                out.asserts.push(CsAssert {
                                    callee,
                                    line: line_no,
                                    evidence: norm.clone(),
                                    norm,
                                });
                                continue;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let mut parser = new_parser()?;
    let path = file.path().to_string();
    let in_test_file = is_csharp_test_file(&path);

    let mut findings = Vec::new();
    let mut rem = CsSideItems::default();
    let mut add = CsSideItems::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        extract_side_items(&mut parser, &old_src, &old_map, &mut rem);
        extract_side_items(&mut parser, &new_src, &new_map, &mut add);
    }

    let (del_tests, add_tests_left) = cancel_unchanged(rem.tests, add.tests, |i| i.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|item| {
            let key = item.key.clone();
            let finding = Finding {
                rule_id: "csharp/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::CSharp,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted C# test method `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    for (case, count) in rem.cases.lost(add.cases) {
        findings.push(Finding {
            rule_id: "csharp/deleted-test".to_string(),
            severity: Severity::Error,
            language: Language::CSharp,
            file: path.clone(),
            line: case.line,
            message: format!("C# test method `{}` lost {count} of its cases", case.method),
            evidence: format!("[{}]", case.text),
        });
    }

    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |i| i.key.clone());
    for item in new_skips {
        findings.push(Finding {
            rule_id: "csharp/added-skip".to_string(),
            severity: Severity::Error,
            language: Language::CSharp,
            file: path.clone(),
            line: item.line,
            message: format!("Added C# test skip `{}`", item.evidence),
            evidence: item.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem.asserts, add.asserts, |a| a.norm.clone());
    let mut added_equal_parts: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            if matches!(
                a.callee.as_str(),
                "Assert.Equal"
                    | "Assert.NotEqual"
                    | "Assert.StrictEqual"
                    | "Assert.AreEqual"
                    | "Assert.AreNotEqual"
            ) {
                let (exp, act) = cs_assert_expected_actual(&a.norm)?;
                if is_self_comparison(exp, act) {
                    return None;
                }
                Some((a.callee.clone(), exp.to_string(), act.to_string()))
            } else {
                None
            }
        })
        .collect();
    let out_added_asserts = add_a_left.iter().map(|a| a.norm.clone()).collect();
    let mut out_removed_asserts = Vec::new();

    if in_test_file {
        let added_equals: Vec<String> = added_equal_parts
            .iter()
            .map(|(_, _, actual)| actual.clone())
            .collect();
        findings.extend(FLUENT_CHECKS.weakened(
            rem.chains,
            add.chains,
            &added_equals,
            "csharp/assertion-weakened",
            Language::CSharp,
            &path,
        ));
        for rem in rem_a_left {
            if matches!(
                rem.callee.as_str(),
                "Assert.Equal"
                    | "Assert.NotEqual"
                    | "Assert.StrictEqual"
                    | "Assert.AreEqual"
                    | "Assert.AreNotEqual"
            ) {
                if let Some((exp, act)) = cs_assert_expected_actual(&rem.norm) {
                    if let Some(pos) = added_equal_parts.iter().position(|(c, a_exp, a_act)| {
                        c == &rem.callee
                            && (a_act == act || (!is_literal_expr(exp) && a_exp == exp))
                    }) {
                        added_equal_parts.swap_remove(pos);
                        continue;
                    }
                }
            }
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "csharp/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::CSharp,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("C# test assertion `{}` was removed", rem.callee),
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
    use crate::analyzer::findings_of_hunk;
    use crate::diff::parse_unified_diff;

    const PATH: &str = "tests/CalcTests.cs";

    #[test]
    fn a_method_that_stays_with_fewer_cases_is_flagged() {
        for attr in ["InlineData", "TestCase", "DataRow"] {
            let hunk = format!(
                "     [{attr}(1, 2)]\n-    [{attr}(3, 4)]\n-    [{attr}(5, 6)]\n     public void Adds(int a, int b) {{\n"
            );
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error csharp/deleted-test [{attr}(3, 4)]")]
            );
        }
        // The method itself may stand below the hunk.
        let hunk = "\
     [Theory]
-    [InlineData(1)]
     [InlineData(2)]
     [InlineData(3)]
     [InlineData(4)]
";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error csharp/deleted-test [InlineData(1)]"]
        );
        let diff = format!(
            "diff --git a/{PATH} b/{PATH}\n--- a/{PATH}\n+++ b/{PATH}\n@@ -9,5 +9,4 @@\n{hunk}"
        );
        let findings = super::analyze(&parse_unified_diff(&diff)[0])
            .unwrap()
            .findings;
        assert_eq!(findings[0].message, "C# test method lost 1 of its cases");
    }

    #[test]
    fn edited_and_moved_cases_are_clean() {
        for hunk in [
            "-    [InlineData(1)]\n+    [InlineData(9)]\n     public void Adds(int a) {\n",
            "-    [TestCase(1)]\n-    [TestCase(2)]\n+    [TestCaseSource(nameof(Sums))]\n     public void Adds(int a) {\n",
            "-    [Theory]\n-    [InlineData(1)]\n-    public void Adds(int a) {\n+    [Fact]\n+    public void Adds() {\n",
            "+    [InlineData(1)]\n     public void Adds(int a) {\n",
        ] {
            assert_eq!(findings_of_hunk(PATH, hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn a_deleted_theory_is_reported_once() {
        let hunk = "\
-    [Theory]
-    [InlineData(1)]
-    [InlineData(2)]
-    public void Adds(int a) {
-    }
     public void Helper() {
";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error csharp/deleted-test [Test] void Adds(...)"]
        );
    }
}
