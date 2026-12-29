use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{list_rows, CaseKind, CaseRows, Cases, UNSEEN};
use crate::analyzer::fluent::{FluentChain, FluentChecks};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct JavaItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct JavaAssert {
    callee: String,
    short_name: String,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_java::LANGUAGE.into())
        .context("failed to load Java tree-sitter grammar")?;
    Ok(parser)
}

pub fn is_java_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    is_test_path(path)
        || lower.contains("/src/test/")
        || filename.ends_with("test.java")
        || filename.ends_with("tests.java")
        || filename.ends_with("it.java")
        || filename.ends_with("testcase.java")
}

fn annotation_simple_name(raw: &str) -> &str {
    let no_at = raw.trim().strip_prefix('@').unwrap_or(raw.trim());
    let head = no_at.split('(').next().unwrap_or(no_at).trim();
    head.rsplit('.').next().unwrap_or(head)
}

fn is_test_annotation(name: &str) -> bool {
    matches!(
        annotation_simple_name(name),
        "Test" | "ParameterizedTest" | "RepeatedTest" | "TestFactory" | "TestTemplate"
    )
}

fn extract_annotation_arg(raw: &str) -> String {
    let Some((_, rest)) = raw.split_once('(') else {
        return String::new();
    };
    let rest = rest
        .rsplit_once(')')
        .map(|(inner, _)| inner)
        .unwrap_or(rest);
    normalize_ws(rest)
}

fn enclosing_method_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cur = node.parent();
    while let Some(n) = cur {
        if n.kind() == "method_declaration" {
            if let Some(name_node) = n.child_by_field_name("name") {
                if let Ok(name) = name_node.utf8_text(src) {
                    return Some(name.to_string());
                }
            }
            return None;
        }
        cur = n.parent();
    }
    None
}

/// `@DisabledOnOs`, `@EnabledIfSystemProperty` and the other conditions of JUnit 5.
fn is_conditional_skip_annotation(name: &str) -> bool {
    let simple = annotation_simple_name(name);
    simple
        .strip_prefix("Disabled")
        .or_else(|| simple.strip_prefix("Enabled"))
        .is_some_and(|rest| {
            ["On", "If", "For", "In"]
                .iter()
                .any(|p| rest.starts_with(p))
        })
}

fn is_skip_annotation(name: &str) -> bool {
    matches!(annotation_simple_name(name), "Disabled" | "Ignore")
        || is_conditional_skip_annotation(name)
}

/// Kind of a data annotation, and its cases.
fn annotation_cases(node: Node<'_>, norm: &str, src: &[u8]) -> Option<(CaseKind, CaseRows)> {
    let (first, last) = (node.start_position().row, node.end_position().row);
    let whole = |kind| Some((kind, vec![(first, last, norm.to_string())]));
    match annotation_simple_name(norm) {
        "Test" => whole(CaseKind::PlainTest),
        "NullSource" | "EmptySource" => whole(CaseKind::Case),
        "NullAndEmptySource" => Some((
            CaseKind::Case,
            ["@NullSource", "@EmptySource"]
                .map(|text| (first, last, text.to_string()))
                .to_vec(),
        )),
        "ValueSource" | "CsvSource" if !norm.contains("textBlock") => {
            let args = node.child_by_field_name("arguments")?;
            let mut cursor = args.walk();
            let list = args.named_children(&mut cursor).find_map(|arg| {
                let key = arg.child_by_field_name("key");
                if key.is_some_and(|k| k.utf8_text(src) == Ok("nullValues")) {
                    return None;
                }
                let value = arg.child_by_field_name("value").unwrap_or(arg);
                (value.kind() == "element_value_array_initializer").then_some(value)
            });
            let Some(list) = list else {
                return whole(CaseKind::Case);
            };
            Some((CaseKind::Case, list_rows(list, src)))
        }
        name if name.ends_with("Source") => whole(CaseKind::Source),
        _ => None,
    }
}

