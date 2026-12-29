use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{closed, list_rows, reopened, unmatched, CaseKind, Cases, UNSEEN};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct GoItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct GoAssert {
    callee: String,
    line: usize,
    evidence: String,
    norm: String,
}

#[derive(Default)]
struct GoSideItems {
    tests: Vec<GoItem>,
    skips: Vec<GoItem>,
    asserts: Vec<GoAssert>,
    cases: Cases,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .context("failed to load Go tree-sitter grammar")?;
    Ok(parser)
}

fn is_go_test_file(path: &str) -> bool {
    path.replace('\\', "/")
        .to_ascii_lowercase()
        .ends_with("_test.go")
        || is_test_path(path)
}

fn is_skip_call(callee: &str) -> bool {
    callee.ends_with(".Skip") || callee.ends_with(".Skipf") || callee.ends_with(".SkipNow")
}

fn is_assertion_call(callee: &str) -> bool {
    matches!(
        callee,
        "t.Fatal"
            | "t.Fatalf"
            | "t.FailNow"
            | "t.Error"
            | "t.Errorf"
            | "t.Fail"
            | "require.Equal"
            | "require.EqualValues"
            | "require.NotEqual"
            | "require.Exactly"
            | "require.NoError"
            | "require.Error"
            | "require.ErrorIs"
            | "require.ErrorAs"
            | "require.True"
            | "require.False"
            | "require.Nil"
            | "require.NotNil"
            | "require.Contains"
            | "require.Len"
            | "require.Empty"
            | "require.NotEmpty"
            | "require.JSONEq"
            | "require.Panics"
            | "require.ElementsMatch"
            | "assert.Equal"
            | "assert.EqualValues"
            | "assert.NotEqual"
            | "assert.Exactly"
            | "assert.NoError"
            | "assert.Error"
            | "assert.ErrorIs"
            | "assert.ErrorAs"
            | "assert.True"
            | "assert.False"
            | "assert.Nil"
            | "assert.NotNil"
            | "assert.Contains"
            | "assert.Len"
            | "assert.Empty"
            | "assert.NotEmpty"
            | "assert.JSONEq"
            | "assert.Panics"
            | "assert.ElementsMatch"
    )
}

fn is_go_ignore_build_tag(text: &str) -> bool {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("//go:build") {
        if rest.starts_with(char::is_whitespace) {
            let expr = rest.trim();
            return expr
                .split("&&")
                .map(|part| {
                    part.trim()
                        .trim_start_matches('(')
                        .trim_end_matches(')')
                        .trim()
                })
                .any(|part| part == "ignore");
        }
    }
    if let Some(rest) = trimmed.strip_prefix("// +build") {
        if rest.starts_with(char::is_whitespace) {
            return rest
                .split_whitespace()
                .flat_map(|term| term.split(','))
                .any(|tok| tok == "ignore");
        }
    }
    false
}

/// Names that a table of cases usually has.
fn is_table_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with("tests") || lower.ends_with("cases") || matches!(name, "tcs" | "tt")
}

/// Name of the test in `func TestAdd(t *testing.T) {`, the line that git puts into a hunk header.
fn test_of_section(section: &str) -> Option<&str> {
    let name = section.strip_prefix("func ")?.split('(').next()?;
    name.starts_with("Test").then_some(name)
}

/// The rows of a table of cases, `tests := []struct{...}{...}`, and the test or the variable that
/// they belong to.
fn case_table<'a>(
    literal: Node<'a>,
    src: &'a [u8],
    section: &'a str,
) -> Option<(&'a str, Node<'a>)> {
    let list_type = literal.child_by_field_name("type")?;
    let row_type = match list_type.kind() {
        "slice_type" | "array_type" | "implicit_length_array_type" => "element",
        "map_type" => "value",
        _ => return None,
    };
    let row_type = list_type.child_by_field_name(row_type)?;
    let text = |node: Node<'a>| node.utf8_text(src).unwrap_or_default();
    let (mut variable, mut test, mut is_global) = ("", None, false);
    let mut cur = literal.parent();
    while let Some(node) = cur {
        match node.kind() {
            // A list inside of a row.
            "literal_value" if variable.is_empty() => return None,
            "short_var_declaration" if variable.is_empty() => {
                variable = node.child_by_field_name("left").map_or("", text);
            }
            "var_spec" if variable.is_empty() => {
                variable = node.child_by_field_name("name").map_or("", text);
                is_global = node
                    .parent()
                    .is_some_and(|p| p.start_position().column == 0);
            }
            "function_declaration" => {
                let name = node.child_by_field_name("name").map_or("", text);
                test = name.starts_with("Test").then_some(name);
            }
            _ => {}
        }
        cur = node.parent();
    }
    let is_expected_value = ["want", "exp", "got"]
        .iter()
        .any(|start| variable.starts_with(start));
    if is_expected_value || !(row_type.kind() == "struct_type" || is_table_name(variable)) {
        return None;
    }
    let owner = if is_global {
        variable
    } else {
        test.or_else(|| test_of_section(section)).unwrap_or(UNSEEN)
    };
    Some((owner, literal.child_by_field_name("body")?))
}

