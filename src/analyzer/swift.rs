use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::{
    build_hunk_side, cancel_unchanged, is_self_comparison, is_test_path, normalize_ws,
    touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct SwiftItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct SwiftAssert {
    callee: String,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser() -> Result<Parser> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_swift::LANGUAGE.into())
        .context("failed to load Swift tree-sitter grammar")?;
    Ok(parser)
}

pub fn is_swift_test_file(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    is_test_path(path)
        || lower.contains("/tests/")
        || lower.starts_with("tests/")
        || filename.ends_with("test.swift")
        || filename.ends_with("tests.swift")
        || filename.ends_with("spec.swift")
}

fn node_text<'a>(node: Node<'a>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn is_swift_assertion_call(callee: &str) -> bool {
    let short = callee.rsplit('.').next().unwrap_or(callee);
    matches!(
        short,
        "XCTAssert"
            | "XCTAssertEqual"
            | "XCTAssertNotEqual"
            | "XCTAssertIdentical"
            | "XCTAssertNotIdentical"
            | "XCTAssertTrue"
            | "XCTAssertFalse"
            | "XCTAssertNil"
            | "XCTAssertNotNil"
            | "XCTAssertGreaterThan"
            | "XCTAssertGreaterThanOrEqual"
            | "XCTAssertLessThan"
            | "XCTAssertLessThanOrEqual"
            | "XCTAssertThrowsError"
            | "XCTAssertNoThrow"
            | "XCTFail"
            | "#expect"
            | "#require"
    )
}

fn is_swift_skip_call(callee: &str) -> bool {
    let short = callee.rsplit('.').next().unwrap_or(callee);
    matches!(
        short,
        "XCTSkip" | "XCTSkipIf" | "XCTSkipUnless" | "withKnownIssue"
    )
}

fn function_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        let txt = node_text(name_node, src).trim();
        if !txt.is_empty() {
            return Some(txt.to_string());
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "simple_identifier" {
            let txt = node_text(child, src).trim();
            if !txt.is_empty() {
                return Some(txt.to_string());
            }
        }
    }
    None
}