fn is_assertion_call(callee: &str) -> bool {
    let short = callee.rsplit('.').next().unwrap_or(callee);
    let prefix_ok = !callee.contains('.')
        || callee.ends_with(&format!("Assert.{short}"))
        || callee.ends_with(&format!("Assertions.{short}"))
        || callee.ends_with(&format!("MatcherAssert.{short}"));
    prefix_ok
        && matches!(
            short,
            "assertEquals"
                | "assertNotEquals"
                | "assertSame"
                | "assertNotSame"
                | "assertArrayEquals"
                | "assertIterableEquals"
                | "assertLinesMatch"
                | "assertThrows"
                | "assertDoesNotThrow"
                | "assertTrue"
                | "assertFalse"
                | "assertNull"
                | "assertNotNull"
                | "assertThat"
                | "fail"
        )
}

/// AssertJ and Truth checks that `java/assertion-weakened` compares.
const FLUENT_CHECKS: FluentChecks = FluentChecks {
    is_exact: |name| {
        matches!(
            name,
            "isEqualTo"
                | "isEqualByComparingTo"
                | "isSameAs"
                | "hasValue"
                | "contains"
                | "containsExactly"
        )
    },
    is_weak: |name| {
        matches!(
            name,
            "isNotNull" | "isPresent" | "isNotEmpty" | "isInstanceOf"
        )
    },
};

/// AssertJ calls that only word the failure message.
fn is_fluent_description(name: &str) -> bool {
    matches!(
        name,
        "as" | "describedAs" | "withFailMessage" | "overridingErrorMessage"
    )
}

/// Read `assertThat(x).a().b(y)` from its last call, without its descriptions. `None` for any
/// other call, and for a call that a longer chain goes on from.
fn fluent_chain(node: Node<'_>, src: &[u8], line: Option<usize>) -> Option<FluentChain> {
    let goes_on = node.parent().is_some_and(|p| {
        p.kind() == "method_invocation" && p.child_by_field_name("object") == Some(node)
    });
    if goes_on {
        return None;
    }
    let text = |n: Node<'_>| n.utf8_text(src).map(normalize_ws).ok();
    let mut calls = Vec::new();
    let mut cur = node;
    loop {
        let name = text(cur.child_by_field_name("name")?)?;
        let args = text(cur.child_by_field_name("arguments")?)?;
        if name == "assertThat" {
            let subject = args
                .strip_prefix('(')?
                .strip_suffix(')')?
                .trim()
                .to_string();
            calls.reverse();
            return Some(FLUENT_CHECKS.chain(subject, text(cur)?, calls, line));
        }
        if !is_fluent_description(&name) {
            calls.push((name.clone(), format!(".{name}{args}")));
        }
        cur = cur.child_by_field_name("object")?;
        if cur.kind() != "method_invocation" {
            return None;
        }
    }
}