/// Start of a table of cases that begins above the hunk.
fn table_head(snippet: &str, section: &str) -> Option<String> {
    let (closing, _) = unmatched(snippet, "//");
    let after = |i: usize| &snippet[closing[i].0 + 1..];
    let global = section
        .strip_prefix("var ")
        .and_then(|rest| Some((rest.split([' ', '=']).next()?, rest)))
        .filter(|(name, rest)| rest.contains("]struct") || is_table_name(name));
    let declared = match global {
        Some((name, _)) => format!("var {name} = []struct"),
        None => "tests := []struct".to_string(),
    };

    // The type of the rows ends in the hunk: `}{`, then the first row.
    let type_end = (0..closing.len()).find(|&i| {
        let rows = after(i).strip_prefix('{').map(str::trim_start);
        rows.is_some_and(|rows| rows.starts_with(['{', '"']))
    });
    if let Some(i) = type_end {
        return Some(reopened(&declared, &closing[..=i]));
    }
    let end = if global.is_some() {
        let is_table_end = |i: &usize| snippet[..closing[*i].0].ends_with('\n');
        (0..closing.len())
            .find(is_table_end)
            .unwrap_or(closing.len())
    } else {
        // The table ends in the hunk, and a loop over it follows.
        (0..closing.len()).find(|&i| {
            let next = after(i).trim_start().lines().next().unwrap_or_default();
            let name = next
                .strip_prefix("for ")
                .and_then(|rest| rest.split_once(":= range "))
                .map(|(_, name)| name.trim_end_matches([' ', '{']));
            closing[i].1 == '}' && name.is_some_and(is_table_name)
        })?
    };
    Some(reopened(&format!("{declared}{{}}{{"), &closing[..end]))
}

