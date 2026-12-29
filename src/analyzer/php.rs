use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{case_row, CaseKind, Cases, UNSEEN};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct PhpItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct PhpSkip {
    severity: Severity,
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct PhpAssert {
    callee: String,
    short_name: String,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_php::LANGUAGE_PHP.into())
        .context("failed to load PHP tree-sitter grammar")?;
    Ok(parser)
}

pub fn is_php_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    is_test_path(path) || filename.ends_with("test.php") || filename.ends_with("tests.php")
}

fn is_skip_method(name: &str) -> bool {
    matches!(name, "markTestSkipped" | "markTestIncomplete")
}

/// Severity of a skip that a Pest test ends with (`->skip()`, `->only()`), given its arguments.
fn pest_skip_severity(method: &str, args: &str) -> Option<Severity> {
    match method {
        "only" | "todo" => Some(Severity::Error),
        "skip" if args.is_empty() || args.starts_with(['\'', '"']) || args == "true" => {
            Some(Severity::Error)
        }
        "skip" if args == "false" => None,
        "skip" | "skipLocally" => Some(Severity::Warning),
        _ if method.starts_with("skipOn") || method.starts_with("onlyOn") => {
            Some(Severity::Warning)
        }
        _ => None,
    }
}

/// Text between the parentheses of a call.
fn call_args(node: Node<'_>, src: &[u8]) -> String {
    node.child_by_field_name("arguments")
        .and_then(|a| a.utf8_text(src).ok())
        .map(|t| normalize_ws(t.trim_start_matches('(').trim_end_matches(')')))
        .unwrap_or_default()
}

/// Arguments of the `it(...)`, `test(...)` or `describe(...)` that a chain of calls starts with.
fn pest_test_args(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cur = node;
    while cur.kind() == "member_call_expression" {
        cur = cur.child_by_field_name("object")?;
    }
    if cur.kind() != "function_call_expression" {
        return None;
    }
    let name = cur.child_by_field_name("function")?.utf8_text(src).ok()?;
    matches!(name, "it" | "test" | "describe" | "arch").then(|| call_args(cur, src))
}

/// Skip on a line such as `})->skip('reason');`, whose test starts above the hunk. A numeric or
/// variable argument is left out: `$items->filter(function () { ... })->skip(5)` skips no test.
fn pest_tail_skip(line: &str) -> Option<(String, Severity)> {
    let chain = line.trim().strip_prefix("})->")?;
    chain.split("->").find_map(|call| {
        let (method, args) = call.split_once('(')?;
        let args = args.trim_end_matches(';').trim_end_matches(')');
        let is_ambiguous = match method {
            "skip" => args.starts_with(|c: char| c == '$' || c.is_ascii_digit()),
            "only" => !args.is_empty(),
            _ => false,
        };
        if is_ambiguous {
            return None;
        }
        Some((method.to_string(), pest_skip_severity(method, args)?))
    })
}

fn is_assertion_method(name: &str) -> bool {
    name.starts_with("assert") && name.len() > "assert".len() || name == "fail"
}

fn is_literal_expr(s: &str) -> bool {
    let t = s.trim();
    matches!(t, "true" | "false" | "null" | "TRUE" | "FALSE" | "NULL")
        || (t.starts_with('"') && t.ends_with('"'))
        || (t.starts_with('\'') && t.ends_with('\''))
        || t.parse::<f64>().is_ok()
}

fn php_assert_expected_actual(norm: &str) -> Option<(&str, &str)> {
    let (_, rest) = norm.split_once('(')?;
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

fn method_has_test_attr(node: Node<'_>, src: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "attribute_list" {
            if let Ok(text) = child.utf8_text(src) {
                if text.contains("Test") {
                    return true;
                }
            }
        }
    }
    false
}

/// Kind of a PHPUnit attribute that gives a test its data.
fn data_attribute_kind(attribute: Node<'_>, src: &[u8]) -> Option<CaseKind> {
    let name = attribute.named_child(0)?.utf8_text(src).ok()?;
    match name.rsplit('\\').next()? {
        "TestWith" | "TestWithJson" => Some(CaseKind::Case),
        "DataProvider" | "DataProviderExternal" => Some(CaseKind::Source),
        _ => None,
    }
}

/// Changed cases of a method: its `#[TestWith(...)]` attributes.
fn add_method_cases(
    method: Node<'_>,
    name: &str,
    src: &[u8],
    line_map: &[(usize, bool)],
    row_offset: usize,
    cases: &mut Cases,
) {
    let mut add = |kind, node| {
        let rows = (kind, vec![case_row(node, src)]);
        cases.add(name, rows, line_map, row_offset);
    };
    let parameters = method.child_by_field_name("parameters");
    if let Some(none) = parameters.filter(|list| list.named_child_count() == 0) {
        add(CaseKind::PlainTest, none);
    }
    let mut cursor = method.walk();
    for list in method.children_by_field_name("attributes", &mut cursor) {
        let mut cursor = list.walk();
        for group in list.named_children(&mut cursor) {
            let mut cursor = group.walk();
            for attribute in group.named_children(&mut cursor) {
                if let Some(kind) = data_attribute_kind(attribute, src) {
                    add(kind, attribute);
                }
            }
        }
    }
}

