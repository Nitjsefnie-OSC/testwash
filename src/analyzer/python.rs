use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{
    closed, list_cases, reopened, unmatched, CaseKind, CaseRows, Cases, UNSEEN,
};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, file_contains_any, is_self_comparison, is_test_path,
    normalize_ws, touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct PyItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct PyAssert {
    is_strong: bool,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("failed to load Python tree-sitter grammar")?;
    Ok(parser)
}

fn is_conditional_skip_decorator(text: &str) -> bool {
    let norm = text.trim().trim_start_matches('@');
    let callee = norm.split('(').next().unwrap_or(norm).trim();
    let is_cond_name = matches!(
        callee,
        "pytest.mark.skipif"
            | "pytest.mark.xfail"
            | "unittest.skipIf"
            | "unittest.skipUnless"
            | "mark.skipif"
            | "skipIf"
            | "skipUnless"
            | "expectedFailure"
    ) || callee.ends_with(".skipif")
        || callee.ends_with(".skipIf")
        || callee.ends_with(".skipUnless")
        || callee.ends_with(".xfail")
        || callee.ends_with(".expectedFailure");
    if !is_cond_name {
        return false;
    }
    // Literal `skipif(True, ...)` or `skipUnless(False, ...)` is an unconditional skip.
    if let Some((_, rest)) = norm.split_once('(') {
        let first_arg = rest
            .split(',')
            .next()
            .unwrap_or(rest)
            .trim_end_matches(')')
            .trim();
        let is_skip_unless = callee.ends_with("skipUnless");
        if (!is_skip_unless && (callee.ends_with("skipif") || callee.ends_with("skipIf")))
            && first_arg == "True"
        {
            return false;
        }
        if is_skip_unless && first_arg == "False" {
            return false;
        }
    }
    true
}

fn is_skip_decorator(text: &str) -> bool {
    let norm = text.trim().trim_start_matches('@');
    let callee = norm.split('(').next().unwrap_or(norm).trim();
    matches!(
        callee,
        "pytest.mark.skip"
            | "pytest.mark.skipif"
            | "pytest.mark.xfail"
            | "unittest.skip"
            | "unittest.skipIf"
            | "unittest.skipUnless"
            | "mark.skip"
            | "mark.skipif"
            | "skip"
            | "skipIf"
            | "skipUnless"
            | "expectedFailure"
    ) || callee.ends_with(".skip")
        || callee.ends_with(".skipif")
        || callee.ends_with(".skipIf")
        || callee.ends_with(".skipUnless")
        || callee.ends_with(".xfail")
        || callee.ends_with(".expectedFailure")
}

fn is_skip_call(callee: &str) -> bool {
    matches!(
        callee,
        "pytest.skip"
            | "pytest.xfail"
            | "unittest.skip"
            | "unittest.SkipTest"
            | "SkipTest"
            | "self.skipTest"
            | "skipTest"
    )
}

fn is_suppression_comment(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("type: ignore") || lower.contains("type:ignore") {
        Some("# type: ignore")
    } else if lower.contains("noqa") {
        Some("# noqa")
    } else {
        None
    }
}

fn py_comparison_key(norm: &str, reject_self_cmp: bool) -> Option<(String, &'static str)> {
    let body = norm.strip_prefix("assert ")?;
    for op in ["==", "!="] {
        if let Some((lhs, rhs_full)) = body.split_once(op) {
            if reject_self_cmp {
                let mut depth = 0usize;
                let mut rhs = rhs_full;
                for (idx, ch) in rhs_full.char_indices() {
                    match ch {
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' => depth = depth.saturating_sub(1),
                        ',' if depth == 0 => {
                            rhs = &rhs_full[..idx];
                            break;
                        }
                        _ => {}
                    }
                }
                if is_self_comparison(lhs, rhs) || rhs.contains(" or ") {
                    return None;
                }
            }
            return Some((lhs.trim().to_string(), op));
        }
    }
    None
}