fn extract_side_items(
    parser: &mut Parser,
    raw_snippet: &str,
    section: &str,
    line_map: &[(usize, bool)],
    in_test_file: bool,
    out: &mut GoSideItems,
) {
    if raw_snippet.trim().is_empty() {
        return;
    }

    let mut whole = raw_snippet.to_string();
    if in_test_file {
        whole.insert_str(0, &table_head(raw_snippet, section).unwrap_or_default());
        let (_, opening) = unmatched(&whole, "//");
        whole.push_str(&closed(&opening));
    }
    let raw_snippet = whole.as_str();

    // Wrap snippet inside a dummy Go function so hunk fragments parse cleanly.
    // Keep top-level `func Test*` declarations unwrapped when present.
    let has_func_decl = raw_snippet
        .lines()
        .any(|l| l.trim_start().starts_with("func "));
    let (snippet, row_offset) = if has_func_decl {
        (format!("package _tw\n{raw_snippet}\n"), 1usize)
    } else {
        (
            format!("package _tw\nfunc __tw__() {{\n{raw_snippet}\n}}\n"),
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
            "interpreted_string_literal" | "raw_string_literal" => continue,
            "comment" => {
                if in_test_file {
                    if let Some(line_no) = touches_changed(start_row, end_row, line_map, row_offset)
                    {
                        if let Ok(text) = node.utf8_text(src) {
                            if is_go_ignore_build_tag(text) {
                                let norm = normalize_ws(text);
                                out.skips.push(GoItem {
                                    line: line_no,
                                    evidence: norm.clone(),
                                    key: norm,
                                });
                            }
                        }
                    }
                }
                continue;
            }
            "function_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(name) = name_node.utf8_text(src) {
                        if name.starts_with("Test")
                            || name.starts_with("Benchmark")
                            || name.starts_with("Fuzz")
                        {
                            if let Some(line_no) = touches_changed(
                                name_node.start_position().row,
                                name_node.end_position().row,
                                line_map,
                                row_offset,
                            ) {
                                out.tests.push(GoItem {
                                    line: line_no,
                                    evidence: format!("func {name}(...)"),
                                    key: name.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Ok(callee) = func.utf8_text(src) {
                        let callee = normalize_ws(callee).replace(' ', "");
                        if is_skip_call(&callee) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(&callee);
                                let norm = normalize_ws(text);
                                out.skips.push(GoItem {
                                    line: line_no,
                                    evidence: norm.clone(),
                                    key: norm,
                                });
                                continue;
                            }
                        } else if is_assertion_call(&callee) {
                            if let Some(line_no) =
                                touches_changed(start_row, end_row, line_map, row_offset)
                            {
                                let text = node.utf8_text(src).unwrap_or(&callee);
                                let norm = normalize_ws(text);
                                out.asserts.push(GoAssert {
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
            "composite_literal" if in_test_file => {
                if let Some((owner, rows)) = case_table(node, src, section) {
                    let cases = (CaseKind::Case, list_rows(rows, src));
                    out.cases.add(owner, cases, line_map, row_offset);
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

/// Extract `(expected, actual)` arguments of `assert.Equal(t, expected, actual)`.
fn go_assert_expected_actual(node_norm: &str) -> Option<(&str, &str)> {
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
    if commas.len() < 2 {
        return None;
    }
    let expected = rest[commas[0] + 1..commas[1]].trim();
    let actual_end = commas.get(2).copied().unwrap_or(rest.len());
    let actual = rest[commas[1] + 1..actual_end].trim();
    Some((expected, actual))
}

fn is_literal_expr(s: &str) -> bool {
    let t = s.trim();
    matches!(t, "true" | "false" | "nil" | "\"\"" | "''")
        || ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('`') && t.ends_with('`'))
            || (t.starts_with('\'') && t.ends_with('\'')))
        || t.parse::<f64>().is_ok()
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let mut parser = new_parser()?;
    let path = file.path().to_string();
    let in_test_file = is_go_test_file(&path);

    let mut findings = Vec::new();
    let mut rem = GoSideItems::default();
    let mut add = GoSideItems::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        extract_side_items(
            &mut parser,
            &old_src,
            &hunk.section,
            &old_map,
            in_test_file,
            &mut rem,
        );
        extract_side_items(
            &mut parser,
            &new_src,
            &hunk.section,
            &new_map,
            in_test_file,
            &mut add,
        );
    }

    let (del_tests, add_tests_left) = cancel_unchanged(rem.tests, add.tests, |i| i.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|item| {
            let key = item.key.clone();
            let finding = Finding {
                rule_id: "go/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Go,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted Go test function `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    findings.extend(rem.cases.lost_findings(
        add.cases,
        "go/deleted-test",
        Language::Go,
        &path,
        "Go table test",
    ));

    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |i| i.key.clone());
    for item in new_skips {
        findings.push(Finding {
            rule_id: "go/added-skip".to_string(),
            severity: Severity::Error,
            language: Language::Go,
            file: path.clone(),
            line: item.line,
            message: format!("Added Go test skip `{}`", item.evidence),
            evidence: item.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem.asserts, add.asserts, |a| a.norm.clone());
    let mut added_equal_parts: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            if a.callee.ends_with(".Equal") || a.callee.ends_with(".EqualValues") {
                let (exp, act) = go_assert_expected_actual(&a.norm)?;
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
        for rem in rem_a_left {
            if rem.callee.ends_with(".Equal") || rem.callee.ends_with(".EqualValues") {
                if let Some((exp, act)) = go_assert_expected_actual(&rem.norm) {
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
                    rule_id: "go/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Go,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("Go test assertion `{}` was removed", rem.callee),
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
    use crate::diff::parse_unified_diff;

    #[test]
    fn flags_go_build_ignore_tags_in_test_files() {
        let diff = "\
diff --git a/pkg/foo_test.go b/pkg/foo_test.go
index 1111111..2222222 100644
--- a/pkg/foo_test.go
+++ b/pkg/foo_test.go
@@ -1,3 +1,5 @@
+//go:build ignore
+// +build ignore
 package pkg
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        let skips: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "go/added-skip")
            .collect();
        assert_eq!(skips.len(), 2, "got skips: {skips:?}");
        assert!(skips.iter().all(|f| f.severity == Severity::Error));
    }

    #[test]
    fn ignores_build_tag_in_strings_non_test_files_and_negated_tags() {
        let diff = "\
diff --git a/pkg/foo_test.go b/pkg/foo_test.go
index 1111111..2222222 100644
--- a/pkg/foo_test.go
+++ b/pkg/foo_test.go
@@ -1,4 +1,6 @@
+//go:build !ignore
 package pkg
 func TestDoc(t *testing.T) {
+    s := \"//go:build ignore\"
+    r := `// +build ignore`
     _ = s + r
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);

        let non_test_diff = "\
diff --git a/pkg/gen.go b/pkg/gen.go
index 1111111..2222222 100644
--- a/pkg/gen.go
+++ b/pkg/gen.go
@@ -1,2 +1,3 @@
+//go:build ignore
 package pkg
";
        let files = parse_unified_diff(non_test_diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);
    }

    #[test]
    fn catches_test_main_and_subtest_skips_and_preserves_benign_subtests() {
        let diff = "\
diff --git a/pkg/service_test.go b/pkg/service_test.go
index 1111111..2222222 100644
--- a/pkg/service_test.go
+++ b/pkg/service_test.go
@@ -1,8 +1,13 @@
 package pkg
 func TestMain(m *testing.M) {
+    if true {
+        return
+    }
+    _ = m
 }
 func TestService(t *testing.T) {
     t.Run(\"sub\", func(t *testing.T) {
+        t.Skip(\"flaky\")
     })
+    t.Run(\"kept\", func(t *testing.T) {
+        t.Helper()
+    })
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        let skips: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "go/added-skip")
            .collect();
        assert_eq!(skips.len(), 1, "expected 1 subtest skip: {skips:?}");
    }
}