fn node_annotations<'a>(node: Node<'a>, src: &'a [u8]) -> Vec<(Node<'a>, String)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mcursor = child.walk();
            for mchild in child.children(&mut mcursor) {
                if matches!(mchild.kind(), "marker_annotation" | "annotation") {
                    if let Ok(text) = mchild.utf8_text(src) {
                        out.push((mchild, normalize_ws(text)));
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
        || (t.starts_with('\'') && t.ends_with('\''))
        || t.trim_end_matches(['L', 'l', 'F', 'f', 'D', 'd'])
            .parse::<f64>()
            .is_ok()
}

/// Extract `(expected, actual)` arguments from `assertEquals(expected, actual[, ...])`.
fn java_assert_expected_actual(node_norm: &str) -> Option<(&str, &str)> {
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
struct JavaSideItems {
    tests: Vec<JavaItem>,
    skips: Vec<JavaItem>,
    asserts: Vec<JavaAssert>,
    chains: Vec<FluentChain>,
    cases: Cases,
}

fn extract_side_items(
    parser: &mut Parser,
    raw_snippet: &str,
    line_map: &[(usize, bool)],
    out: &mut JavaSideItems,
) {
    if raw_snippet.trim().is_empty() {
        return;
    }

    let has_member = raw_snippet.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with('@')
            || t.starts_with("public ")
            || t.starts_with("private ")
            || t.starts_with("protected ")
            || t.starts_with("static ")
            || t.starts_with("void ")
            || t.starts_with("class ")
    });
    // A hunk may end between the annotations of a method: give them one to stand on.
    let ends_with_annotation = raw_snippet
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .is_some_and(|l| l.trim_start().starts_with('@'));
    let padded = format!("{raw_snippet}\nvoid {UNSEEN}() {{}}\n");
    let raw_snippet = if ends_with_annotation {
        padded.as_str()
    } else {
        raw_snippet
    };
    let (snippet, row_offset) = if has_member {
        let has_class = raw_snippet
            .lines()
            .any(|l| l.trim_start().contains("class "));
        if has_class {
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
            "string_literal" | "text_block" | "character_literal" | "line_comment"
            | "block_comment" => continue,
            "method_declaration" => {
                let anns = node_annotations(node, src);
                let method = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(src).ok())
                    .unwrap_or_default();
                out.cases.methods.insert(method.to_string());
                for (ann_node, ann_text) in &anns {
                    if let Some(cases) = annotation_cases(*ann_node, ann_text, src) {
                        out.cases.add(method, cases, line_map, row_offset);
                    }
                }
                let has_test =
                    method != UNSEEN && anns.iter().any(|(_, text)| is_test_annotation(text));
                if has_test {
                    if let Some(name_node) = node.child_by_field_name("name") {
                        if let Ok(name) = name_node.utf8_text(src) {
                            let test_ann_touches = anns.iter().any(|(ann_node, text)| {
                                is_test_annotation(text)
                                    && touches_changed(
                                        ann_node.start_position().row,
                                        ann_node.end_position().row,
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
                                if test_ann_touches {
                                    anns.iter()
                                        .find(|(_, text)| is_test_annotation(text))
                                        .and_then(|(ann_node, _)| {
                                            touches_changed(
                                                ann_node.start_position().row,
                                                ann_node.end_position().row,
                                                line_map,
                                                row_offset,
                                            )
                                        })
                                } else {
                                    None
                                }
                            }) {
                                out.tests.push(JavaItem {
                                    line: line_no,
                                    evidence: format!("@Test void {name}(...)"),
                                    key: name.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "marker_annotation" | "annotation" => {
                if let Ok(text) = node.utf8_text(src) {
                    let norm = normalize_ws(text);
                    if is_skip_annotation(&norm) {
                        if let Some(line_no) =
                            touches_changed(start_row, end_row, line_map, row_offset)
                        {
                            let simple = annotation_simple_name(&norm);
                            let key = if let Some(method_name) = enclosing_method_name(node, src) {
                                format!("{simple}@{method_name}")
                            } else {
                                format!("{simple}::{}", extract_annotation_arg(&norm))
                            };
                            out.skips.push(JavaItem {
                                line: line_no,
                                evidence: norm.clone(),
                                key,
                            });
                        }
                        continue;
                    }
                }
            }
            "method_invocation" => {
                let changed_line = touches_changed(start_row, end_row, line_map, row_offset);
                out.chains.extend(fluent_chain(node, src, changed_line));
                let name_node = node.child_by_field_name("name");
                let obj_node = node.child_by_field_name("object");
                if let Some(name_node) = name_node {
                    if let Ok(method) = name_node.utf8_text(src) {
                        let callee = if let Some(obj) = obj_node {
                            if let Ok(obj_text) = obj.utf8_text(src) {
                                format!("{}.{}", normalize_ws(obj_text).replace(' ', ""), method)
                            } else {
                                method.to_string()
                            }
                        } else {
                            method.to_string()
                        };
                        if is_assertion_call(&callee) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(&callee);
                                let norm = normalize_ws(text);
                                out.asserts.push(JavaAssert {
                                    callee,
                                    short_name: method.to_string(),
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
    let in_test_file = is_java_test_file(&path);

    let mut findings = Vec::new();
    let mut rem = JavaSideItems::default();
    let mut add = JavaSideItems::default();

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
                rule_id: "java/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Java,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted Java test method `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    findings.extend(rem.cases.lost_findings(
        add.cases,
        "java/deleted-test",
        Language::Java,
        &path,
        "Java test method",
    ));

    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |i| i.key.clone());
    for item in new_skips {
        let severity = if is_conditional_skip_annotation(&item.evidence) {
            Severity::Warning
        } else {
            Severity::Error
        };
        findings.push(Finding {
            rule_id: "java/added-skip".to_string(),
            severity,
            language: Language::Java,
            file: path.clone(),
            line: item.line,
            message: format!("Added Java test skip `{}`", item.evidence),
            evidence: item.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem.asserts, add.asserts, |a| a.norm.clone());
    let mut added_equal_parts: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            if matches!(a.short_name.as_str(), "assertEquals" | "assertNotEquals") {
                let (exp, act) = java_assert_expected_actual(&a.norm)?;
                if is_self_comparison(exp, act) {
                    return None;
                }
                Some((a.short_name.clone(), exp.to_string(), act.to_string()))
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
            "java/assertion-weakened",
            Language::Java,
            &path,
        ));
        for rem in rem_a_left {
            if matches!(rem.short_name.as_str(), "assertEquals" | "assertNotEquals") {
                if let Some((exp, act)) = java_assert_expected_actual(&rem.norm) {
                    if let Some(pos) = added_equal_parts.iter().position(|(s, a_exp, a_act)| {
                        s == &rem.short_name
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
                    rule_id: "java/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Java,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("Java test assertion `{}` was removed", rem.callee),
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

    const PATH: &str = "src/test/java/com/example/CalcTest.java";

    #[test]
    fn conditions_are_warnings_and_disabled_is_an_error() {
        for (annotation, severity) in [
            ("@DisabledOnOs(OS.WINDOWS)", "Warning"),
            (
                "@EnabledIfSystemProperty(named = \"ci\", matches = \"true\")",
                "Warning",
            ),
            ("@EnabledForJreRange(min = JRE.JAVA_21)", "Warning"),
            ("@Disabled", "Error"),
        ] {
            let hunk = format!("+    {annotation}\n     @Test\n     void adds() {{\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("{severity} java/added-skip {annotation}")]
            );
        }
        let hunk = "\
-    @DisabledOnOs(OS.WINDOWS)
+    @DisabledOnOs({OS.WINDOWS, OS.MAC})
     @Test
     void adds() {
";
        assert_eq!(findings_of_hunk(PATH, hunk), [""; 0]);
    }

    #[test]
    fn a_method_that_stays_with_fewer_cases_is_flagged() {
        for (old, new, lost) in [
            (
                "@ValueSource(ints = {1, 2, 3})",
                "@ValueSource(ints = {1, 3})",
                "2",
            ),
            (
                "@CsvSource(value = {\"a,1\", \"b,2\"}, nullValues = {\"NA\"})",
                "@CsvSource(value = {\"a,1\"}, nullValues = {\"NA\"})",
                "\"b,2\"",
            ),
            ("@NullAndEmptySource", "@NullSource", "@EmptySource"),
        ] {
            let hunk = format!(
                "     @ParameterizedTest\n-    {old}\n+    {new}\n     void parses(String s) {{\n"
            );
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error java/deleted-test {lost}")]
            );
        }
        let hunk = "     @ParameterizedTest\n-    @EmptySource\n     @ValueSource(strings = {\"a\"})\n     void parses(String s) {\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error java/deleted-test @EmptySource"]
        );
    }

    #[test]
    fn edited_and_moved_cases_are_clean() {
        for (old, new) in [
            ("@ValueSource(ints = {1, 2})", "@ValueSource(ints = {1, 3})"),
            ("@ValueSource(ints = {1, 2})", "@MethodSource(\"numbers\")"),
            ("@NullAndEmptySource", "@EmptySource\n+    @NullSource"),
        ] {
            let hunk = format!(
                "     @ParameterizedTest\n-    {old}\n+    {new}\n     void parses(String s) {{\n"
            );
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }
}