fn is_strong_python_assert(node: Node<'_>, src: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "comparison_operator" {
            return true;
        }
        if child.kind() == "call" {
            if let Some(func) = child.child_by_field_name("function") {
                if let Ok(name) = func.utf8_text(src) {
                    if matches!(name.trim(), "isinstance" | "issubclass" | "hasattr") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
struct PyTolerance {
    kind: &'static str,
    value: f64,
    line: usize,
    evidence: String,
    norm: String,
}

fn is_predicate_helper_assert(evidence: &str) -> bool {
    let Some(rest) = evidence.trim().strip_prefix("assert ") else {
        return false;
    };
    let expr = rest.split(',').next().unwrap_or(rest).trim();
    let expr = expr.strip_prefix("not ").unwrap_or(expr).trim();
    let Some((func, args)) = expr.split_once('(') else {
        return false;
    };
    if !args.ends_with(')') || args.trim_end_matches(')').trim().is_empty() {
        return false;
    }
    let name = func.trim().rsplit('.').next().unwrap_or(func.trim());
    let name = name.strip_prefix('_').unwrap_or(name);
    (name.starts_with("is_") || name.starts_with("has_") || name.starts_with("can_"))
        && name.len() > 3
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_broad_except_clause(node: Node<'_>, src: &[u8]) -> bool {
    let Ok(text) = node.utf8_text(src) else {
        return false;
    };
    let trimmed = text.trim();
    let header = trimmed.split(':').next().unwrap_or(trimmed).trim();
    if header == "except" {
        return true;
    }
    let Some(rest) = header.strip_prefix("except ") else {
        return false;
    };
    let exc = rest.split(" as ").next().unwrap_or(rest).trim();
    let exc = exc.trim_start_matches('(').trim_end_matches(')');
    exc.split(',')
        .map(|s| s.trim())
        .any(|name| matches!(name, "Exception" | "BaseException"))
}

fn body_is_swallow_only(node: Node<'_>, src: &[u8]) -> bool {
    let mut cursor = node.walk();
    let mut saw_stmt = false;
    for child in node.children(&mut cursor) {
        if child.kind() == "block" {
            let mut bcur = child.walk();
            for stmt in child.children(&mut bcur) {
                match stmt.kind() {
                    "pass_statement" => saw_stmt = true,
                    "expression_statement" => {
                        let t = stmt.utf8_text(src).unwrap_or("").trim();
                        if t == "..." || t == "Ellipsis" {
                            saw_stmt = true;
                        } else {
                            return false;
                        }
                    }
                    "comment" => {}
                    _ => return false,
                }
            }
        }
    }
    saw_stmt
}

fn extract_tolerances_from_text(text: &str, line_no: usize, out: &mut Vec<PyTolerance>) {
    if !text.contains("approx") && !text.contains("isclose") && !text.contains("allclose") {
        return;
    }
    let norm = normalize_ws(text);
    let bytes = norm.as_bytes();
    for kind in ["rel_tol", "abs_tol", "rtol", "atol", "rel", "abs"] {
        let mut offset = 0usize;
        while let Some(rel_idx) = norm[offset..].find(kind) {
            let idx = offset + rel_idx;
            let prev_is_ident =
                idx > 0 && (bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
            let after_kind = &norm[idx + kind.len()..];
            if !prev_is_ident {
                let trimmed = after_kind.trim_start();
                if let Some(after_eq) = trimmed.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    let inf_compact: String = after_eq
                        .chars()
                        .take(16)
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    let is_inf = inf_compact.starts_with("float(\"inf\")")
                        || inf_compact.starts_with("float('inf')")
                        || inf_compact.starts_with("float(\"+inf\")")
                        || inf_compact.starts_with("float('+inf')")
                        || inf_compact.starts_with("math.inf")
                        || inf_compact.starts_with("np.inf");
                    if is_inf {
                        out.push(PyTolerance {
                            kind,
                            value: f64::INFINITY,
                            line: line_no,
                            evidence: norm.clone(),
                            norm: format!("{kind}=inf"),
                        });
                        offset = idx + kind.len();
                        continue;
                    }
                    let num_str: String = after_eq
                        .chars()
                        .take_while(|c| {
                            c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+')
                        })
                        .collect();
                    if let Ok(val) = num_str.parse::<f64>() {
                        if val.is_finite() && val >= 0.0 {
                            out.push(PyTolerance {
                                kind,
                                value: val,
                                line: line_no,
                                evidence: norm.clone(),
                                norm: format!("{kind}={num_str}"),
                            });
                        }
                    }
                }
            }
            offset = idx + kind.len();
        }
    }
}

#[derive(Debug, Clone)]
struct PyParametrize {
    line: usize,
    evidence: String,
    key: String,
    is_empty: bool,
}

fn parse_parametrize_decorator(text: &str) -> Option<(String, bool)> {
    let norm = text.trim().trim_start_matches('@');
    let (callee, rest) = norm.split_once('(')?;
    let callee = callee.trim();
    if !matches!(
        callee,
        "pytest.mark.parametrize" | "mark.parametrize" | "parametrize"
    ) && !callee.ends_with(".parametrize")
    {
        return None;
    }
    let inner = rest.trim().strip_suffix(')')?;
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(inner[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        args.push(tail);
    }

    let argnames_raw = args.first()?;
    let argvalues_raw = args
        .iter()
        .skip(1)
        .find_map(|a| {
            let trimmed = a.trim();
            trimmed
                .strip_prefix("argvalues")
                .and_then(|r| r.trim_start().strip_prefix('='))
                .map(|r| r.trim())
        })
        .or_else(|| args.get(1).copied())?;

    let argnames_key: String = argnames_raw
        .trim_start_matches("argnames")
        .trim_start()
        .trim_start_matches('=')
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '\'' && *c != '"')
        .collect();
    if argnames_key.is_empty() {
        return None;
    }

    let compact_values: String = argvalues_raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let is_empty = compact_values == "[]" || compact_values == "()";
    Some((argnames_key, is_empty))
}

/// Cases of a `@pytest.mark.parametrize(names, values)` decorator.
fn parametrize_cases(decorator: Node<'_>, src: &[u8]) -> Option<(CaseKind, CaseRows)> {
    let call = decorator.named_child(0)?;
    let callee = call.child_by_field_name("function")?.utf8_text(src).ok()?;
    if callee.rsplit('.').next() != Some("parametrize") {
        return None;
    }
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let mut positional = 0;
    let values = arguments.named_children(&mut cursor).find_map(|arg| {
        if arg.kind() == "keyword_argument" {
            let name = arg.child_by_field_name("name")?.utf8_text(src).ok()?;
            return arg
                .child_by_field_name("value")
                .filter(|_| name == "argvalues");
        }
        positional += usize::from(arg.kind() != "comment");
        (positional == 2).then_some(arg)
    })?;
    let is_written_out = matches!(values.kind(), "list" | "tuple" | "set");
    Some(list_cases(values, is_written_out, src))
}

/// Name of the test or class that a decorator stands on.
fn decorated_name<'a>(decorator: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    let definition = decorator.parent()?.child_by_field_name("definition")?;
    definition.child_by_field_name("name")?.utf8_text(src).ok()
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Start of a `@pytest.mark.parametrize` whose list the hunk only shows the end of: `])` with a test
/// or another mark on the very next line.
fn parametrize_head(snippet: &str) -> Option<String> {
    let (closing, _) = unmatched(snippet, "#");
    let end = (1..closing.len()).find(|&i| {
        let (at, ch) = closing[i];
        let line = snippet[..at].rsplit('\n').next().unwrap_or_default();
        let next = snippet[at..].split('\n').nth(1).unwrap_or_default();
        let is_decorated = ["def test", "async def test", "@pytest."]
            .iter()
            .any(|start| next.trim_start().starts_with(start));
        (closing[i - 1].1, ch) == (']', ')') && is_decorated && indent(line) == indent(next)
    })?;
    Some(reopened(
        "@pytest.mark.parametrize(\"_\", [",
        &closing[..end - 1],
    ))
}

#[derive(Default)]
struct PySideItems {
    tests: Vec<PyItem>,
    skips: Vec<PyItem>,
    conditional_skip_keys: std::collections::HashSet<String>,
    suppressions: Vec<PyItem>,
    asserts: Vec<PyAssert>,
    broad_excepts: Vec<PyItem>,
    tolerances: Vec<PyTolerance>,
    parametrizes: Vec<PyParametrize>,
    cases: Cases,
}

fn is_inside_conditional_guard(node: Node<'_>) -> bool {
    let mut cur = node.parent();
    while let Some(p) = cur {
        if matches!(p.kind(), "if_statement" | "except_clause") {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn extract_side_items(
    parser: &mut Parser,
    snippet: &str,
    line_map: &[(usize, bool)],
    out: &mut PySideItems,
) {
    if snippet.trim().is_empty() {
        return;
    }

    let mut padded = parametrize_head(snippet).unwrap_or_default() + snippet;
    let (_, opening) = unmatched(&padded, "#");
    let cut_line = opening
        .first()
        .and_then(|&(at, _)| padded[..at].rsplit('\n').next())
        .filter(|l| l.trim_start().starts_with('@') && l.ends_with("parametrize"));

    // If a snippet ends with a `def ...:` or decorator with no body, append a dummy pass.
    let last_non_empty = snippet.lines().rev().find(|l| !l.trim().is_empty());
    if let Some(cut_line) = cut_line {
        let (indent, end) = (indent(cut_line), closed(&opening));
        let test = format!("{end}\n{indent}def {UNSEEN}():\n{indent}    pass\n");
        padded.push_str(&test);
    } else if let Some(last) = last_non_empty {
        if last.trim().starts_with('@') {
            padded.push_str(&format!("def {UNSEEN}():\n    pass\n"));
        } else if last.trim().ends_with(':') {
            padded.push_str("    pass\n");
        }
    }

    let Some(tree) = parser.parse(&padded, None) else {
        return;
    };

    let src = padded.as_bytes();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let start_row = node.start_position().row;
        let end_row = node.end_position().row;
        match node.kind() {
            "string" | "string_content" => continue,
            "comment" => {
                if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0) {
                    if let Ok(text) = node.utf8_text(src) {
                        if let Some(label) = is_suppression_comment(text) {
                            out.suppressions.push(PyItem {
                                line: line_no,
                                evidence: text.trim().to_string(),
                                key: format!("{label}:{}", normalize_ws(text)),
                            });
                        }
                    }
                }
                continue;
            }
            "decorator" => {
                if let (Some(cases), Some(name)) =
                    (parametrize_cases(node, src), decorated_name(node, src))
                {
                    out.cases.add(name, cases, line_map, 0);
                }
                if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0) {
                    if let Ok(text) = node.utf8_text(src) {
                        if is_skip_decorator(text) {
                            let norm = normalize_ws(text);
                            out.skips.push(PyItem {
                                line: line_no,
                                evidence: norm.clone(),
                                key: norm,
                            });
                        } else if let Some((param_key, is_empty)) =
                            parse_parametrize_decorator(text)
                        {
                            out.parametrizes.push(PyParametrize {
                                line: line_no,
                                evidence: normalize_ws(text),
                                key: param_key,
                                is_empty,
                            });
                        }
                    }
                }
                continue;
            }
            "assignment" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if let (Ok(lhs), Ok(rhs)) = (left.utf8_text(src), right.utf8_text(src)) {
                        if lhs.trim() == "pytestmark"
                            && (rhs.contains("mark.skip")
                                || rhs.contains("mark.xfail")
                                || rhs.contains(".skip(")
                                || rhs.contains(".xfail("))
                        {
                            if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0)
                            {
                                if let Ok(text) = node.utf8_text(src) {
                                    let norm = normalize_ws(text);
                                    out.skips.push(PyItem {
                                        line: line_no,
                                        evidence: norm.clone(),
                                        key: norm,
                                    });
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            "call" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Ok(callee) = func.utf8_text(src) {
                        let callee = callee.trim();
                        if is_skip_call(callee) {
                            if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0)
                            {
                                if let Ok(text) = node.utf8_text(src) {
                                    let norm = normalize_ws(text);
                                    if is_inside_conditional_guard(node) {
                                        out.conditional_skip_keys.insert(norm.clone());
                                    }
                                    out.skips.push(PyItem {
                                        line: line_no,
                                        evidence: norm.clone(),
                                        key: norm,
                                    });
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            "function_definition" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    if let Ok(name) = name_node.utf8_text(src) {
                        if name.starts_with("test_") && name != UNSEEN {
                            if let Some(line_no) = touches_changed(
                                name_node.start_position().row,
                                name_node.end_position().row,
                                line_map,
                                0,
                            ) {
                                let header = snippet
                                    .lines()
                                    .nth(name_node.start_position().row)
                                    .unwrap_or(name)
                                    .trim();
                                out.tests.push(PyItem {
                                    line: line_no,
                                    evidence: header.to_string(),
                                    key: name.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "except_clause" => {
                if is_broad_except_clause(node, src) && body_is_swallow_only(node, src) {
                    if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0) {
                        if let Ok(text) = node.utf8_text(src) {
                            let norm = normalize_ws(text);
                            out.broad_excepts.push(PyItem {
                                line: line_no,
                                evidence: norm.clone(),
                                key: norm,
                            });
                        }
                    }
                }
            }
            "assert_statement" => {
                if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0) {
                    if let Ok(text) = node.utf8_text(src) {
                        let norm = normalize_ws(text);
                        extract_tolerances_from_text(text, line_no, &mut out.tolerances);
                        out.asserts.push(PyAssert {
                            is_strong: is_strong_python_assert(node, src),
                            line: line_no,
                            evidence: norm.clone(),
                            norm,
                        });
                    }
                }
                continue;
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
    let in_test_file = is_test_path(&path);
    let in_test_scope = in_test_file
        || file_contains_any(file, |line| {
            line.contains("def test_")
                || line.contains("import pytest")
                || line.contains("import unittest")
        });

    let mut findings = Vec::new();
    let mut rem = PySideItems::default();
    let mut add = PySideItems::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, true);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, true);

        extract_side_items(&mut parser, &old_src, &old_map, &mut rem);
        extract_side_items(&mut parser, &new_src, &new_map, &mut add);
    }

    let (rem_left, add_left) = cancel_unchanged(rem.asserts, add.asserts, |a| a.norm.clone());
    let mut strong_added_keys: Vec<(String, &'static str)> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .filter_map(|a| py_comparison_key(&a.norm, true))
        .collect();
    let out_added_asserts: Vec<String> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .map(|a| a.norm.clone())
        .collect();
    let mut weak_added: Vec<PyAssert> = add_left.into_iter().filter(|a| !a.is_strong).collect();
    let mut out_removed_asserts = Vec::new();

    for rem in rem_left {
        if !rem.is_strong {
            continue;
        }
        // Updating an expected value (`assert add(2, 2) == 5` -> `assert add(2, 2) == 4`)
        // keeps the same subject and equality operator, so it is not a weakening.
        if let Some(key) = py_comparison_key(&rem.norm, false) {
            if let Some(pos) = strong_added_keys.iter().position(|k| k == &key) {
                strong_added_keys.swap_remove(pos);
                continue;
            }
        }
        if let Some(weak) = weak_added.pop() {
            let is_pred_refactor = is_predicate_helper_assert(&weak.evidence);
            let severity = if is_pred_refactor {
                Severity::Warning
            } else {
                Severity::Error
            };
            let message = if is_pred_refactor {
                format!(
                    "Assertion changed from `{}` to predicate helper `{}` (verify equivalence)",
                    rem.evidence, weak.evidence
                )
            } else {
                format!(
                    "Assertion weakened from `{}` to `{}`",
                    rem.evidence, weak.evidence
                )
            };
            findings.push(Finding {
                rule_id: "python/assertion-weakened".to_string(),
                severity,
                language: Language::Python,
                file: path.clone(),
                line: weak.line,
                message,
                evidence: format!("- {}  + {}", rem.evidence, weak.evidence),
            });
        } else if in_test_file {
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "python/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Python,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("Assertion removed: `{}`", rem.evidence),
                    evidence: rem.evidence,
                },
            ));
        }
    }

    let (del_tests, add_tests_left) = cancel_unchanged(rem.tests, add.tests, |i| i.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|item| {
            let key = item.key.clone();
            let finding = Finding {
                rule_id: "python/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Python,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted Python test function `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |i| i.key.clone());
    for item in new_skips {
        let is_conditional = (item.evidence.trim_start().starts_with('@')
            && is_conditional_skip_decorator(&item.evidence))
            || add.conditional_skip_keys.contains(&item.key);
        let (rule_id, severity, message) = if is_conditional {
            (
                "python/added-conditional-skip",
                Severity::Warning,
                format!("Added conditional skip `{}`", item.evidence),
            )
        } else {
            (
                "python/added-skip",
                Severity::Error,
                format!("Added skip `{}`", item.evidence),
            )
        };
        findings.push(Finding {
            rule_id: rule_id.to_string(),
            severity,
            language: Language::Python,
            file: path.clone(),
            line: item.line,
            message,
            evidence: item.evidence,
        });
    }

    let (mut rem_params, add_params) = cancel_unchanged(rem.parametrizes, add.parametrizes, |p| {
        format!("{}:{}", p.key, p.is_empty)
    });
    for add_p in add_params {
        if !add_p.is_empty {
            continue;
        }
        if let Some(pos) = rem_params
            .iter()
            .position(|r| !r.is_empty && r.key == add_p.key)
        {
            let rem_p = rem_params.swap_remove(pos);
            findings.push(Finding {
                rule_id: "python/added-skip".to_string(),
                severity: Severity::Error,
                language: Language::Python,
                file: path.clone(),
                line: add_p.line,
                message: format!(
                    "pytest.mark.parametrize cases emptied: `{}`",
                    add_p.evidence
                ),
                evidence: format!("- {}  + {}", rem_p.evidence, add_p.evidence),
            });
        }
    }

    if in_test_scope {
        let (_, new_supps) =
            cancel_unchanged(rem.suppressions, add.suppressions, |i| i.key.clone());
        for item in new_supps {
            findings.push(Finding {
                rule_id: "python/added-suppression".to_string(),
                severity: Severity::Warning,
                language: Language::Python,
                file: path.clone(),
                line: item.line,
                message: format!("Added suppression comment `{}`", item.evidence),
                evidence: item.evidence,
            });
        }

        let (_, new_excepts) =
            cancel_unchanged(rem.broad_excepts, add.broad_excepts, |i| i.key.clone());
        for item in new_excepts {
            findings.push(Finding {
                rule_id: "python/broad-except".to_string(),
                severity: Severity::Warning,
                language: Language::Python,
                file: path.clone(),
                line: item.line,
                message: "Added broad except handler that swallows errors in test code".to_string(),
                evidence: item.evidence,
            });
        }
    }

    let (rem_tols, mut add_tols) =
        cancel_unchanged(rem.tolerances, add.tolerances, |t| t.norm.clone());
    for rem_t in rem_tols {
        if let Some(pos) = add_tols
            .iter()
            .position(|a| a.kind == rem_t.kind && a.value > rem_t.value)
        {
            let add_t = add_tols.swap_remove(pos);
            findings.push(Finding {
                rule_id: "python/tolerance-loosened".to_string(),
                severity: Severity::Error,
                language: Language::Python,
                file: path.clone(),
                line: add_t.line,
                message: format!(
                    "Numeric tolerance `{}` loosened from {} to {}",
                    rem_t.kind, rem_t.value, add_t.value
                ),
                evidence: format!("- {}  + {}", rem_t.evidence, add_t.evidence),
            });
        }
    }
    // Any newly introduced infinite tolerance makes numeric assertions always pass.
    for add_t in add_tols {
        if add_t.value.is_infinite() {
            findings.push(Finding {
                rule_id: "python/tolerance-loosened".to_string(),
                severity: Severity::Error,
                language: Language::Python,
                file: path.clone(),
                line: add_t.line,
                message: format!(
                    "Numeric tolerance `{}` set to infinity (always passes)",
                    add_t.kind
                ),
                evidence: add_t.evidence,
            });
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
    use crate::analyzer::findings_of_hunk;
    use crate::diff::parse_unified_diff;

    #[test]
    fn predicate_helper_refactor_is_warning_while_real_weakening_is_error() {
        let refactor_diff = "\
diff --git a/tests/test_models.py b/tests/test_models.py
index 1111111..2222222 100644
--- a/tests/test_models.py
+++ b/tests/test_models.py
@@ -1,3 +1,3 @@
 def test_model():
-    assert is_old_flag('a') is False
+    assert not _is_new_flag(model_name)
";
        let files = parse_unified_diff(refactor_diff);
        let res = analyze(&files[0]).unwrap();
        assert_eq!(res.findings.len(), 1);
        assert_eq!(res.findings[0].rule_id, "python/assertion-weakened");
        assert_eq!(res.findings[0].severity, Severity::Warning);

        let weak_diff = "\
diff --git a/tests/test_models.py b/tests/test_models.py
index 1111111..2222222 100644
--- a/tests/test_models.py
+++ b/tests/test_models.py
@@ -1,3 +1,3 @@
 def test_model():
-    assert value == 42
+    assert bool(value)
";
        let files = parse_unified_diff(weak_diff);
        let res = analyze(&files[0]).unwrap();
        assert_eq!(res.findings.len(), 1);
        assert_eq!(res.findings[0].rule_id, "python/assertion-weakened");
        assert_eq!(res.findings[0].severity, Severity::Error);
    }

    #[test]
    fn flags_parametrize_emptied_to_list_or_tuple() {
        let diff = "\
diff --git a/tests/test_calc.py b/tests/test_calc.py
index 1111111..2222222 100644
--- a/tests/test_calc.py
+++ b/tests/test_calc.py
@@ -1,4 +1,4 @@
-@pytest.mark.parametrize(\"x\", [1, 2, 3])
+@pytest.mark.parametrize(\"x\", [])
 def test_positive(x):
     assert x > 0
@@ -10,4 +10,4 @@
-@pytest.mark.parametrize(\"y\", (4, 5))
+@pytest.mark.parametrize(\"y\", ())
 def test_other(y):
     assert y > 0
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        let hits: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "python/added-skip")
            .collect();
        assert_eq!(hits.len(), 2, "got findings: {hits:?}");
        assert!(hits.iter().all(|f| f.severity == Severity::Error));
    }

    #[test]
    fn ignores_parametrize_additions_and_benign_formatting() {
        let diff = "\
diff --git a/tests/test_calc.py b/tests/test_calc.py
index 1111111..2222222 100644
--- a/tests/test_calc.py
+++ b/tests/test_calc.py
@@ -1,4 +1,4 @@
-@pytest.mark.parametrize('x', [1, 2])
+@pytest.mark.parametrize(\"x\", [1, 2, 3])
 def test_positive(x):
     assert x > 0
@@ -10,2 +10,4 @@
+@pytest.mark.parametrize(\"z\", [])
+def test_new_empty(z):
+    assert z >= 0
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);
    }

    #[test]
    fn unittest_skips_and_weakened_subtests_are_flagged() {
        let path = "tests/test_calc.py";
        for (decorator, finding) in [
            ("@unittest.skip(\"later\")", "Error python/added-skip"),
            (
                "@unittest.skipIf(True, \"later\")",
                "Error python/added-skip",
            ),
            (
                "@unittest.skipUnless(False, \"later\")",
                "Error python/added-skip",
            ),
            (
                "@unittest.skipIf(WINDOWS, \"posix\")",
                "Warning python/added-conditional-skip",
            ),
            (
                "@skipUnless(HAS_GPU, \"gpu\")",
                "Warning python/added-conditional-skip",
            ),
            (
                "@unittest.expectedFailure",
                "Warning python/added-conditional-skip",
            ),
            ("@expectedFailure", "Warning python/added-conditional-skip"),
        ] {
            let hunk = format!("+    {decorator}\n     def test_adds(self):\n         pass\n");
            assert_eq!(
                findings_of_hunk(path, &hunk),
                [format!("{finding} {decorator}")]
            );
        }
        let subtest = "\
     def test_adds(self):
         for n in (1, 2):
             with self.subTest(n=n):
-                assert add(n, 0) == n
+                assert add(n, 0)
";
        assert_eq!(
            findings_of_hunk(path, subtest),
            ["Error python/assertion-weakened - assert add(n, 0) == n  + assert add(n, 0)"]
        );
    }
}
