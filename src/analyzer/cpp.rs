use anyhow::{Context, Result};
use tree_sitter::Parser;

use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct CppTest {
    line: usize,
    evidence: String,
    /// Display key including the macro name (e.g., `TEST_P(TagTest,Check)`).
    base_key: String,
    /// Macro-independent `(Suite,Name)` key (with `DISABLED_` stripped) so renaming
    /// `TEST(A, B)` to `TEST(A, DISABLED_B)` or migrating `TEST_P(A, B)` to `PB_TEST(A, B)`
    /// cancels cleanly instead of false-positiving as a deleted test.
    match_key: String,
    is_disabled: bool,
}

#[derive(Debug, Clone)]
struct CppSkip {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct CppAssert {
    macro_name: String,
    is_strong: bool,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_cpp::LANGUAGE.into())
        .context("failed to load C++ tree-sitter grammar")?;
    Ok(parser)
}

fn is_gtest_macro(name: &str) -> bool {
    matches!(
        name,
        "TEST" | "TEST_F" | "TEST_P" | "TYPED_TEST" | "TYPED_TEST_P"
    )
}

fn is_gtest_wrapper_macro(name: &str) -> bool {
    name.ends_with("_TEST")
        || name.ends_with("_TEST_F")
        || name.ends_with("_TEST_P")
        || name.ends_with("_TYPED_TEST")
        || name.ends_with("_TYPED_TEST_P")
}

fn is_strong_assert_macro(name: &str) -> bool {
    matches!(
        name,
        "EXPECT_EQ"
            | "ASSERT_EQ"
            | "EXPECT_NE"
            | "ASSERT_NE"
            | "EXPECT_STREQ"
            | "ASSERT_STREQ"
            | "EXPECT_STRNE"
            | "ASSERT_STRNE"
            | "EXPECT_STRCASEEQ"
            | "ASSERT_STRCASEEQ"
            | "EXPECT_STRCASENE"
            | "ASSERT_STRCASENE"
            | "EXPECT_LT"
            | "ASSERT_LT"
            | "EXPECT_LE"
            | "ASSERT_LE"
            | "EXPECT_GT"
            | "ASSERT_GT"
            | "EXPECT_GE"
            | "ASSERT_GE"
            | "EXPECT_THAT"
            | "ASSERT_THAT"
            | "EXPECT_NEAR"
            | "ASSERT_NEAR"
            | "EXPECT_FLOAT_EQ"
            | "ASSERT_FLOAT_EQ"
            | "EXPECT_DOUBLE_EQ"
            | "ASSERT_DOUBLE_EQ"
            | "EXPECT_THROW"
            | "ASSERT_THROW"
            | "EXPECT_NO_THROW"
            | "ASSERT_NO_THROW"
            | "EXPECT_ANY_THROW"
            | "ASSERT_ANY_THROW"
            | "EXPECT_OK"
            | "ASSERT_OK"
    )
}

fn is_weak_assert_macro(name: &str) -> bool {
    matches!(
        name,
        "EXPECT_TRUE" | "ASSERT_TRUE" | "EXPECT_FALSE" | "ASSERT_FALSE"
    )
}

/// Extract `(suite, test_name)` from a normalized `TEST*(Suite, Name)` call header.
fn parse_gtest_args(text: &str) -> Option<(String, String)> {
    let (_, rest) = text.split_once('(')?;
    let (args_part, _) = rest.split_once(')')?;
    let mut parts = args_part.splitn(2, ',');
    let suite = parts.next()?.trim().to_string();
    let name = parts.next()?.trim().to_string();
    if suite.is_empty() || name.is_empty() {
        return None;
    }
    Some((suite, name))
}

/// Canonical comparison key that ignores clang-format whitespace around `.`, `(`, `)`, `<`, `>`,
/// and pointer/ref tokens so pure reformatting never triggers false positives.
fn cpp_cmp_key(norm: &str) -> String {
    let mut out = String::with_capacity(norm.len());
    let bytes = norm.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b' ' {
            let prev = out.bytes().last().unwrap_or(0);
            let next = bytes.get(i + 1).copied().unwrap_or(0);
            let punct = |c: u8| {
                matches!(
                    c,
                    b'.' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b',' | b'*' | b'&' | b':'
                )
            };
            if punct(prev) || punct(next) {
                continue;
            }
        }
        out.push(b as char);
    }
    out
}