fn extract_side_items(
    parser: &mut Parser,
    raw_snippet: &str,
    line_map: &[(usize, bool)],
    tests: &mut Vec<PhpItem>,
    skips: &mut Vec<PhpSkip>,
    asserts: &mut Vec<PhpAssert>,
    cases: &mut Cases,
) {
    if raw_snippet.trim().is_empty() {
        return;
    }
    // A hunk may end between the attributes of a method: give them one to stand on.
    let ends_with_attribute = raw_snippet
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .is_some_and(|l| l.trim_start().starts_with("#["));
    let padded = format!("{raw_snippet}\nfunction {UNSEEN}() {{}}\n");
    let raw_snippet = if ends_with_attribute {
        padded.as_str()
    } else {
        raw_snippet
    };
    let has_class = raw_snippet
        .lines()
        .any(|l| l.trim_start().contains("class "));
    let has_fn = raw_snippet.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("public ")
            || t.starts_with("private ")
            || t.starts_with("protected ")
            || t.starts_with("function ")
            || t.starts_with("#[")
    });
    let (snippet, row_offset) = if has_class {
        (format!("<?php\n{raw_snippet}\n"), 1usize)
    } else if has_fn {
        (format!("<?php\nclass _Tw {{\n{raw_snippet}\n}}\n"), 2usize)
    } else {
        (
            format!("<?php\nclass _Tw {{\nfunction __tw__() {{\n{raw_snippet}\n}}\n}}\n"),
            3usize,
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
            "comment" | "string" | "encapsed_string" | "heredoc" | "nowdoc" => continue,
            "method_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(name) = name_node.utf8_text(src) {
                        add_method_cases(node, name, src, line_map, row_offset, cases);
                        if name.starts_with("test") || method_has_test_attr(node, src) {
                            if let Some(line_no) = touches_changed(
                                name_node.start_position().row,
                                name_node.end_position().row,
                                line_map,
                                row_offset,
                            ) {
                                tests.push(PhpItem {
                                    line: line_no,
                                    evidence: format!("function {name}()"),
                                    key: name.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "attribute" => {
                // `#[RequiresPhp('>= 9')]` and its siblings skip a test on some machines.
                let text = node.utf8_text(src).unwrap_or("");
                let name = text.split('(').next().unwrap_or(text);
                let name = name.trim().rsplit('\\').next().unwrap_or(name);
                let line = touches_changed(start_row, end_row, line_map, row_offset);
                if let (true, Some(line_no)) = (name.starts_with("Requires"), line) {
                    let owner = node
                        .parent()
                        .and_then(|group| group.parent())
                        .and_then(|list| list.parent())
                        .and_then(|item| item.child_by_field_name("name"))
                        .and_then(|n| n.utf8_text(src).ok())
                        .unwrap_or("");
                    skips.push(PhpSkip {
                        severity: Severity::Warning,
                        line: line_no,
                        evidence: format!("#[{}]", normalize_ws(text)),
                        key: format!("{name}@{owner}"),
                    });
                }
                continue;
            }
            "member_call_expression" | "scoped_call_expression" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(method) = name_node.utf8_text(src) {
                        let pest_severity = pest_skip_severity(method, &call_args(node, src));
                        let pest_test = pest_severity.and_then(|_| pest_test_args(node, src));
                        if let (Some(severity), Some(test)) = (pest_severity, pest_test) {
                            if let Some(line_no) = touches_changed(
                                name_node.start_position().row,
                                end_row,
                                line_map,
                                row_offset,
                            ) {
                                let args = node.child_by_field_name("arguments");
                                let args = args.and_then(|a| a.utf8_text(src).ok());
                                skips.push(PhpSkip {
                                    severity,
                                    line: line_no,
                                    evidence: format!(
                                        "->{method}{}",
                                        normalize_ws(args.unwrap_or("()"))
                                    ),
                                    key: format!("{method}@{test}"),
                                });
                            }
                        } else if is_skip_method(method) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(method);
                                let norm = normalize_ws(text);
                                skips.push(PhpSkip {
                                    severity: Severity::Error,
                                    line: line_no,
                                    evidence: norm.clone(),
                                    key: method.to_string(),
                                });
                                continue;
                            }
                        } else if is_assertion_method(method) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(method);
                                let norm = normalize_ws(text);
                                asserts.push(PhpAssert {
                                    callee: method.to_string(),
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

    for (line, &(line_no, changed)) in raw_snippet.lines().zip(line_map) {
        if !changed || skips.iter().any(|s| s.line == line_no) {
            continue;
        }
        if let Some((method, severity)) = pest_tail_skip(line) {
            skips.push(PhpSkip {
                severity,
                line: line_no,
                evidence: line.trim().to_string(),
                key: format!("{method}@"),
            });
        }
    }
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let mut parser = new_parser()?;
    let path = file.path().to_string();
    let in_test_file = is_php_test_file(&path);

    let mut findings = Vec::new();
    let mut rem_tests = Vec::new();
    let mut add_tests = Vec::new();
    let mut rem_skips = Vec::new();
    let mut add_skips = Vec::new();
    let mut rem_asserts = Vec::new();
    let mut add_asserts = Vec::new();
    let mut rem_cases = Cases::default();
    let mut add_cases = Cases::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);
        extract_side_items(
            &mut parser,
            &old_src,
            &old_map,
            &mut rem_tests,
            &mut rem_skips,
            &mut rem_asserts,
            &mut rem_cases,
        );
        extract_side_items(
            &mut parser,
            &new_src,
            &new_map,
            &mut add_tests,
            &mut add_skips,
            &mut add_asserts,
            &mut add_cases,
        );
    }

    let (del_tests, add_tests_left) = cancel_unchanged(rem_tests, add_tests, |i| i.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|item| {
            let key = item.key.clone();
            let finding = Finding {
                rule_id: "php/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Php,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted PHP test method `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    findings.extend(rem_cases.lost_findings(
        add_cases,
        "php/deleted-test",
        Language::Php,
        &path,
        "PHP test method",
    ));

    let (_, new_skips) = cancel_unchanged(rem_skips, add_skips, |i| i.key.clone());
    for item in new_skips {
        findings.push(Finding {
            rule_id: "php/added-skip".to_string(),
            severity: item.severity,
            language: Language::Php,
            file: path.clone(),
            line: item.line,
            message: format!("Added PHP test skip `{}`", item.evidence),
            evidence: item.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem_asserts, add_asserts, |a| a.norm.clone());
    let mut added_equal_parts: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            if matches!(
                a.short_name.as_str(),
                "assertEquals" | "assertSame" | "assertNotEquals" | "assertNotSame"
            ) {
                let (exp, act) = php_assert_expected_actual(&a.norm)?;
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
        for rem in rem_a_left {
            if matches!(
                rem.short_name.as_str(),
                "assertEquals" | "assertSame" | "assertNotEquals" | "assertNotSame"
            ) {
                if let Some((exp, act)) = php_assert_expected_actual(&rem.norm) {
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
                    rule_id: "php/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Php,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("PHP test assertion `{}` was removed", rem.callee),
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

    const PATH: &str = "tests/CalcTest.php";

    #[test]
    fn pest_skips_are_flagged() {
        for (call, severity) in [
            ("->skip()", "Error"),
            ("->skip('later')", "Error"),
            ("->only()", "Error"),
            ("->todo()", "Error"),
            ("->skip($isWindows, 'posix')", "Warning"),
            ("->skipOnWindows()", "Warning"),
        ] {
            let hunk =
                format!("-it('adds', fn () => run());\n+it('adds', fn () => run()){call};\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("{severity} php/added-skip {call}")]
            );
        }
        // The test starts above the hunk.
        let tail = "     run();\n-});\n+})->with('sums')->skip('later');\n \n";
        assert_eq!(
            findings_of_hunk(PATH, tail),
            ["Error php/added-skip })->with('sums')->skip('later');"]
        );
    }

    #[test]
    fn other_skips_and_new_reasons_are_clean() {
        for hunk in [
            "+$rows = $query->skip(5)->get();\n",
            "+$rows = collect($all)->skip(5);\n",
            "+$user = $request->only('name');\n",
            "+})->skip(5);\n",
            "+it('adds', fn () => run())->skip(false);\n",
            "+// it('adds', fn () => run())->skip();\n",
            "-it('adds', fn () => run())->skip('a');\n+it('adds', fn () => run())->skip('b');\n",
        ] {
            assert_eq!(findings_of_hunk(PATH, hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn phpunit_attributes_are_read() {
        let hunk = "\
     #[Test]
+    #[RequiresPhp('>= 9')]
-    #[DataProvider('sums')]
+    #[DataProvider('moreSums')]
     public function adds(int $a) {
     }
";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Warning php/added-skip #[RequiresPhp('>= 9')]"]
        );
        let deleted = "\
-    #[Test]
-    #[DataProvider('sums')]
-    public function adds(int $a) {
-    }
     public function helper() {
     }
";
        assert_eq!(
            findings_of_hunk(PATH, deleted),
            ["Error php/deleted-test function adds()"]
        );
    }
}
