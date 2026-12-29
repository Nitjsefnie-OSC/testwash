use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{Case, CaseKind, Cases};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, file_contains_any, is_self_comparison, is_test_path,
    normalize_ws, touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct RustAttr {
    kind: AttrKind,
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttrKind {
    Test,
    Ignore,
    Allow,
}

#[derive(Debug, Clone)]
struct RustAssert {
    macro_name: String,
    is_strong: bool,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .context("failed to load Rust tree-sitter grammar")?;
    Ok(parser)
}

fn classify_attribute(attr_node: Node<'_>, src: &[u8]) -> Option<AttrKind> {
    let mut cursor = attr_node.walk();
    for child in attr_node.children(&mut cursor) {
        if child.kind() == "attribute" {
            let ident_node = child.child(0)?;
            let name = ident_node.utf8_text(src).ok()?.trim();
            if name == "test"
                || name.ends_with("::test")
                || name == "rstest"
                || name.ends_with("::rstest")
            {
                return Some(AttrKind::Test);
            }
            if name == "cfg" {
                let full = normalize_ws(child.utf8_text(src).ok()?).replace(' ', "");
                if full == "cfg(test)" {
                    return Some(AttrKind::Test);
                }
                if matches!(
                    full.as_str(),
                    "cfg(false)"
                        | "cfg(not(test))"
                        | "cfg(any())"
                        | "cfg(not(all()))"
                        | "cfg(all(false))"
                        | "cfg(any(false))"
                        | "cfg(all(any()))"
                ) {
                    return Some(AttrKind::Ignore);
                }
            }
            if name == "cfg_attr" {
                let full = normalize_ws(child.utf8_text(src).ok()?).replace(' ', "");
                if full.ends_with(",ignore)") || full.contains(",ignore,") {
                    return Some(AttrKind::Ignore);
                }
            }
            if name == "ignore" {
                return Some(AttrKind::Ignore);
            }
            if name == "allow" {
                return Some(AttrKind::Allow);
            }
        }
    }
    None
}

/// Kind of a changed attribute that holds a case of `rstest` or `test_case`, and its function.
fn attribute_case(node: Node<'_>, src: &[u8], line: usize) -> Option<Case> {
    let attr = node.named_child(0).filter(|a| a.kind() == "attribute")?;
    let name = attr.child(0)?.utf8_text(src).ok()?;
    let kind = if matches!(name, "case" | "test_case" | "test_case::test_case")
        || name.starts_with("case::")
    {
        CaseKind::Case
    } else if name == "test" || name.ends_with("::test") {
        CaseKind::PlainTest
    } else {
        return None;
    };
    let mut item = node.next_named_sibling()?;
    while item.kind() == "attribute_item" || item.kind().ends_with("comment") {
        item = item.next_named_sibling()?;
    }
    if item.kind() != "function_item" {
        return None;
    }
    let method = item.child_by_field_name("name")?.utf8_text(src).ok()?;
    Some(Case {
        kind,
        method: method.to_string(),
        text: normalize_ws(node.utf8_text(src).ok()?),
        line,
    })
}

fn extract_attrs_from_side(
    parser: &mut Parser,
    raw_snippet: &str,
    line_map: &[(usize, bool)],
    cases: &mut Cases,
) -> Vec<RustAttr> {
    if raw_snippet.trim().is_empty() || !raw_snippet.contains('#') {
        return Vec::new();
    }

    // Wrap with a trailing dummy item so trailing outer attributes parse cleanly.
    let snippet = format!("{raw_snippet}\nfn __tw_dummy__() {{}}\n");
    let Some(tree) = parser.parse(&snippet, None) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "string_literal"
            || kind == "raw_string_literal"
            || kind == "line_comment"
            || kind == "block_comment"
        {
            continue;
        }
        if kind == "attribute_item" || kind == "inner_attribute_item" {
            if let Some(line_no) = touches_changed(
                node.start_position().row,
                node.end_position().row,
                line_map,
                0,
            ) {
                cases
                    .changed
                    .extend(attribute_case(node, snippet.as_bytes(), line_no));
                if let Ok(text) = node.utf8_text(snippet.as_bytes()) {
                    if let Some(attr_kind) = classify_attribute(node, snippet.as_bytes()) {
                        let norm = normalize_ws(text);
                        // `#[test]` that becomes `#[tokio::test]`, or gets arguments, still runs.
                        let key = if attr_kind == AttrKind::Test && !norm.contains("cfg") {
                            "#[test]".to_string()
                        } else {
                            norm.clone()
                        };
                        out.push(RustAttr {
                            kind: attr_kind,
                            line: line_no,
                            evidence: norm,
                            key,
                        });
                    }
                }
            }
            continue;
        }
        if kind == "function_item" {
            let name = node.child_by_field_name("name");
            if let Some(Ok(name)) = name.map(|n| n.utf8_text(snippet.as_bytes())) {
                cases.methods.insert(name.to_string());
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    out
}

fn extract_asserts_from_side(
    parser: &mut Parser,
    raw_snippet: &str,
    line_map: &[(usize, bool)],
) -> Vec<RustAssert> {
    if raw_snippet.trim().is_empty() || !raw_snippet.contains("assert") {
        return Vec::new();
    }

    let snippet = format!("fn __tw_fn__() {{\n{raw_snippet}}}\n");
    let Some(tree) = parser.parse(&snippet, None) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "string_literal"
            || kind == "raw_string_literal"
            || kind == "line_comment"
            || kind == "block_comment"
        {
            continue;
        }
        if kind == "macro_invocation" {
            if let Some(macro_node) = node.child_by_field_name("macro") {
                if let Ok(name) = macro_node.utf8_text(snippet.as_bytes()) {
                    let name = name.trim();
                    let short_name = name.rsplit("::").next().unwrap_or(name);
                    let is_strong = matches!(
                        short_name,
                        "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne"
                    );
                    let is_weak = matches!(short_name, "assert" | "debug_assert");
                    if is_strong || is_weak {
                        if let Some(line_no) = touches_changed(
                            node.start_position().row,
                            node.end_position().row,
                            line_map,
                            1,
                        ) {
                            let raw_text = node.utf8_text(snippet.as_bytes()).unwrap_or("").trim();
                            let norm = normalize_ws(raw_text);
                            out.push(RustAssert {
                                macro_name: format!("{short_name}!"),
                                is_strong,
                                line: line_no,
                                evidence: norm.clone(),
                                norm,
                            });
                        }
                    }
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    out
}

/// Return true when an `assert!(matches!(expr, pat if lhs == rhs))` (or `!=`) preserves
/// both a non-wildcard pattern match and a non-self-comparison equality check.
fn is_equality_matches_assert(norm: &str) -> bool {
    let Some(inner) = norm
        .strip_prefix("assert!(")
        .or_else(|| norm.strip_prefix("debug_assert!("))
        .and_then(|s| s.strip_suffix(')').or_else(|| s.strip_suffix(");")))
    else {
        return false;
    };
    let inner = inner.trim();
    let Some(matches_inner) = inner
        .strip_prefix("matches!(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    let Some((pat_and_expr, guard)) = matches_inner.split_once(" if ") else {
        return false;
    };
    if pat_and_expr.trim_end().ends_with(", _") {
        return false;
    }
    let Some((lhs, rhs)) = guard.split_once("==").or_else(|| guard.split_once("!=")) else {
        return false;
    };
    let (lhs, rhs) = (lhs.trim(), rhs.trim());
    !lhs.is_empty() && !rhs.is_empty() && !is_self_comparison(lhs, rhs)
}

/// Extract the normalized `(lhs, rhs)` arguments of `assert_eq!(lhs, rhs)` / `assert_ne!(lhs, rhs)`.
fn rust_assert_parts(norm: &str) -> Option<(&str, &str)> {
    let (_, rest) = norm.split_once('(')?;
    let rest = rest.strip_suffix(')').or_else(|| rest.strip_suffix(");"))?;
    let mut depth = 0usize;
    let mut first_comma = None;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if let Some(c1) = first_comma {
                    return Some((rest[..c1].trim(), rest[c1 + 1..idx].trim()));
                }
                first_comma = Some(idx);
            }
            _ => {}
        }
    }
    let c1 = first_comma?;
    Some((rest[..c1].trim(), rest[c1 + 1..].trim()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocFenceKind {
    Rust,
    Ignore,
}

#[derive(Debug, Clone)]
struct DocFence {
    kind: DocFenceKind,
    line: usize,
    evidence: String,
}

fn classify_doc_fence_line(line: &str) -> Option<DocFenceKind> {
    let trimmed = line.trim_start();
    let doc_body = trimmed
        .strip_prefix("///")
        .or_else(|| trimmed.strip_prefix("//!"))?;
    let after_fence = doc_body.trim_start().strip_prefix("```")?;
    let info = after_fence.trim().to_ascii_lowercase();
    if info.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = info
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.contains(&"ignore") {
        Some(DocFenceKind::Ignore)
    } else if tokens.contains(&"rust")
        && !tokens
            .iter()
            .any(|t| matches!(*t, "no_run" | "compile_fail" | "text"))
    {
        Some(DocFenceKind::Rust)
    } else {
        None
    }
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let mut parser = new_parser()?;
    let path = file.path().to_string();
    let in_test_scope = is_test_path(&path)
        || file_contains_any(file, |line| {
            line.contains("#[cfg(test)]")
                || line.contains("#[test]")
                || line.contains("::test]")
                || line.contains("mod tests")
        });

    let mut findings = Vec::new();
    let mut removed_tests = Vec::new();
    let mut added_tests = Vec::new();
    let mut removed_ignores = Vec::new();
    let mut added_ignores = Vec::new();
    let mut removed_allows = Vec::new();
    let mut added_allows = Vec::new();
    let mut all_rem_asserts = Vec::new();
    let mut all_add_asserts = Vec::new();
    let mut rem_fences = Vec::new();
    let mut add_fences = Vec::new();
    let mut rem_cases = Cases::default();
    let mut add_cases = Cases::default();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        for dl in &hunk.lines {
            match dl.kind {
                LineKind::Removed => {
                    if let Some(kind) = classify_doc_fence_line(&dl.content) {
                        rem_fences.push(DocFence {
                            kind,
                            line: dl.old_line.unwrap_or(0),
                            evidence: dl.content.trim().to_string(),
                        });
                    }
                }
                LineKind::Added => {
                    if let Some(kind) = classify_doc_fence_line(&dl.content) {
                        add_fences.push(DocFence {
                            kind,
                            line: dl.new_line.unwrap_or(0),
                            evidence: dl.content.trim().to_string(),
                        });
                    }
                }
                LineKind::Context => {}
            }
        }

        for attr in extract_attrs_from_side(&mut parser, &old_src, &old_map, &mut rem_cases) {
            match attr.kind {
                AttrKind::Test => removed_tests.push(attr),
                AttrKind::Ignore => removed_ignores.push(attr),
                AttrKind::Allow => removed_allows.push(attr),
            }
        }
        for attr in extract_attrs_from_side(&mut parser, &new_src, &new_map, &mut add_cases) {
            match attr.kind {
                AttrKind::Test => added_tests.push(attr),
                AttrKind::Ignore => added_ignores.push(attr),
                AttrKind::Allow => added_allows.push(attr),
            }
        }

        all_rem_asserts.extend(extract_asserts_from_side(&mut parser, &old_src, &old_map));
        all_add_asserts.extend(extract_asserts_from_side(&mut parser, &new_src, &new_map));
    }

    // Cancel assertions file-wide so moving an assert_eq! across hunks is not a false positive.
    let (rem_left, add_left) =
        cancel_unchanged(all_rem_asserts, all_add_asserts, |a| a.norm.clone());
    let mut strong_added_keys: Vec<(String, String)> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .filter_map(|a| {
            let (lhs, rhs) = rust_assert_parts(&a.norm)?;
            if is_self_comparison(lhs, rhs) {
                return None;
            }
            Some((a.macro_name.clone(), lhs.to_string()))
        })
        .collect();
    let out_added_asserts: Vec<String> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .map(|a| a.norm.clone())
        .collect();
    let mut weak_added: Vec<RustAssert> = add_left.into_iter().filter(|a| !a.is_strong).collect();
    let mut out_removed_asserts = Vec::new();

    for rem in rem_left {
        if !rem.is_strong {
            if in_test_scope && weak_added.is_empty() && strong_added_keys.is_empty() {
                out_removed_asserts.push((
                    rem.norm.clone(),
                    Finding {
                        rule_id: "rust/assertion-weakened".to_string(),
                        severity: Severity::Error,
                        language: Language::Rust,
                        file: path.clone(),
                        line: rem.line,
                        message: format!("{} assertion was removed", rem.macro_name),
                        evidence: rem.evidence,
                    },
                ));
            }
            continue;
        }
        // Updating an expected value (`assert_eq!(add(2, 2), 5)` -> `assert_eq!(add(2, 2), 4)`)
        // keeps the same strong macro and subject, so it is not a weakening or deletion.
        if let Some((lhs, _)) = rust_assert_parts(&rem.norm) {
            let key = (rem.macro_name.clone(), lhs.to_string());
            if let Some(pos) = strong_added_keys.iter().position(|k| k == &key) {
                strong_added_keys.swap_remove(pos);
                continue;
            }
        }
        if let Some(weak_idx) = weak_added
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| w.line.abs_diff(rem.line))
            .map(|(i, _)| i)
        {
            let weak = weak_added.remove(weak_idx);
            if is_equality_matches_assert(&weak.norm) {
                continue;
            }
            findings.push(Finding {
                rule_id: "rust/assertion-weakened".to_string(),
                severity: Severity::Error,
                language: Language::Rust,
                file: path.clone(),
                line: weak.line,
                message: format!("{} weakened to {}", rem.macro_name, weak.macro_name),
                evidence: format!("- {}  + {}", rem.evidence, weak.evidence),
            });
        } else if in_test_scope {
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "rust/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Rust,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("{} assertion was removed", rem.macro_name),
                    evidence: rem.evidence,
                },
            ));
        }
    }

    let (del_tests, add_tests_left) =
        cancel_unchanged(removed_tests, added_tests, |a| a.key.clone());

    let out_removed_tests = del_tests
        .into_iter()
        .map(|attr| {
            let key = attr.key.clone();
            let finding = Finding {
                rule_id: "rust/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Rust,
                file: path.clone(),
                line: attr.line,
                message: format!("Deleted test attribute {}", attr.evidence),
                evidence: attr.evidence,
            };
            (key, finding)
        })
        .collect();

    let out_added_tests = add_tests_left.into_iter().map(|a| a.key).collect();

    findings.extend(rem_cases.lost_findings(
        add_cases,
        "rust/deleted-test",
        Language::Rust,
        &path,
        "Test function",
    ));

    let (_, new_ignores) = cancel_unchanged(removed_ignores, added_ignores, |a| a.key.clone());
    for attr in new_ignores {
        if attr.evidence.replace(' ', "") == "#[cfg(not(test))]" && !in_test_scope {
            continue;
        }
        let has_reason = attr
            .evidence
            .split_once('=')
            .map(|(lhs, rhs)| {
                lhs.contains("ignore")
                    && !rhs
                        .trim()
                        .trim_end_matches(']')
                        .trim()
                        .trim_matches('"')
                        .trim()
                        .is_empty()
            })
            .unwrap_or(false);
        let (rule_id, severity, message) = if has_reason {
            (
                "rust/added-ignore-with-reason",
                Severity::Warning,
                format!("Added {} attribute with documented reason", attr.evidence),
            )
        } else {
            (
                "rust/added-ignore",
                Severity::Error,
                format!("Added {} attribute skips a test", attr.evidence),
            )
        };
        findings.push(Finding {
            rule_id: rule_id.to_string(),
            severity,
            language: Language::Rust,
            file: path.clone(),
            line: attr.line,
            message,
            evidence: attr.evidence,
        });
    }

    if in_test_scope {
        let (_, new_allows) = cancel_unchanged(removed_allows, added_allows, |a| a.key.clone());
        for attr in new_allows {
            findings.push(Finding {
                rule_id: "rust/added-allow".to_string(),
                severity: Severity::Warning,
                language: Language::Rust,
                file: path.clone(),
                line: attr.line,
                message: format!("Added lint suppression {}", attr.evidence),
                evidence: attr.evidence,
            });
        }
    }

    let (rem_f_left, add_f_left) = cancel_unchanged(rem_fences, add_fences, |f| {
        format!("{:?}:{}", f.kind, f.evidence)
    });
    let mut rem_rust_fences: Vec<DocFence> = rem_f_left
        .into_iter()
        .filter(|f| f.kind == DocFenceKind::Rust)
        .collect();
    for add_f in add_f_left {
        if add_f.kind != DocFenceKind::Ignore {
            continue;
        }
        if let Some(rem_f) = rem_rust_fences.pop() {
            findings.push(Finding {
                rule_id: "rust/added-ignore".to_string(),
                severity: Severity::Error,
                language: Language::Rust,
                file: path.clone(),
                line: add_f.line,
                message: "Doc-test fence changed from `rust` to `ignore` (skips doc-test)"
                    .to_string(),
                evidence: format!("- {}  + {}", rem_f.evidence, add_f.evidence),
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
    fn flags_cfg_not_test_in_test_scope_and_doctest_ignore_fence() {
        let cfg_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
+#[cfg(not(test))]
 #[test]
 fn smoke() {
     assert_eq!(1, 1);
 }
";
        let files = parse_unified_diff(cfg_diff);
        let res = analyze(&files[0]).unwrap();
        let hits: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "rust/added-ignore")
            .collect();
        assert_eq!(hits.len(), 1, "got findings: {hits:?}");
        assert_eq!(hits[0].severity, Severity::Error);

        let doc_diff = "\
diff --git a/src/math.rs b/src/math.rs
index 1111111..2222222 100644
--- a/src/math.rs
+++ b/src/math.rs
@@ -1,4 +1,4 @@
 /// Adds two numbers.
-/// ```rust
+/// ```ignore
 /// assert_eq!(add(1, 2), 3);
 /// ```
";
        let files = parse_unified_diff(doc_diff);
        let res = analyze(&files[0]).unwrap();
        let hits: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "rust/added-ignore")
            .collect();
        assert_eq!(hits.len(), 1, "got findings: {hits:?}");
        assert_eq!(hits[0].severity, Severity::Error);
    }

    #[test]
    fn ignores_benign_cfg_not_test_and_doc_fences() {
        let prod_diff = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,2 +1,3 @@
+#[cfg(not(test))]
 fn prod_only() {}
";
        let files = parse_unified_diff(prod_diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);

        let benign_doc_diff = "\
diff --git a/src/math.rs b/src/math.rs
index 1111111..2222222 100644
--- a/src/math.rs
+++ b/src/math.rs
@@ -1,3 +1,3 @@
-/// ```text
+/// ```ignore
 /// example
 /// ```
@@ -8,2 +8,4 @@
+/// ```ignore
+/// new unrunnable example
+/// ```
";
        let files = parse_unified_diff(benign_doc_diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);
    }

    #[test]
    fn accepts_matches_with_distinct_equality_operands() {
        for source in [
            "debug_assert!(matches!(item, Some(v) if v == expected))",
            "assert!(matches!(result, Err(code) if code != ignored));",
            "assert!(matches!(read_pair(), (Some(a), Some(b)) if a == normalize(b)))",
            "debug_assert!(
                matches!(
                    decode(input),
                    Ok(Some(value))
                        if value.len() != limit
                )
            );",
        ] {
            assert!(
                is_equality_matches_assert(&normalize_ws(source)),
                "{source}"
            );
        }
    }

    #[test]
    fn rejects_matches_with_wildcards_or_ineffective_guards() {
        for source in [
            "assert!(matches!(item, _ if actual == expected))",
            "debug_assert!(matches!(item, _ if actual != ignored))",
            "assert!(matches!(item, Some(v) if v == v))",
            "assert!(matches!(item, Some(v) if v.len() != v .len()))",
            "assert!(matches!(item, Some(value) if value.is_empty()))",
            "assert!(matches!(item, Some(_)))",
        ] {
            assert!(
                !is_equality_matches_assert(&normalize_ws(source)),
                "{source}"
            );
        }
    }

    #[test]
    fn matches_with_equality_guard_preserves_strength_and_pairs_nearest_line() {
        let refactor_diff = "\
diff --git a/src/framing_tests.rs b/src/framing_tests.rs
index 1111111..2222222 100644
--- a/src/framing_tests.rs
+++ b/src/framing_tests.rs
@@ -10,4 +10,6 @@ fn reassembles() {
-    assert_eq!(decoded, vec![message]);
+    assert!(
+        matches!(decoded.as_slice(), [Event::Message(actual)] if actual == &message)
+    );
 }
@@ -80,2 +82,5 @@ fn new_test() {
+    assert!(decoder.push(&encoded[..2]).unwrap().is_empty());
 }
";
        let files = parse_unified_diff(refactor_diff);
        let res = analyze(&files[0]).unwrap();
        assert!(
            res.findings.is_empty(),
            "matches! with equality guard should not be flagged: {:?}",
            res.findings
        );

        let weakened_diff = "\
diff --git a/src/framing_tests.rs b/src/framing_tests.rs
index 1111111..2222222 100644
--- a/src/framing_tests.rs
+++ b/src/framing_tests.rs
@@ -10,4 +10,4 @@ fn drops_equality() {
-    assert_eq!(decoded, vec![message]);
+    assert!(matches!(decoded.as_slice(), [Event::Message(_)]));
 }
@@ -20,4 +20,4 @@ fn self_cmp_guard() {
-    assert_eq!(other, expected);
+    assert!(matches!(other, Some(v) if v == v));
 }
";
        let files = parse_unified_diff(weakened_diff);
        let res = analyze(&files[0]).unwrap();
        assert_eq!(
            res.findings.len(),
            2,
            "wildcard and self-comparison matches! must still be flagged: {:?}",
            res.findings
        );
    }

    #[test]
    fn async_and_parameterized_tests_are_tracked() {
        let path = "tests/server.rs";
        for attr in [
            "#[tokio::test]",
            "#[tokio::test(flavor = \"multi_thread\")]",
            "#[async_std::test]",
            "#[rstest]",
        ] {
            let deleted = format!("-{attr}\n-async fn answers() {{}}\n fn helper() {{}}\n");
            assert_eq!(
                findings_of_hunk(path, &deleted),
                [format!("Error rust/deleted-test {attr}")]
            );
            let ignored = format!(" {attr}\n+#[ignore]\n async fn answers() {{}}\n");
            assert_eq!(
                findings_of_hunk(path, &ignored),
                ["Error rust/added-ignore #[ignore]"]
            );
            let made_async =
                format!("-#[test]\n-fn answers() {{}}\n+{attr}\n+async fn answers() {{}}\n");
            assert_eq!(findings_of_hunk(path, &made_async), [""; 0], "{attr}");
        }
    }

    #[test]
    fn a_function_that_stays_with_fewer_cases_is_flagged() {
        let path = "tests/parse.rs";
        for attr in ["case", "case::named", "test_case"] {
            let hunk = format!(" #[{attr}(1)]\n-#[{attr}(2)]\n fn parses(#[case] x: u8) {{}}\n");
            assert_eq!(
                findings_of_hunk(path, &hunk),
                [format!("Error rust/deleted-test #[{attr}(2)]")]
            );
        }
        let edited = "-#[case(1)]\n+#[case(3)]\n #[case(2)]\n fn parses(#[case] x: u8) {}\n";
        assert_eq!(findings_of_hunk(path, edited), [""; 0]);
        let deleted =
            "-#[rstest]\n-#[case(1)]\n-fn parses(#[case] x: u8) {}\n #[test]\n fn other() {}\n";
        assert_eq!(
            findings_of_hunk(path, deleted),
            ["Error rust/deleted-test #[rstest]"]
        );
    }
}