fn has_test_attribute(node: Node<'_>, src: &[u8]) -> bool {
    let text = node_text(node, src);
    let head = text.split('{').next().unwrap_or(text);
    head.contains("@Test")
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

fn walk_side(
    node: Node<'_>,
    src: &[u8],
    line_map: &[(usize, bool)],
    in_test_file: bool,
    tests: &mut Vec<SwiftItem>,
    skips: &mut Vec<SwiftItem>,
    asserts: &mut Vec<SwiftAssert>,
) {
    match node.kind() {
        "function_declaration" => {
            if let Some(name) = function_name(node, src) {
                let is_test = name.starts_with("test") || has_test_attribute(node, src);
                if is_test && in_test_file {
                    if let Some(line) = touches_changed(
                        node.start_position().row,
                        node.end_position().row,
                        line_map,
                        0,
                    ) {
                        tests.push(SwiftItem {
                            line,
                            evidence: first_line(node_text(node, src)),
                            key: name,
                        });
                    }
                }
            }
        }
        "call_expression" if in_test_file => {
            if let Some(callee) = call_callee(node, src) {
                if is_swift_skip_call(&callee) {
                    if let Some(line) = touches_changed(
                        node.start_position().row,
                        node.end_position().row,
                        line_map,
                        0,
                    ) {
                        let raw = node_text(node, src);
                        skips.push(SwiftItem {
                            line,
                            evidence: first_line(raw),
                            key: normalize_ws(raw),
                        });
                    }
                } else if is_swift_assertion_call(&callee) {
                    if let Some(line) = touches_changed(
                        node.start_position().row,
                        node.end_position().row,
                        line_map,
                        0,
                    ) {
                        let raw = node_text(node, src);
                        asserts.push(SwiftAssert {
                            callee,
                            line,
                            evidence: first_line(raw),
                            norm: normalize_ws(raw),
                        });
                    }
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_side(child, src, line_map, in_test_file, tests, skips, asserts);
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
    let in_test_file = is_swift_test_file(&path);

    let mut rem_tests = Vec::new();
    let mut add_tests = Vec::new();
    let mut rem_skips = Vec::new();
    let mut add_skips = Vec::new();
    let mut rem_asserts = Vec::new();
    let mut add_asserts = Vec::new();

    for hunk in &file.hunks {
        let (old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);

        if let Some(tree) = parser.parse(&old_src, None) {
            walk_side(
                tree.root_node(),
                old_src.as_bytes(),
                &old_map,
                in_test_file,
                &mut rem_tests,
                &mut rem_skips,
                &mut rem_asserts,
            );
        }
        if let Some(tree) = parser.parse(&new_src, None) {
            walk_side(
                tree.root_node(),
                new_src.as_bytes(),
                &new_map,
                in_test_file,
                &mut add_tests,
                &mut add_skips,
                &mut add_asserts,
            );
        }
    }

    let mut findings = Vec::new();

    let (del_tests, add_tests_left) = cancel_unchanged(rem_tests, add_tests, |t| t.key.clone());
    let out_removed_tests = del_tests
        .into_iter()
        .map(|t| {
            let key = t.key.clone();
            let finding = Finding {
                rule_id: "swift/deleted-test".to_string(),
                severity: Severity::Error,
                language: Language::Swift,
                file: path.clone(),
                line: t.line,
                message: format!("Deleted Swift test function `{}`", t.key),
                evidence: t.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|t| t.key).collect();

    let (_, new_skips) = cancel_unchanged(rem_skips, add_skips, |s| s.key.clone());
    for s in new_skips {
        findings.push(Finding {
            rule_id: "swift/added-skip".to_string(),
            severity: Severity::Error,
            language: Language::Swift,
            file: path.clone(),
            line: s.line,
            message: format!("Added Swift test skip `{}`", s.evidence),
            evidence: s.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem_asserts, add_asserts, |a| a.norm.clone());
    let mut added_eq_sides: Vec<(String, String, String)> = add_a_left
        .iter()
        .filter_map(|a| {
            let short = a.callee.rsplit('.').next().unwrap_or(&a.callee);
            if short == "XCTAssertEqual" {
                let (lhs, rhs) = binary_assert_parts(&a.norm)?;
                if is_self_comparison(lhs, rhs) {
                    return None;
                }
                Some((short.to_string(), lhs.to_string(), rhs.to_string()))
            } else {
                None
            }
        })
        .collect();
    let out_added_asserts = add_a_left.iter().map(|a| a.norm.clone()).collect();
    let mut out_removed_asserts = Vec::new();

    if in_test_file {
        for rem in rem_a_left {
            let short = rem.callee.rsplit('.').next().unwrap_or(&rem.callee);
            if short == "XCTAssertEqual" {
                if let Some((lhs, rhs)) = binary_assert_parts(&rem.norm) {
                    if let Some(pos) = added_eq_sides
                        .iter()
                        .position(|(m, al, ar)| m == short && (al == lhs || ar == rhs))
                    {
                        added_eq_sides.swap_remove(pos);
                        continue;
                    }
                }
            }
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "swift/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Swift,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("Swift test assertion `{}` was removed", rem.callee),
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

    const PATH: &str = "Tests/CalcTests.swift";

    #[test]
    fn a_trait_that_skips_a_test_is_flagged() {
        for (added, severity) in [
            (".disabled()", "Error"),
            (".disabled(\"flaky\")", "Error"),
            (".disabled(if: true)", "Error"),
            (".enabled(if: false)", "Error"),
            (".disabled(if: isCI)", "Warning"),
            ("ConditionTrait.enabled(if: isCI)", "Warning"),
            (".disabled(\"on CI\") { isCI }", "Warning"),
        ] {
            for (attribute, rest) in [
                ("Test", "func adds() {\n"),
                ("Suite", "struct CalcTests {\n"),
            ] {
                for args in [
                    added.to_string(),
                    format!("\"sums\", {added}, .tags(.slow)"),
                ] {
                    let hunk = format!("-@{attribute}\n+@{attribute}({args})\n {rest}");
                    assert_eq!(
                        findings_of_hunk(PATH, &hunk),
                        [format!("{severity} swift/added-skip {added}")],
                        "{hunk}"
                    );
                }
            }
        }
        let hunk = "-    @Test(.disabled(if: isCI))\n+    @Test(.disabled())\n     func adds() {\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error swift/added-skip .disabled()"]
        );
        let hunk =
            "-    @Test(arguments: [1, 2])\n+    @Test(arguments: [])\n     func adds(n: Int) {\n";
        assert_eq!(findings_of_hunk(PATH, hunk), ["Error swift/added-skip []"]);
    }

    #[test]
    fn a_trait_that_skips_nothing_more_is_clean() {
        for (old, new) in [
            ("(.disabled(\"flaky\"))", ""),
            ("(.disabled(\"flaky\"))", "(.disabled(\"see #12\"))"),
            ("(.disabled(if: isCI))", "(.enabled(if: !isCI))"),
            ("", "(.enabled(if: true))"),
            ("", "(.disabled(if: false))"),
            ("", "(.tags(.slow), .timeLimit(.minutes(1)))"),
        ] {
            let hunk = format!("-    @Test{old}\n+    @Test{new}\n     func adds() {{\n");
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn a_function_that_stays_with_fewer_arguments_is_flagged() {
        for (old, new, lost) in [
            ("arguments: [1, 2, 3]", "arguments: [1, 3]", "2"),
            (
                "\"sums\", arguments: [(1, 2), (3, 4)]",
                "\"sums\", arguments: [(1, 2)]",
                "(3, 4)",
            ),
            (
                "arguments: [1, 2], [\"a\", \"b\"]",
                "arguments: [1, 2], [\"b\"]",
                "\"a\"",
            ),
            (
                "arguments: zip([1, 2], [\"a\", \"b\"])",
                "arguments: zip([1], [\"a\"])",
                "2",
            ),
            (
                "arguments: [1, 2] as [Int8]",
                "arguments: [1] as [Int8]",
                "2",
            ),
        ] {
            let hunk = format!("-    @Test({old})\n+    @Test({new})\n     func adds(n: Int) {{\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error swift/deleted-test {lost}")],
                "{hunk}"
            );
        }
        for hunk in [
            // The hunk ends inside the list, starts inside it, or shows both ends.
            "     @Test(arguments: [\n-        1,\n         2,\n         3,\n",
            "         0,\n-        1,\n         2,\n     ])\n     func adds(n: Int) {\n",
            "     @Test(arguments: [\n-        1,\n         2,\n     ])\n     func adds(n: Int) {\n",
        ] {
            assert_eq!(
                findings_of_hunk(PATH, hunk),
                ["Error swift/deleted-test 1"],
                "{hunk}"
            );
        }
    }

    #[test]
    fn edited_and_moved_arguments_are_clean() {
        for (old, new) in [
            ("arguments: [1, 2]", "arguments: [1, 3]"),
            ("arguments: [1, 2]", "arguments: [2, 1, 3]"),
            ("arguments: [1, 2]", "arguments: Calc.samples"),
            ("arguments: [1, 2]", "arguments: 1...9"),
        ] {
            let hunk = format!("-    @Test({old})\n+    @Test({new})\n     func adds(n: Int) {{\n");
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn a_removed_check_is_flagged() {
        for (line, check) in [
            ("let user = try XCTUnwrap(find())", "XCTUnwrap(find())"),
            ("let user = try #require(find())", "#require(find())"),
            ("#expect(add(1, 1) == 2)", "#expect(add(1, 1) == 2)"),
            (
                "#expect(throws: CalcError.self) { try add() }",
                "#expect(throws: CalcError.self) { try add() }",
            ),
        ] {
            let hunk = format!("     func testAdds() throws {{\n-        {line}\n         run()\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error swift/assertion-weakened {check}")]
            );
        }
        for (old, new) in [
            ("XCTUnwrap(find())", "XCTUnwrap(other())"),
            ("XCTAssertEqual(add(), 2)", "XCTAssertNotNil(add())"),
            ("XCTAssertEqual(add(), 2)", "XCTAssertEqual(add(), add())"),
            ("#expect(add() == 2)", "#expect(add() != 3)"),
            ("#expect(add() == 2)", "#expect(add() >= 2)"),
            ("#expect(a == 1 && b == 2)", "#expect(a == 1)"),
        ] {
            let hunk =
                format!("     func testAdds() {{\n-        {old}\n+        {new}\n     }}\n");
            assert_eq!(
                findings_of_hunk(PATH, &hunk),
                [format!("Error swift/assertion-weakened {old}")],
                "{hunk}"
            );
        }
    }

    #[test]
    fn a_check_in_another_form_is_clean() {
        for (old, new) in [
            ("#expect(add() == 2)", "#expect(add() == 3)"),
            ("#expect(add() == 2)", "#expect(2 == add(), \"sum\")"),
            ("XCTAssertEqual(add(1, 1), 2)", "#expect(add(1, 1) == 2)"),
            ("XCTAssertNotEqual(a, b)", "#expect(a != b)"),
            ("XCTAssertGreaterThan(a, b)", "#expect(a > b)"),
            ("XCTAssertTrue(ok)", "#expect(ok)"),
            ("XCTAssertFalse(ok)", "#expect(!ok)"),
            ("XCTAssertNil(user)", "#expect(user == nil)"),
            ("XCTAssertNotNil(user)", "#expect(user != nil)"),
            ("XCTAssertNotNil(user)", "_ = try XCTUnwrap(user)"),
            ("let u = try XCTUnwrap(user)", "let u = try #require(user)"),
            ("XCTAssertNotNil(user)", "XCTAssertEqual(user, admin)"),
        ] {
            let hunk = format!(
                "     func testAdds() throws {{\n-        {old}\n+        {new}\n     }}\n"
            );
            assert_eq!(findings_of_hunk(PATH, &hunk), [""; 0], "{hunk}");
        }
    }

    #[test]
    fn only_the_deleted_test_of_two_neighbours_is_flagged() {
        // Git takes the first `@Test` for the one of `subs`.
        let hunk = "     @Test\n-    func adds() {\n-        run()\n-    }\n-\n-    @Test\n     func subs() {\n         run()\n     }\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error swift/deleted-test @Test"]
        );
        let hunk = "-    @Test\n     func adds() {\n         run()\n     }\n";
        assert_eq!(
            findings_of_hunk(PATH, hunk),
            ["Error swift/deleted-test @Test"]
        );
        let hunk = "     @Test\n     func adds() {\n-        prepare()\n         run()\n     }\n";
        assert_eq!(findings_of_hunk(PATH, hunk), [""; 0]);
    }

    #[test]
    fn a_deleted_test_is_found_wherever_its_hunk_starts_and_ends() {
        for (test, evidence) in [
            (
                "-    @Test(.disabled(\"flaky\"))\n-    func adds() {\n-        run()\n-    }\n",
                "@Test(.disabled(\"flaky\"))",
            ),
            (
                "-    func testAdds() async throws {\n-        run()\n-    }\n",
                "func testAdds() async throws {",
            ),
        ] {
            for before in ["", "         run()\n     }\n\n", "         }\n     }\n\n"] {
                for after in ["", " }\n", "\n     @Test\n     func subs() {\n"] {
                    let hunk = format!("{before}{test}{after}");
                    assert_eq!(
                        findings_of_hunk(PATH, &hunk),
                        [format!("Error swift/deleted-test {evidence}")],
                        "{hunk}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_test_that_moves_to_another_file_is_clean() {
        let moved = |to: &str, name: &str, check: &str| {
            let diff = format!(
                "\
diff --git a/{PATH} b/{PATH}
--- a/{PATH}
+++ b/{PATH}
@@ -3,8 +3,3 @@ final class CalcTests: XCTestCase {{
-    func testAdds() throws {{
-        let sum = try XCTUnwrap(add())
-        XCTAssertEqual(sum, 2)
-    }}
-
     func testSubs() {{
         run()
     }}
diff --git a/{to} b/{to}
new file mode 100644
--- /dev/null
+++ b/{to}
@@ -0,0 +1,6 @@
+final class SumTests: XCTestCase {{
+    func {name}() throws {{
+        let sum = {check}
+        XCTAssertEqual(sum, 2)
+    }}
+}}
"
            );
            let findings = analyze_files(&parse_unified_diff(&diff)).unwrap();
            let found = findings.into_iter().map(|f| (f.rule_id, f.evidence));
            found.collect::<Vec<_>>()
        };
        let test = (
            "swift/deleted-test".to_string(),
            "func testAdds() throws {".to_string(),
        );
        let unwrap = (
            "swift/assertion-weakened".to_string(),
            "XCTUnwrap(add())".to_string(),
        );
        let equal = (
            "swift/assertion-weakened".to_string(),
            "XCTAssertEqual(sum, 2)".to_string(),
        );
        let to = "Tests/SumTests.swift";
        assert!(moved(to, "testAdds", "try XCTUnwrap(add())").is_empty());
        assert_eq!(
            moved(to, "testAdds", "add()!"),
            std::slice::from_ref(&unwrap)
        );
        assert_eq!(
            moved(to, "testOther", "try XCTUnwrap(add())"),
            std::slice::from_ref(&test)
        );
        assert_eq!(
            moved("Sources/Sum.swift", "testAdds", "try XCTUnwrap(add())"),
            [test, unwrap, equal]
        );
    }

    #[test]
    fn catches_deleted_skip_and_removed_assertion_in_swift_tests() {
        let diff = "\
diff --git a/Tests/AuthTests.swift b/Tests/AuthTests.swift
index 1111111..2222222 100644
--- a/Tests/AuthTests.swift
+++ b/Tests/AuthTests.swift
@@ -1,12 +1,9 @@
 final class AuthTests: XCTestCase {
     func testRejectsBadToken() throws {
+        try XCTSkip(\"needs simulator\")
-        XCTAssertEqual(validate(\"bad\"), false)
     }
-    func testDeletedCase() {
-        XCTAssertTrue(check())
-    }
 }
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0]).unwrap();
        assert_eq!(
            res.findings
                .iter()
                .filter(|f| f.rule_id == "swift/added-skip")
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
        assert_eq!(res.removed_tests[0].0, "testDeletedCase");
        assert!(
            res.removed_asserts
                .iter()
                .any(|(_, f)| f.rule_id == "swift/assertion-weakened"),
            "expected weakened assertion: {:?}",
            res.removed_asserts
        );
    }

    #[test]
    fn ignores_comments_strings_and_expected_value_updates() {
        let diff = "\
diff --git a/Tests/MathTests.swift b/Tests/MathTests.swift
index 1111111..2222222 100644
--- a/Tests/MathTests.swift
+++ b/Tests/MathTests.swift
@@ -1,6 +1,8 @@
 final class MathTests: XCTestCase {
     func testAdds() {
-        XCTAssertEqual(add(2, 2), 5)
+        XCTAssertEqual(add(2, 2), 4)
+        // try XCTSkip(\"commented\")
+        let msg = \"XCTSkipIf(true) XCTAssertEqual(1, 2)\"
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