/// Extract the first argument `(lhs)` and second argument `(rhs)` of a binary macro call.
fn binary_macro_parts(norm: &str) -> Option<(&str, &str)> {
    let (_, rest) = norm.split_once('(')?;
    let rest = rest.strip_suffix(')').or_else(|| rest.strip_suffix(");"))?;
    let mut depth = 0usize;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                return Some((rest[..idx].trim(), rest[idx + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn extract_from_side(
    parser: &mut Parser,
    snippet: &str,
    line_map: &[(usize, bool)],
) -> (Vec<CppTest>, Vec<CppSkip>, Vec<CppAssert>) {
    let mut tests = Vec::new();
    let mut skips = Vec::new();
    let mut asserts = Vec::new();

    if snippet.trim().is_empty() {
        return (tests, skips, asserts);
    }
    let Some(tree) = parser.parse(snippet, None) else {
        return (tests, skips, asserts);
    };

    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "string_literal"
            || kind == "raw_string_literal"
            || kind == "char_literal"
            || kind == "comment"
        {
            continue;
        }
        if kind == "function_declarator" {
            if let Some(decl_node) = node.child_by_field_name("declarator") {
                if let Ok(raw_name) = decl_node.utf8_text(snippet.as_bytes()) {
                    let name = raw_name.trim();
                    if is_gtest_macro(name) || is_gtest_wrapper_macro(name) {
                        if let Some(line_no) = touches_changed(
                            node.start_position().row,
                            node.end_position().row,
                            line_map,
                            0,
                        ) {
                            let raw_text = node.utf8_text(snippet.as_bytes()).unwrap_or("").trim();
                            let norm = normalize_ws(raw_text);
                            if let Some((suite, test_name)) = parse_gtest_args(&norm) {
                                let is_disabled = suite.starts_with("DISABLED_")
                                    || test_name.starts_with("DISABLED_");
                                let clean_suite = suite.strip_prefix("DISABLED_").unwrap_or(&suite);
                                let clean_name =
                                    test_name.strip_prefix("DISABLED_").unwrap_or(&test_name);
                                let base_key = format!("{name}({clean_suite},{clean_name})");
                                let match_key = format!("({clean_suite},{clean_name})");
                                if is_disabled {
                                    skips.push(CppSkip {
                                        line: line_no,
                                        key: format!("{name}({suite},{test_name})"),
                                        evidence: norm.clone(),
                                    });
                                }
                                tests.push(CppTest {
                                    line: line_no,
                                    evidence: norm,
                                    base_key,
                                    match_key,
                                    is_disabled,
                                });
                            }
                        }
                        continue;
                    }
                }
            }
        }
        if kind == "call_expression" {
            if let Some(func_node) = node.child_by_field_name("function") {
                if let Ok(raw_name) = func_node.utf8_text(snippet.as_bytes()) {
                    let name = raw_name.trim();
                    if name == "GTEST_SKIP" {
                        if let Some(line_no) = touches_changed(
                            node.start_position().row,
                            node.end_position().row,
                            line_map,
                            0,
                        ) {
                            let ev = normalize_ws(
                                node.utf8_text(snippet.as_bytes()).unwrap_or("GTEST_SKIP()"),
                            );
                            skips.push(CppSkip {
                                line: line_no,
                                key: ev.clone(),
                                evidence: ev,
                            });
                        }
                        continue;
                    }
                    let is_strong = is_strong_assert_macro(name);
                    let is_weak = is_weak_assert_macro(name);
                    if is_strong || is_weak {
                        if let Some(line_no) = touches_changed(
                            node.start_position().row,
                            node.end_position().row,
                            line_map,
                            0,
                        ) {
                            let raw_text = node.utf8_text(snippet.as_bytes()).unwrap_or("").trim();
                            let norm = normalize_ws(raw_text);
                            asserts.push(CppAssert {
                                macro_name: name.to_string(),
                                is_strong,
                                line: line_no,
                                evidence: norm.clone(),
                                norm,
                            });
                        }
                        continue;
                    }
                }
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    (tests, skips, asserts)
}

pub fn analyze(file: &FileDiff) -> Result<FileAnalysis> {
    let path = file.path();
    if !is_test_path(path) {
        return Ok(FileAnalysis::empty());
    }

    let mut parser = new_parser()?;
    let mut rem_tests = Vec::new();
    let mut add_tests = Vec::new();
    let mut rem_skips = Vec::new();
    let mut add_skips = Vec::new();
    let mut rem_asserts = Vec::new();
    let mut add_asserts = Vec::new();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        let (rt, rs, ra) = extract_from_side(&mut parser, &old_src, &old_map);
        let (at, as_, aa) = extract_from_side(&mut parser, &new_src, &new_map);

        rem_tests.extend(rt);
        add_tests.extend(at);
        rem_skips.extend(rs);
        add_skips.extend(as_);
        rem_asserts.extend(ra);
        add_asserts.extend(aa);
    }

    let mut findings = Vec::new();

    // 1. Deleted GoogleTest cases (suppressing renames to DISABLED_* or custom *_TEST wrappers).
    let (del_tests, add_tests_left) =
        cancel_unchanged(rem_tests, add_tests, |t| t.match_key.clone());
    let mut out_removed_tests = Vec::new();
    for t in del_tests {
        if t.is_disabled {
            continue;
        }
        out_removed_tests.push((
            t.base_key.clone(),
            Finding {
                rule_id: "cpp/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Cpp,
                file: path.to_string(),
                line: t.line,
                message: format!("Deleted GoogleTest case `{}`", t.base_key),
                evidence: t.evidence,
            },
        ));
    }
    let out_added_tests = add_tests_left.into_iter().map(|t| t.base_key).collect();

    // 2. Added GTEST_SKIP() or DISABLED_ test prefix.
    let (_, new_skips) = cancel_unchanged(rem_skips, add_skips, |s| s.key.clone());
    for s in new_skips {
        findings.push(Finding {
            rule_id: "cpp/added-skip".to_string(),
            severity: Severity::Error,
            language: Language::Cpp,
            file: path.to_string(),
            line: s.line,
            message: format!("Added GoogleTest skip `{}`", s.evidence),
            evidence: s.evidence,
        });
    }

    // 3. Removed or weakened GoogleTest assertions.
    let (rem_left, add_left) = cancel_unchanged(rem_asserts, add_asserts, |a| cpp_cmp_key(&a.norm));
    let mut strong_added_sides: Vec<(String, String, String)> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .filter_map(|a| {
            let (lhs, rhs) = binary_macro_parts(&a.norm)?;
            if is_self_comparison(lhs, rhs) {
                return None;
            }
            Some((a.macro_name.clone(), cpp_cmp_key(lhs), cpp_cmp_key(rhs)))
        })
        .collect();
    let out_added_asserts: Vec<String> = add_left
        .iter()
        .filter(|a| a.is_strong)
        .map(|a| cpp_cmp_key(&a.norm))
        .collect();
    let mut weak_added: Vec<CppAssert> = add_left.into_iter().filter(|a| !a.is_strong).collect();
    let mut out_removed_asserts = Vec::new();

    for rem in rem_left {
        if !rem.is_strong {
            if weak_added.is_empty() && strong_added_sides.is_empty() {
                out_removed_asserts.push((
                    cpp_cmp_key(&rem.norm),
                    Finding {
                        rule_id: "cpp/assertion-weakened".to_string(),
                        severity: Severity::Error,
                        language: Language::Cpp,
                        file: path.to_string(),
                        line: rem.line,
                        message: format!("GoogleTest assertion `{}` was removed", rem.macro_name),
                        evidence: rem.evidence,
                    },
                ));
            }
            continue;
        }
        // GoogleTest binary macros use (expected, actual), so match either unchanged side
        // (ignoring pure literal updates) when the same strong macro is retained.
        if let Some((lhs, rhs)) = binary_macro_parts(&rem.norm) {
            let lk = cpp_cmp_key(lhs);
            let rk = cpp_cmp_key(rhs);
            let is_trivial = |s: &str| {
                s.starts_with('"')
                    || s.starts_with('\'')
                    || s.parse::<f64>().is_ok()
                    || matches!(s, "true" | "false" | "nullptr" | "NULL")
            };
            if let Some(pos) = strong_added_sides.iter().position(|(m, al, ar)| {
                m == &rem.macro_name
                    && ((!is_trivial(&lk) && (al == &lk || ar == &lk))
                        || (!is_trivial(&rk) && (al == &rk || ar == &rk)))
            }) {
                strong_added_sides.swap_remove(pos);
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
            findings.push(Finding {
                rule_id: "cpp/assertion-weakened".to_string(),
                severity: Severity::Error,
                language: Language::Cpp,
                file: path.to_string(),
                line: weak.line,
                message: format!(
                    "GoogleTest `{}` weakened to `{}`",
                    rem.macro_name, weak.macro_name
                ),
                evidence: format!("- {}  + {}", rem.evidence, weak.evidence),
            });
        } else {
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "cpp/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Cpp,
                    file: path.to_string(),
                    line: rem.line,
                    message: format!("GoogleTest assertion `{}` was removed", rem.macro_name),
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
    fn catches_gtest_skip_disabled_deleted_and_weakened_assert() {
        let diff = "\
diff --git a/src/auth_test.cc b/src/auth_test.cc
index 1111111..2222222 100644
--- a/src/auth_test.cc
+++ b/src/auth_test.cc
@@ -1,10 +1,12 @@
-TEST(AuthTest, RejectsBadToken) {
-  EXPECT_EQ(Validate(\"bad\"), false);
+TEST(AuthTest, DISABLED_RejectsBadToken) {
+  EXPECT_TRUE(true);
 }
 TEST_F(AuthFixture, Scope) {
+  GTEST_SKIP() << \"flaky\";
   ASSERT_EQ(Check(), 1);
 }
-TEST(AuthTest, DeletedCase) {
-  EXPECT_EQ(1, 2);
-}
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        let skips: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "cpp/added-skip")
            .collect();
        assert_eq!(skips.len(), 2, "expected 2 skips: {:?}", res.findings);
        let weakened: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "cpp/assertion-weakened")
            .collect();
        assert_eq!(
            weakened.len(),
            1,
            "expected 1 weakened assert: {:?}",
            res.findings
        );
        let deleted: Vec<_> = res
            .removed_tests
            .iter()
            .filter(|(_, f)| f.rule_id == "cpp/deleted-test")
            .collect();
        assert_eq!(
            deleted.len(),
            1,
            "expected only DeletedCase (not DISABLED_ rename): {:?}",
            res.removed_tests
        );
    }

    #[test]
    fn ignores_comments_strings_and_expected_value_updates() {
        let diff = "\
diff --git a/src/math_test.cpp b/src/math_test.cpp
index 1111111..2222222 100644
--- a/src/math_test.cpp
+++ b/src/math_test.cpp
@@ -1,6 +1,7 @@
 TEST(MathTest, Adds) {
-  EXPECT_EQ(Add(2, 2), 5);
+  EXPECT_EQ(Add(2, 2), 4);
+  // GTEST_SKIP();
+  const char* msg = \"EXPECT_EQ(a, b) DISABLED_foo\";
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

    #[test]
    fn custom_wrapper_macro_migration_cancels_deleted_test_but_keeps_real_deletes() {
        let diff = "\
diff --git a/conformance/binary_wireformat_test.cc b/conformance/binary_wireformat_test.cc
index 1111111..2222222 100644
--- a/conformance/binary_wireformat_test.cc
+++ b/conformance/binary_wireformat_test.cc
@@ -1,9 +1,6 @@
-TEST_P(TagTest, Check) {
+PB_TEST(TagTest, Check) {
   EXPECT_EQ(1, 1);
 }
-TEST_F(LengthPrefixedTest, Nested) {
+PB_TEST_F(LengthPrefixedTest, Nested) {
   EXPECT_EQ(2, 2);
 }
-TEST_P(VarintTest, Removed) {
-  EXPECT_EQ(3, 3);
-}
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got findings: {:?}", res.findings);
        assert_eq!(res.removed_tests.len(), 1, "got: {:?}", res.removed_tests);
        assert_eq!(res.removed_tests[0].0, "TEST_P(VarintTest,Removed)");
    }

    #[test]
    fn catches_typed_test_and_test_p_deletes_and_disabled_prefix() {
        let diff = "\
diff --git a/src/codec_test.cc b/src/codec_test.cc
index 1111111..2222222 100644
--- a/src/codec_test.cc
+++ b/src/codec_test.cc
@@ -1,12 +1,9 @@
-TEST_P(CodecParamTest, RoundTrip) {
-  EXPECT_EQ(Decode(Encode(x)), x);
+TEST_P(CodecParamTest, DISABLED_RoundTrip) {
+  EXPECT_EQ(Decode(Encode(x)), x);
 }
-TYPED_TEST(CodecTypedTest, EmptyInput) {
-  EXPECT_EQ(Decode(\"\"), 0);
-}
 TEST_P(CodecParamTest, SkippedCase) {
+  GTEST_SKIP() << \"pending fixture\";
   EXPECT_EQ(1, 1);
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        let skips: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "cpp/added-skip")
            .collect();
        assert_eq!(
            skips.len(),
            2,
            "expected DISABLED_ and GTEST_SKIP: {skips:?}"
        );
        assert_eq!(
            res.removed_tests.len(),
            1,
            "expected only TYPED_TEST delete (not DISABLED_ rename): {:?}",
            res.removed_tests
        );
        assert_eq!(
            res.removed_tests[0].0,
            "TYPED_TEST(CodecTypedTest,EmptyInput)"
        );
    }

    #[test]
    fn catch2_skip_comment_and_string_do_not_false_positive() {
        let diff = "\
diff --git a/tests/parser_test.cpp b/tests/parser_test.cpp
index 1111111..2222222 100644
--- a/tests/parser_test.cpp
+++ b/tests/parser_test.cpp
@@ -1,5 +1,7 @@
 TEST_CASE(\"parses tokens\") {
+  // SKIP(\"ignored comment\");
+  const char* msg = \"SKIP(\\\"not a skip\\\")\";
   REQUIRE(parse(\"a\") == 1);
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert!(res.findings.is_empty(), "got: {:?}", res.findings);
        assert!(res.removed_tests.is_empty(), "got: {:?}", res.removed_tests);
    }

    /// Messages of the `cpp/added-skip` findings of a hunk in a C++ test file.
    fn skip_messages(hunk: &str) -> Vec<String> {
        let count = |mark| hunk.lines().filter(|l| !l.starts_with(mark)).count();
        let diff = format!(
            "diff --git a/tests/parser_test.cpp b/tests/parser_test.cpp\n--- a/tests/parser_test.cpp\n+++ b/tests/parser_test.cpp\n@@ -1,{} +1,{} @@\n{hunk}",
            count('+'),
            count('-')
        );
        analyze(&parse_unified_diff(&diff)[0])
            .unwrap()
            .findings
            .into_iter()
            .filter(|f| f.rule_id == "cpp/added-skip")
            .map(|f| f.message)
            .collect()
    }

    #[test]
    fn catches_catch2_tags_and_doctest_skip() {
        for (header, message) in [
            (
                "+TEST_CASE(\"a\", \"[parser][!hide]\") {",
                "Added Catch2 hidden-test tag `TEST_CASE(\"a\", \"[parser][!hide]\")`",
            ),
            (
                "-TEST_CASE(\"a\", \"[parser]\") {\n+TEST_CASE(\"a\", \"[parser][.]\") {",
                "Added Catch2 hidden-test tag `TEST_CASE(\"a\", \"[parser][.]\")`",
            ),
            (
                "-TEST_CASE(\"a\", \"[parser]\") {\n+TEST_CASE(\"a\", \"[.parser]\") {",
                "Added Catch2 hidden-test tag `TEST_CASE(\"a\", \"[.parser]\")`",
            ),
            (
                " TEST_CASE_METHOD(Fix,\n                  \"a\",\n-                 \"[parser]\") {\n+                 \"[parser]\"\n+                 \"[!ShouldFail]\") {",
                "Added Catch2 should-fail tag `TEST_CASE_METHOD(Fix, \"a\", \"[parser]\" \"[!ShouldFail]\")`",
            ),
            (
                "+TEMPLATE_TEST_CASE(\"a\", \"[.]\", int, std::string) {",
                "Added Catch2 hidden-test tag `TEMPLATE_TEST_CASE(\"a\", \"[.]\", int, std::string)`",
            ),
            (
                "-TEST_CASE(\"a\") {\n+TEST_CASE(\"a\" * doctest::skip()) {",
                "Added doctest skip `doctest::skip()`",
            ),
            (
                " TEST_CASE(\"a\"\n+          * doctest::skip(true)\n           * doctest::timeout(5)) {",
                "Added doctest skip `doctest::skip(true)`",
            ),
            (
                "+TEST_CASE_TEMPLATE(\"a\" * doctest::skip(), T, int, float) {",
                "Added doctest skip `doctest::skip()`",
            ),
        ] {
            let hunk = format!("{header}\n   CHECK(parse(\"a\") == 1);\n }}\n");
            assert_eq!(skip_messages(&hunk), [message], "{header}");
        }
    }

    #[test]
    fn ignores_catch2_and_doctest_headers_that_mask_nothing_new() {
        for header in [
            "+TEST_CASE(\"reads [.] and [!hide]\", \"[parser]\") {",
            "+TEST_CASE(\"a\", \"[parser][v1.2][!mayfail]\") {",
            "-TEST_CASE(\"a\", \"[parser][!hide]\") {\n+TEST_CASE(\"b\", \"[.][parser]\") {",
            " TEST_CASE(\"a\",\n-          \"[.]\"\n+          \"[parser]\"\n           \"[.]\") {",
            "-TEST_CASE(\"a\", \"[.]\") {\n+TEST_CASE(\"a\") {",
            "+TEST_CASE(\"a\" * doctest::skip(false)) {",
            "-TEST_CASE(\"a\" * doctest::skip()) {\n+TEST_CASE(\"b\" * doctest::skip()) {",
            "+TEST_CASE(\"a\" * doctest::description(\"doctest::skip()\")) {",
        ] {
            let hunk = format!("{header}\n   CHECK(parse(\"a\") == 1);\n }}\n");
            let hits = skip_messages(&hunk);
            assert!(hits.is_empty(), "{header}: {hits:?}");
        }
    }

    #[test]
    fn friend_test_and_suite_instantiations_are_no_test_cases() {
        for line in [
            "  FRIEND_TEST(ParserTest, ReadsTokens);",
            "  FRIEND_TEST(ParserTest, DISABLED_ReadsTokens);",
            "INSTANTIATE_TEST_SUITE_P(All, ParserTest, ::testing::Values(1, 2));",
            "INSTANTIATE_TYPED_TEST_SUITE_P(My, ParserTest, ParserTypes);",
            "TYPED_TEST_SUITE(ParserTest, ParserTypes);",
            "REGISTER_TYPED_TEST_SUITE_P(ParserTest, ReadsTokens, Fails);",
        ] {
            for (open, close) in [("", ""), (" class Parser {\n", " };\n")] {
                for mark in ['-', '+'] {
                    let diff = format!(
                        "diff --git a/src/parser_test.cc b/src/parser_test.cc\n--- a/src/parser_test.cc\n+++ b/src/parser_test.cc\n@@ -1,5 +1,5 @@\n{open}{mark}{line}\n{close}"
                    );
                    let res = analyze(&parse_unified_diff(&diff)[0]).unwrap();
                    assert!(res.findings.is_empty(), "{diff}: {:?}", res.findings);
                    assert!(
                        res.removed_tests.is_empty(),
                        "{diff}: {:?}",
                        res.removed_tests
                    );
                    assert!(res.added_tests.is_empty(), "{diff}: {:?}", res.added_tests);
                }
            }
        }
    }
}
