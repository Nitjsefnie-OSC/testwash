use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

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
        || filename.ends_with("test.kt")
        || filename.ends_with("tests.kt")
        || filename.ends_with("spec.kt")
        || filename.ends_with("it.kt")
        || filename.ends_with("test.kts")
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

fn is_skip_annotation(name: &str) -> bool {
    matches!(annotation_simple_name(name), "Disabled" | "Ignore")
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

fn find_func_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "simple_identifier" | "identifier") {
            let txt = node_text(child, src).trim();
            if !txt.is_empty() {
                return Some(txt.to_string());
            }
        }
    }
    None
}

fn collect_annotations<'a>(node: Node<'a>, src: &'a [u8]) -> Vec<(String, Node<'a>)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mcur = child.walk();
            for mchild in child.children(&mut mcur) {
                if mchild.kind() == "annotation" {
                    let raw = node_text(mchild, src).to_string();
                    out.push((raw, mchild));
                }
            }
        } else if child.kind() == "annotation" {
            out.push((node_text(child, src).to_string(), child));
        }
    }
    out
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
    tests: &mut Vec<KotlinItem>,
    skips: &mut Vec<KotlinItem>,
    asserts: &mut Vec<KotlinAssert>,
) {
    match node.kind() {
        "function_declaration" => {
            let anns = collect_annotations(node, src);
            let has_test = anns.iter().any(|(raw, _)| is_test_annotation(raw));
            if has_test {
                if let Some(line) = touches_changed(
                    node.start_position().row,
                    node.end_position().row,
                    line_map,
                    0,
                ) {
                    let name = find_func_name(node, src).unwrap_or_else(|| "test".to_string());
                    let evidence = first_line(node_text(node, src));
                    tests.push(KotlinItem {
                        line,
                        evidence,
                        key: name,
                    });
                }
            }
        }
        "annotation" => {
            let raw = node_text(node, src);
            if is_skip_annotation(raw) {
                if let Some(line) = touches_changed(
                    node.start_position().row,
                    node.end_position().row,
                    line_map,
                    0,
                ) {
                    skips.push(KotlinItem {
                        line,
                        evidence: first_line(raw),
                        key: normalize_ws(raw),
                    });
                }
            }
        }
        "call_expression" if in_test_file => {
            if let Some(callee) = call_callee(node, src) {
                if is_assertion_call(&callee) {
                    if let Some(line) = touches_changed(
                        node.start_position().row,
                        node.end_position().row,
                        line_map,
                        0,
                    ) {
                        let raw = node_text(node, src);
                        let norm = normalize_ws(raw);
                        asserts.push(KotlinAssert {
                            callee,
                            line,
                            evidence: first_line(raw),
                            norm,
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
    let in_test_file = is_kotlin_test_file(&path);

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

    let (_, new_skips) = cancel_unchanged(rem_skips, add_skips, |s| s.key.clone());
    for s in new_skips {
        findings.push(Finding {
            rule_id: "kotlin/added-skip".to_string(),
            severity: Severity::Error,
            language: Language::Kotlin,
            file: path.clone(),
            line: s.line,
            message: format!("Added Kotlin test skip `{}`", s.evidence),
            evidence: s.evidence,
        });
    }

    let (rem_a_left, add_a_left) = cancel_unchanged(rem_asserts, add_asserts, |a| a.norm.clone());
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
