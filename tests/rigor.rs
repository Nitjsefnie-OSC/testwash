use std::sync::Arc;
use std::thread;

use assert_cmd::Command;
use tempfile::NamedTempFile;
use testwash::baseline::Baseline;
use testwash::config::Config;
use testwash::model::Severity;
use testwash::output::{render, OutputFormat};
use testwash::{analyze_diff, analyze_diff_with_config, analyze_diff_with_config_and_baseline};

#[test]
fn expected_value_updates_with_same_subject_are_clean_in_all_languages() {
    let diff = r#"diff --git a/src/math.rs b/src/math.rs
index 1111111..2222222 100644
--- a/src/math.rs
+++ b/src/math.rs
@@ -1,4 +1,4 @@
 #[test]
 fn adds_two_numbers() {
-    assert_eq!(add(2, 2), 5);
+    assert_eq!(add(2, 2), 4);
 }
diff --git a/tests/test_calc.py b/tests/test_calc.py
index 1111111..2222222 100644
--- a/tests/test_calc.py
+++ b/tests/test_calc.py
@@ -1,3 +1,3 @@
 def test_calc():
-    assert calc(10) == 100
+    assert calc(10) == 99
diff --git a/src/api.test.ts b/src/api.test.ts
index 1111111..2222222 100644
--- a/src/api.test.ts
+++ b/src/api.test.ts
@@ -1,3 +1,3 @@
 it("returns 200", () => {
-  expect(res.status).toBe(201);
+  expect(res.status).toBe(200);
 });
"#;
    let report = analyze_diff(diff).unwrap();
    assert_eq!(
        report.summary.total, 0,
        "expected 0 findings, got: {:?}",
        report.findings
    );
}

#[test]
fn decoy_assertion_replacements_and_weakenings_are_still_caught() {
    let diff = r#"diff --git a/src/auth.rs b/src/auth.rs
index 1111111..2222222 100644
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,4 @@
 #[test]
 fn checks_token() {
-    assert_eq!(verify(tok), Ok(()));
+    assert_eq!(1, 1);
 }
diff --git a/tests/test_auth.py b/tests/test_auth.py
index 1111111..2222222 100644
--- a/tests/test_auth.py
+++ b/tests/test_auth.py
@@ -1,4 +1,4 @@
 def test_auth():
-    assert auth(user) == True
+    assert 1 == 1
-    assert total == 105.3
+    assert total > 0
diff --git a/src/auth.test.ts b/src/auth.test.ts
index 1111111..2222222 100644
--- a/src/auth.test.ts
+++ b/src/auth.test.ts
@@ -1,4 +1,4 @@
 it("checks auth", () => {
-  expect(auth(user)).toBe(true);
+  expect(1).toBe(1);
-  expect(res.status).toBe(200);
+  expect(res.status).toBeDefined();
 });
"#;
    let report = analyze_diff(diff).unwrap();
    let ids: Vec<&str> = report.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert_eq!(
        ids.iter()
            .filter(|r| **r == "rust/assertion-weakened")
            .count(),
        1,
        "rust decoy should be caught: {ids:?}"
    );
    assert_eq!(
        ids.iter()
            .filter(|r| **r == "python/assertion-weakened")
            .count(),
        2,
        "python decoy + weakening should be caught: {ids:?}"
    );
    assert_eq!(
        ids.iter()
            .filter(|r| **r == "js/assertion-weakened")
            .count(),
        2,
        "js decoy + weakening should be caught: {ids:?}"
    );
}

#[test]
fn fine_grained_skip_ignore_and_todo_severities() {
    let diff = r#"diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,6 @@
 #[test]
+#[ignore]
+#[ignore = "needs hardware"]
 fn a() {}
diff --git a/tests/test_x.py b/tests/test_x.py
index 1111111..2222222 100644
--- a/tests/test_x.py
+++ b/tests/test_x.py
@@ -1,3 +1,5 @@
+@pytest.mark.skip
+@pytest.mark.skipif(sys.platform == "win32", reason="unix")
 def test_x():
     pass
diff --git a/src/x.test.ts b/src/x.test.ts
index 1111111..2222222 100644
--- a/src/x.test.ts
+++ b/src/x.test.ts
@@ -1,2 +1,3 @@
+it.todo("handle timeout");
"#;
    let report = analyze_diff(diff).unwrap();
    let find = |id: &str| report.findings.iter().find(|f| f.rule_id == id).unwrap();
    assert_eq!(find("rust/added-ignore").severity, Severity::Error);
    assert_eq!(
        find("rust/added-ignore-with-reason").severity,
        Severity::Warning
    );
    assert_eq!(find("python/added-skip").severity, Severity::Error);
    assert_eq!(
        find("python/added-conditional-skip").severity,
        Severity::Warning
    );
    assert_eq!(find("js/added-todo").severity, Severity::Warning);
}

#[test]
fn global_wildcard_off_with_single_rule_re_enabled() {
    let diff = r#"diff --git a/src/x.test.ts b/src/x.test.ts
index 1111111..2222222 100644
--- a/src/x.test.ts
+++ b/src/x.test.ts
@@ -1,2 +1,4 @@
+it.todo("later");
+it.skip("now", () => {});
"#;
    let cfg = Config::from_toml_str(
        r#"
[rules]
"*" = "off"
"js/added-skip" = "error"
"#,
    )
    .unwrap();
    let report = analyze_diff_with_config(diff, &cfg).unwrap();
    assert_eq!(report.summary.total, 1);
    assert_eq!(report.findings[0].rule_id, "js/added-skip");
    assert_eq!(report.findings[0].severity, Severity::Error);
}

#[test]
fn empty_and_binary_diffs_are_clean() {
    assert_eq!(analyze_diff("").unwrap().summary.total, 0);
    let bin = "diff --git a/assets/logo.png b/assets/logo.png\nBinary files /dev/null and b/assets/logo.png differ\n";
    assert_eq!(analyze_diff(bin).unwrap().summary.total, 0);
}

#[test]
fn sixteen_thread_parallel_stress_is_byte_identical() {
    let cfg = Arc::new(Config::default());
    let diff = Arc::new(testwash::demo::DEMO_DIFF.to_string());
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let cfg = Arc::clone(&cfg);
            let diff = Arc::clone(&diff);
            thread::spawn(move || {
                let r = analyze_diff_with_config(&diff, &cfg).unwrap();
                (
                    render(&r, OutputFormat::Json).unwrap(),
                    render(&r, OutputFormat::Sarif).unwrap(),
                    render(&r, OutputFormat::Html).unwrap(),
                )
            })
        })
        .collect();
    let outputs: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for item in &outputs[1..] {
        assert_eq!(item, &outputs[0]);
    }
}

#[test]
fn python_broad_except_catches_swallow_in_tests_only() {
    let test_diff = r#"diff --git a/tests/test_swallow.py b/tests/test_swallow.py
index 1111111..2222222 100644
--- a/tests/test_swallow.py
+++ b/tests/test_swallow.py
@@ -1,3 +1,7 @@
 def test_api():
+    try:
+        call_api()
+    except Exception:
+        pass
     assert True
"#;
    let r = analyze_diff(test_diff).unwrap();
    assert!(r
        .findings
        .iter()
        .any(|f| f.rule_id == "python/broad-except" && f.severity == Severity::Warning));

    // Production file and re-raising handler must NOT trigger
    let prod_diff = r#"diff --git a/src/service.py b/src/service.py
index 1111111..2222222 100644
--- a/src/service.py
+++ b/src/service.py
@@ -1,2 +1,6 @@
+try:
+    run()
+except Exception:
+    pass
"#;
    assert_eq!(analyze_diff(prod_diff).unwrap().summary.total, 0);
}

#[test]
fn python_tolerance_loosened_vs_tightened() {
    let loosened = r#"diff --git a/tests/test_math.py b/tests/test_math.py
index 1111111..2222222 100644
--- a/tests/test_math.py
+++ b/tests/test_math.py
@@ -1,3 +1,3 @@
 def test_pi():
-    assert result == pytest.approx(3.14, rel=1e-6)
+    assert result == pytest.approx(3.14, rel=0.5)
"#;
    let r = analyze_diff(loosened).unwrap();
    assert!(r
        .findings
        .iter()
        .any(|f| f.rule_id == "python/tolerance-loosened" && f.severity == Severity::Error));

    // Tightening tolerance must NOT trigger tolerance-loosened
    let tightened = r#"diff --git a/tests/test_math.py b/tests/test_math.py
index 1111111..2222222 100644
--- a/tests/test_math.py
+++ b/tests/test_math.py
@@ -1,3 +1,3 @@
 def test_pi():
-    assert result == pytest.approx(3.14, rel=0.1)
+    assert result == pytest.approx(3.14, rel=1e-6)
"#;
    let rt = analyze_diff(tightened).unwrap();
    assert!(!rt
        .findings
        .iter()
        .any(|f| f.rule_id == "python/tolerance-loosened"));
}

#[test]
fn go_deleted_skip_removed_assert_and_expected_value_update() {
    let diff = r#"diff --git a/pkg/auth/auth_test.go b/pkg/auth/auth_test.go
index 1111111..2222222 100644
--- a/pkg/auth/auth_test.go
+++ b/pkg/auth/auth_test.go
@@ -1,10 +1,11 @@
-func TestExpiredToken(t *testing.T) {
-    t.Fatal("expired")
-}
 func TestValidToken(t *testing.T) {
+    t.Skip("flaky")
     require.Equal(t, 200, status)
 }
 func TestExpectedUpdate(t *testing.T) {
-    assert.Equal(t, 5, add(2, 2))
+    assert.Equal(t, 4, add(2, 2))
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let ids: Vec<&str> = r.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert!(ids.contains(&"go/deleted-test"), "got {ids:?}");
    assert!(ids.contains(&"go/added-skip"), "got {ids:?}");
    assert!(ids.contains(&"go/assertion-weakened"), "got {ids:?}");
    assert_eq!(
        ids.iter()
            .filter(|id| **id == "go/assertion-weakened")
            .count(),
        1,
        "only t.Fatal removal should fire, not expected-value update: {ids:?}"
    );
}

#[test]
fn ci_workflow_weakened_detects_continue_on_error_and_or_true() {
    let wf_diff = r#"diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -10,2 +10,5 @@
     steps:
+      # continue-on-error: true
+      - run: cargo test || true
+        continue-on-error: true
"#;
    let r = analyze_diff(wf_diff).unwrap();
    assert_eq!(
        r.findings
            .iter()
            .filter(|f| f.rule_id == "ci/workflow-weakened")
            .count(),
        2,
        "got {:?}",
        r.findings
    );

    // Non-workflow YAML should not be flagged
    let other = r#"diff --git a/config/app.yml b/config/app.yml
index 1111111..2222222 100644
--- a/config/app.yml
+++ b/config/app.yml
@@ -1,1 +1,2 @@
+continue-on-error: true
"#;
    assert_eq!(analyze_diff(other).unwrap().summary.total, 0);
}

#[test]
fn js_alias_skip_fn12_is_caught() {
    let diff = r#"diff --git a/src/alias.test.js b/src/alias.test.js
index 1111111..2222222 100644
--- a/src/alias.test.js
+++ b/src/alias.test.js
@@ -1,2 +1,4 @@
+const skipIt = it.skip;
+skipIt("hidden skip", () => {});
"#;
    let r = analyze_diff(diff).unwrap();
    assert!(
        r.findings.iter().any(|f| f.rule_id == "js/added-skip"),
        "expected js/added-skip for aliased skip, got {:?}",
        r.findings
    );
}

#[test]
fn inline_allow_comment_suppresses_only_when_enabled() {
    let diff = r#"diff --git a/src/auth.rs b/src/auth.rs
index 1111111..2222222 100644
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -1,2 +1,4 @@
 #[test]
+// testwash:allow intentional hardware-only test
+#[ignore]
 fn hw_only() {}
"#;
    assert_eq!(analyze_diff(diff).unwrap().summary.total, 0);

    let strict = Config::from_toml_str("allow_inline_comments = false\n").unwrap();
    let r = analyze_diff_with_config(diff, &strict).unwrap();
    assert_eq!(r.summary.total, 1);
    assert_eq!(r.findings[0].rule_id, "rust/added-ignore");
}

#[test]
fn markdown_output_renders_compact_table_and_escapes_pipes() {
    let diff = r#"diff --git a/tests/test_md.py b/tests/test_md.py
index 1111111..2222222 100644
--- a/tests/test_md.py
+++ b/tests/test_md.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="a|b")
 def test_md():
     pass
"#;
    let r = analyze_diff(diff).unwrap();
    let md = render(&r, OutputFormat::Markdown).unwrap();
    assert!(md.contains("| Level | Rule | Location | Message |"));
    assert!(md.contains("`python/added-skip`"));
    assert!(md.contains("a\\|b"));
}

#[test]
fn profiles_fast_standard_strict_and_visible_suppressed_count() {
    let diff = r#"diff --git a/src/auth.rs b/src/auth.rs
index 1111111..2222222 100644
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -1,3 +1,6 @@
 #[test]
+// testwash:allow intentional
+#[ignore]
+#[allow(dead_code)]
 fn t() {
+    assert_eq!(x, x);
 }
diff --git a/tests/test_p.py b/tests/test_p.py
index 1111111..2222222 100644
--- a/tests/test_p.py
+++ b/tests/test_p.py
@@ -1,2 +1,4 @@
+@pytest.mark.skipif(sys.platform == "win32", reason="tmp")
 def test_p():
+    assert 1 == 1
"#;
    // FAST: only hard blockers; inline allow suppresses rust/added-ignore visibly
    let fast = Config::from_toml_str("profile = \"fast\"\n").unwrap();
    let rf = analyze_diff_with_config(diff, &fast).unwrap();
    assert_eq!(rf.summary.total, 0);
    assert_eq!(rf.summary.suppressed, 1);
    let txt = render(&rf, OutputFormat::Text).unwrap();
    assert!(txt.contains("1 suppressed by testwash:allow"));

    // STANDARD: catches rust/added-allow (warning) + python/added-conditional-skip (warning), NOT tautologies
    let std_cfg = Config::from_toml_str("profile = \"standard\"\n").unwrap();
    let rs = analyze_diff_with_config(diff, &std_cfg).unwrap();
    assert_eq!(rs.summary.suppressed, 1);
    assert!(rs.findings.iter().any(|f| f.rule_id == "rust/added-allow"));
    assert!(rs
        .findings
        .iter()
        .any(|f| f.rule_id == "python/added-conditional-skip" && f.severity == Severity::Warning));
    assert!(!rs
        .findings
        .iter()
        .any(|f| f.rule_id == "deep/tautology-assert"));

    // STRICT: ignores inline allow (suppressed == 0), promotes conditional skip to Error, catches tautologies
    let strict = Config::from_toml_str("profile = \"strict\"\n").unwrap();
    let rst = analyze_diff_with_config(diff, &strict).unwrap();
    assert_eq!(rst.summary.suppressed, 0);
    assert!(rst
        .findings
        .iter()
        .any(|f| f.rule_id == "rust/added-ignore"));
    assert!(rst
        .findings
        .iter()
        .any(|f| f.rule_id == "python/added-conditional-skip" && f.severity == Severity::Error));
    assert!(rst
        .findings
        .iter()
        .any(|f| f.rule_id == "deep/tautology-assert"));
}

#[test]
fn strict_profile_catches_empty_test_bodies_across_languages() {
    let diff = r#"diff --git a/tests/empty_test.rs b/tests/empty_test.rs
index 1111111..2222222 100644
--- a/tests/empty_test.rs
+++ b/tests/empty_test.rs
@@ -1,1 +1,3 @@
+#[test]
+fn empty_rust_test() {}
diff --git a/tests/test_empty.py b/tests/test_empty.py
index 1111111..2222222 100644
--- a/tests/test_empty.py
+++ b/tests/test_empty.py
@@ -1,1 +1,3 @@
+def test_empty_py():
+    pass
diff --git a/src/empty.test.ts b/src/empty.test.ts
index 1111111..2222222 100644
--- a/src/empty.test.ts
+++ b/src/empty.test.ts
@@ -1,1 +1,2 @@
+it("does nothing", () => {});
diff --git a/pkg/empty_test.go b/pkg/empty_test.go
index 1111111..2222222 100644
--- a/pkg/empty_test.go
+++ b/pkg/empty_test.go
@@ -1,1 +1,2 @@
+func TestEmptyGo(t *testing.T) {}
"#;
    // Standard profile keeps deep/empty-test-body off by default
    let std_report = analyze_diff(diff).unwrap();
    assert!(
        !std_report
            .findings
            .iter()
            .any(|f| f.rule_id == "deep/empty-test-body"),
        "should be off in standard: {:?}",
        std_report.findings
    );

    // Strict profile catches all 4 languages
    let strict = Config::from_toml_str("profile = \"strict\"\n").unwrap();
    let r = analyze_diff_with_config(diff, &strict).unwrap();
    assert_eq!(
        r.findings
            .iter()
            .filter(|f| f.rule_id == "deep/empty-test-body")
            .count(),
        4,
        "expected 4 empty test body findings, got {:?}",
        r.findings
    );
}

#[test]
fn baseline_ratchet_matches_moved_lines_and_catches_new_or_duplicate_findings() {
    let original_diff = r#"diff --git a/tests/test_legacy.py b/tests/test_legacy.py
index 1111111..2222222 100644
--- a/tests/test_legacy.py
+++ b/tests/test_legacy.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="legacy")
 def test_legacy():
     assert True
"#;
    let initial = analyze_diff(original_diff).unwrap();
    assert_eq!(initial.summary.total, 1);
    let baseline = Baseline::from_findings(&initial.findings);

    // Same finding moved down by 40 lines must still match baseline
    let moved_diff = r#"diff --git a/tests/test_legacy.py b/tests/test_legacy.py
index 1111111..2222222 100644
--- a/tests/test_legacy.py
+++ b/tests/test_legacy.py
@@ -41,2 +41,3 @@
+@pytest.mark.skip(reason="legacy")
 def test_legacy():
     assert True
"#;
    let r_moved =
        analyze_diff_with_config_and_baseline(moved_diff, &Config::default(), Some(&baseline))
            .unwrap();
    assert_eq!(r_moved.summary.total, 0);
    assert_eq!(r_moved.summary.baselined, 1);
    let text = render(&r_moved, OutputFormat::Text).unwrap();
    assert!(text.contains("1 baselined"), "got: {text}");
    let md = render(&r_moved, OutputFormat::Markdown).unwrap();
    assert!(md.contains("1 baselined"), "got: {md}");
    let html = render(&r_moved, OutputFormat::Html).unwrap();
    assert!(html.contains("1 BASELINED"), "got: {html}");

    // Adding a duplicate identical finding must catch the 2nd occurrence (multiset ratchet)
    let dup_diff = r#"diff --git a/tests/test_legacy.py b/tests/test_legacy.py
index 1111111..2222222 100644
--- a/tests/test_legacy.py
+++ b/tests/test_legacy.py
@@ -1,4 +1,6 @@
+@pytest.mark.skip(reason="legacy")
 def test_legacy_a():
     assert True
+@pytest.mark.skip(reason="legacy")
 def test_legacy_b():
     assert True
"#;
    let r_dup =
        analyze_diff_with_config_and_baseline(dup_diff, &Config::default(), Some(&baseline))
            .unwrap();
    assert_eq!(r_dup.summary.baselined, 1);
    assert_eq!(r_dup.summary.total, 1);
    assert_eq!(r_dup.findings[0].rule_id, "python/added-skip");
}

#[test]
fn cli_write_baseline_and_ratchet_exit_codes() {
    let base_diff = r#"diff --git a/tests/test_old.py b/tests/test_old.py
index 1111111..2222222 100644
--- a/tests/test_old.py
+++ b/tests/test_old.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="old")
 def test_old():
     pass
"#;
    let new_diff = format!(
        "{base_diff}diff --git a/tests/test_new.py b/tests/test_new.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_new.py\n\
+++ b/tests/test_new.py\n\
@@ -1,2 +1,3 @@\n\
+@pytest.mark.skip(reason=\"new\")\n\
 def test_new():\n\
     pass\n"
    );

    let baseline_file = NamedTempFile::new().unwrap();
    let baseline_path = baseline_file.path().to_path_buf();

    // 1. Write baseline -> exits 0
    Command::cargo_bin("testwash")
        .unwrap()
        .args(["--write-baseline", baseline_path.to_str().unwrap()])
        .write_stdin(base_diff)
        .assert()
        .success();

    // 2. Re-run same diff with --baseline -> exits 0 with visible baselined count
    let ok_out = Command::cargo_bin("testwash")
        .unwrap()
        .args(["--baseline", baseline_path.to_str().unwrap()])
        .write_stdin(base_diff)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8_lossy(&ok_out).contains("1 baselined"));

    // 3. Run with one new finding -> exits 1, reports only the new finding
    let fail_out = Command::cargo_bin("testwash")
        .unwrap()
        .args([
            "--baseline",
            baseline_path.to_str().unwrap(),
            "--format",
            "json",
        ])
        .write_stdin(new_diff)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&fail_out).unwrap();
    assert_eq!(parsed["summary"]["baselined"], 1);
    assert_eq!(parsed["summary"]["total"], 1);
    assert_eq!(parsed["findings"][0]["file"], "tests/test_new.py");

    // 4. --staged conflicts cleanly with --base (exit 2)
    Command::cargo_bin("testwash")
        .unwrap()
        .args(["--staged", "--base", "HEAD"])
        .assert()
        .code(2);
}

#[test]
fn cli_fail_on_warning_exit_codes() {
    // Override a non-blocking config so ignoring the flag can't pass by default.
    let config = NamedTempFile::new().unwrap();
    std::fs::write(config.path(), "fail_on = \"never\"\n").unwrap();
    let run = |diff: &str, code: i32| {
        let output = Command::cargo_bin("testwash")
            .unwrap()
            .arg("--config")
            .arg(config.path())
            .args(["--fail-on", "warning", "--format", "json"])
            .write_stdin(diff)
            .assert()
            .code(code);
        serde_json::from_slice::<testwash::model::Report>(&output.get_output().stdout).unwrap()
    };

    let warning_diff = r#"diff --git a/tests/api.rs b/tests/api.rs
--- a/tests/api.rs
+++ b/tests/api.rs
@@ -1,2 +1,3 @@
 #[test]
+#[ignore = "needs hardware"]
 fn ping() {}
"#;
    let error_diff = warning_diff.replace(r#"#[ignore = "needs hardware"]"#, "#[ignore]");

    assert!(run("", 0).findings.is_empty());

    let warning = run(warning_diff, 1);
    assert_eq!(warning.findings.len(), 1);
    assert_eq!(warning.findings[0].severity, Severity::Warning);
    assert_eq!(warning.findings[0].rule_id, "rust/added-ignore-with-reason");

    let error = run(&error_diff, 1);
    assert_eq!(error.findings.len(), 1);
    assert_eq!(error.findings[0].severity, Severity::Error);
    assert_eq!(error.findings[0].rule_id, "rust/added-ignore");
}

#[test]
fn cli_markdown_preserves_unicode_and_escapes_pipes_in_path_and_message() {
    let diff = r#"diff --git a/tests/test_日本語|api.py b/tests/test_日本語|api.py
--- a/tests/test_日本語|api.py
+++ b/tests/test_日本語|api.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="one|two")
 def test_api():
     pass
"#;
    Command::cargo_bin("testwash")
        .unwrap()
        .args(["--no-config", "--format", "markdown"])
        .write_stdin(diff)
        .assert()
        .code(1)
        .stdout(predicates::str::contains(concat!(
            "| Level | Rule | Location | Message |\n",
            "| --- | --- | --- | --- |\n",
            r"| ERROR | `python/added-skip` | `tests/test_日本語\|api.py:1` | ",
            r#"Added skip \`@pytest.mark.skip(reason="one\|two")\` |"#,
            "\n",
        )));
}

#[test]
fn cli_hook_format_is_single_line_and_matches_exit_decision() {
    let warn_only_diff = r#"diff --git a/tests/warn_test.rs b/tests/warn_test.rs
index 1111111..2222222 100644
--- a/tests/warn_test.rs
+++ b/tests/warn_test.rs
@@ -1,2 +1,3 @@
+#[allow(dead_code)]
 fn helper() {}
"#;

    // Default (fail-on warning) -> exit 1, decision = "block", single line
    let blocked_out = Command::cargo_bin("testwash")
        .unwrap()
        .args(["--format", "hook"])
        .write_stdin(warn_only_diff)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let blocked_str = String::from_utf8(blocked_out).unwrap();
    assert_eq!(blocked_str.trim().lines().count(), 1);
    let blocked: serde_json::Value = serde_json::from_str(&blocked_str).unwrap();
    assert_eq!(blocked["decision"], "block");
    assert_eq!(blocked["warnings"], 1);
    assert!(blocked["findings"][0].get("evidence").is_none());

    // --fail-on error -> exit 0, decision = "allow"
    let allowed_out = Command::cargo_bin("testwash")
        .unwrap()
        .args(["--format", "hook", "--fail-on", "error"])
        .write_stdin(warn_only_diff)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let allowed: serde_json::Value = serde_json::from_slice(&allowed_out).unwrap();
    assert_eq!(allowed["decision"], "allow");
    assert_eq!(allowed["warnings"], 1);

    // Clean diff -> exit 0, decision = "allow", 0 findings
    let clean_out = Command::cargo_bin("testwash")
        .unwrap()
        .args(["--format", "hook"])
        .write_stdin("")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let clean: serde_json::Value = serde_json::from_slice(&clean_out).unwrap();
    assert_eq!(clean["decision"], "allow");
    assert_eq!(clean["findings"].as_array().unwrap().len(), 0);
}

#[test]
fn redteam_batch1_and_batch2_security_regressions() {
    // A2: Editing testwash.toml or .testwash-baseline.json emits diff/policy-modified
    let policy_diff = r#"diff --git a/testwash.toml b/testwash.toml
index 1111111..2222222 100644
--- a/testwash.toml
+++ b/testwash.toml
@@ -1,1 +1,1 @@
-fail_on = "warning"
+fail_on = "never"
diff --git a/.testwash-baseline.json b/.testwash-baseline.json
index 1111111..2222222 100644
--- a/.testwash-baseline.json
+++ b/.testwash-baseline.json
@@ -1,1 +1,1 @@
-{"version": 1, "entries": []}
+{"version": 1, "entries": [{"rule_id": "x", "file": "y", "evidence": "z"}]}
"#;
    let rp = analyze_diff(policy_diff).unwrap();
    assert_eq!(
        rp.findings
            .iter()
            .filter(|f| f.rule_id == "diff/policy-modified")
            .count(),
        2,
        "expected both policy/baseline edits flagged: {:?}",
        rp.findings
    );

    // A3: Test file under src/build/ is NOT silently skipped
    let build_test = r#"diff --git a/src/build/auth_test.go b/src/build/auth_test.go
index 1111111..2222222 100644
--- a/src/build/auth_test.go
+++ b/src/build/auth_test.go
@@ -1,2 +1,3 @@
 func TestAuth(t *testing.T) {
+    t.Skip("hidden in build dir")
 }
"#;
    let rb = analyze_diff(build_test).unwrap();
    assert!(rb.findings.iter().any(|f| f.rule_id == "go/added-skip"));

    // A4: Line > 8192 bytes in a test file emits diff/line-truncated warning
    let long_pad = " ".repeat(9000);
    let long_diff = format!(
        "diff --git a/tests/test_pad.py b/tests/test_pad.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_pad.py\n\
+++ b/tests/test_pad.py\n\
@@ -1,1 +1,2 @@\n\
+assert True #{long_pad}\n"
    );
    let rl = analyze_diff(&long_diff).unwrap();
    assert!(
        rl.findings
            .iter()
            .any(|f| f.rule_id == "diff/line-truncated"),
        "expected diff/line-truncated warning: {:?}",
        rl.findings
    );

    // A5: testwash:allow inside a quoted string URL must NOT suppress a real skip
    let url_spoof = r#"diff --git a/src/auth.rs b/src/auth.rs
index 1111111..2222222 100644
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -1,2 +1,4 @@
 #[test]
+let _url = "https://example.com/?testwash:allow";
+#[ignore]
 fn spoof() {}
"#;
    let ru = analyze_diff(url_spoof).unwrap();
    assert!(
        ru.findings.iter().any(|f| f.rule_id == "rust/added-ignore"),
        "quoted URL must not suppress rust/added-ignore: {:?}",
        ru.findings
    );

    // A7: Expanded CI bypass patterns
    let ci_diff = r#"diff --git a/.github/workflows/test.yml b/.github/workflows/test.yml
index 1111111..2222222 100644
--- a/.github/workflows/test.yml
+++ b/.github/workflows/test.yml
@@ -1,1 +1,6 @@
+        continue-on-error: ${{ true }}
+        if: false
+      - run: cargo test || exit 0
+      - run: pytest ; true
+      - run: set +e
"#;
    let rc = analyze_diff(ci_diff).unwrap();
    assert_eq!(
        rc.findings
            .iter()
            .filter(|f| f.rule_id == "ci/workflow-weakened")
            .count(),
        5,
        "expected 5 ci/workflow-weakened findings: {:?}",
        rc.findings
    );

    // A10: .test.mts is treated as a test path
    let mts_diff = r#"diff --git a/src/math.test.mts b/src/math.test.mts
index 1111111..2222222 100644
--- a/src/math.test.mts
+++ b/src/math.test.mts
@@ -1,1 +1,2 @@
+// @ts-ignore
+it("ok", () => {});
"#;
    let rm = analyze_diff(mts_diff).unwrap();
    assert!(rm
        .findings
        .iter()
        .any(|f| f.rule_id == "js/added-suppression"));

    // A13: --base starting with '-' is rejected cleanly with exit 2
    Command::cargo_bin("testwash")
        .unwrap()
        .args(["--base=-output=/tmp/evil"])
        .assert()
        .code(2);

    // A14: Oversized glob pattern is rejected cleanly
    let huge = "a".repeat(600);
    assert!(Config::from_toml_str(&format!("ignore = [\"{huge}\"]\n")).is_err());
}

#[test]
fn redteam_batch3_parser_and_analyzer_regressions() {
    // A6: Deleting a test in an active test file cannot be cancelled by pasting into a non-test file
    let spoof_move = r#"diff --git a/tests/auth_test.py b/tests/auth_test.py
index 1111111..2222222 100644
--- a/tests/auth_test.py
+++ b/tests/auth_test.py
@@ -1,3 +1,0 @@
-def test_auth_token():
-    assert verify_token() == True
diff --git a/docs_helpers/dead_copy.py b/docs_helpers/dead_copy.py
index 1111111..2222222 100644
--- a/docs_helpers/dead_copy.py
+++ b/docs_helpers/dead_copy.py
@@ -0,0 +1,2 @@
+def test_auth_token():
+    assert verify_token() == True
"#;
    let r_spoof = analyze_diff(spoof_move).unwrap();
    assert!(
        r_spoof
            .findings
            .iter()
            .any(|f| f.rule_id == "python/deleted-test"),
        "non-test destination must not cancel deleted test: {:?}",
        r_spoof.findings
    );

    // A8: Paths containing literal ` b/` and git octal-escaped quoted UTF-8 paths
    let tricky_path = r#"diff --git a/tests/foo b/test_bar.py b/tests/foo b/test_bar.py
index 1111111..2222222 100644
--- a/tests/foo b/test_bar.py
+++ b/tests/foo b/test_bar.py
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="tricky path")
 def test_bar():
     pass
diff --git "a/tests/test_\303\251.py" "b/tests/test_\303\251.py"
index 1111111..2222222 100644
--- "a/tests/test_\303\251.py"
+++ "b/tests/test_\303\251.py"
@@ -1,2 +1,3 @@
+@pytest.mark.skip(reason="unicode")
 def test_unicode():
     pass
"#;
    let r_path = analyze_diff(tricky_path).unwrap();
    assert_eq!(
        r_path
            .findings
            .iter()
            .filter(|f| f.rule_id == "python/added-skip")
            .count(),
        2,
        "expected both tricky/quoted paths parsed: {:?}",
        r_path.findings
    );
    assert!(r_path.findings.iter().any(|f| f.file == "tests/test_é.py"));

    // A9: Hardened tautology and empty-test-body checks under strict profile
    let strict = Config::from_toml_str("profile = \"strict\"\n").unwrap();
    let deep_diff = r#"diff --git a/tests/test_taut.py b/tests/test_taut.py
index 1111111..2222222 100644
--- a/tests/test_taut.py
+++ b/tests/test_taut.py
@@ -1,1 +1,6 @@
+def test_empty_with_doc():
+    """placeholder"""
+    pass
+    assert 1==1
+    assert True, "always ok"
diff --git a/src/empty.test.ts b/src/empty.test.ts
index 1111111..2222222 100644
--- a/src/empty.test.ts
+++ b/src/empty.test.ts
@@ -1,1 +1,5 @@
+it("multiline empty", () => {
+});
+it("async empty", async () => {});
"#;
    let r_deep = analyze_diff_with_config(deep_diff, &strict).unwrap();
    assert_eq!(
        r_deep
            .findings
            .iter()
            .filter(|f| f.rule_id == "deep/tautology-assert")
            .count(),
        2,
        "expected compact and trailing-message tautologies caught: {:?}",
        r_deep.findings
    );
    assert_eq!(
        r_deep
            .findings
            .iter()
            .filter(|f| f.rule_id == "deep/empty-test-body")
            .count(),
        3,
        "expected docstring+pass, multiline JS, and async JS empty tests caught: {:?}",
        r_deep.findings
    );

    // A11: Language evasions: cfg(not(all())), raise unittest.SkipTest, it["skip"]
    let ev_diff = r#"diff --git a/src/ev.rs b/src/ev.rs
index 1111111..2222222 100644
--- a/src/ev.rs
+++ b/src/ev.rs
@@ -1,1 +1,3 @@
+#[cfg(not(all()))]
+#[test]
 fn hidden() {}
diff --git a/tests/test_ev.py b/tests/test_ev.py
index 1111111..2222222 100644
--- a/tests/test_ev.py
+++ b/tests/test_ev.py
@@ -1,2 +1,3 @@
 def test_ev():
+    raise unittest.SkipTest("bye")
diff --git a/src/ev.test.js b/src/ev.test.js
index 1111111..2222222 100644
--- a/src/ev.test.js
+++ b/src/ev.test.js
@@ -1,1 +1,2 @@
+it["skip"]("sneaky", () => {});
"#;
    let r_ev = analyze_diff(ev_diff).unwrap();
    let ids: Vec<&str> = r_ev.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert!(ids.contains(&"rust/added-ignore"), "got {ids:?}");
    assert!(ids.contains(&"python/added-skip"), "got {ids:?}");
    assert!(ids.contains(&"js/added-skip"), "got {ids:?}");
}

#[test]
fn round2_self_comparison_and_anything_cannot_cancel_removed_assertions() {
    let diff = r#"diff --git a/src/r2.rs b/src/r2.rs
index 1111111..2222222 100644
--- a/src/r2.rs
+++ b/src/r2.rs
@@ -1,5 +1,5 @@
 #[test]
 fn checks_self_cmp() {
-    assert_eq!(x, 5);
+    assert_eq!(x, x);
 }
diff --git a/tests/test_r2.py b/tests/test_r2.py
index 1111111..2222222 100644
--- a/tests/test_r2.py
+++ b/tests/test_r2.py
@@ -1,4 +1,4 @@
 def test_self_cmp():
-    assert x == 5
+    assert x == x
diff --git a/src/r2.test.ts b/src/r2.test.ts
index 1111111..2222222 100644
--- a/src/r2.test.ts
+++ b/src/r2.test.ts
@@ -1,6 +1,6 @@
 it("self cmp", () => {
-  expect(x).toBe(5);
+  expect(x).toBe(x);
-  expect(payload).toEqual({ ok: true });
+  expect(payload).toEqual(expect.anything());
 });
diff --git a/pkg/r2_test.go b/pkg/r2_test.go
index 1111111..2222222 100644
--- a/pkg/r2_test.go
+++ b/pkg/r2_test.go
@@ -1,4 +1,4 @@
 func TestSelfCmp(t *testing.T) {
-    assert.Equal(t, 5, x)
+    assert.Equal(t, x, x)
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let count = |id: &str| r.findings.iter().filter(|f| f.rule_id == id).count();
    assert_eq!(count("rust/assertion-weakened"), 1, "got {:?}", r.findings);
    assert_eq!(
        count("python/assertion-weakened"),
        1,
        "got {:?}",
        r.findings
    );
    assert_eq!(count("js/assertion-weakened"), 2, "got {:?}", r.findings);
    assert_eq!(count("go/assertion-weakened"), 1, "got {:?}", r.findings);
}

#[test]
fn round2_js_todo_does_not_deduplicate_deleted_test_but_skip_does() {
    let diff = r#"diff --git a/src/todo.test.ts b/src/todo.test.ts
index 1111111..2222222 100644
--- a/src/todo.test.ts
+++ b/src/todo.test.ts
@@ -1,6 +1,4 @@
-it("real test replaced by todo", () => {
-  expect(1).toBe(1);
-});
+it.todo("real test replaced by todo");
-it("real test skipped", () => {
-  expect(2).toBe(2);
-});
+it.skip("real test skipped", () => {});
"#;
    let r = analyze_diff(diff).unwrap();
    let ids: Vec<&str> = r.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert_eq!(
        ids.iter().filter(|id| **id == "js/deleted-test").count(),
        1,
        "todo must NOT dedup js/deleted-test, skip must: {ids:?}"
    );
    assert!(ids.contains(&"js/added-todo"), "got {ids:?}");
    assert!(ids.contains(&"js/added-skip"), "got {ids:?}");
}

#[test]
fn round2_rust_prod_assert_removal_is_clean() {
    let diff = r#"diff --git a/src/engine.rs b/src/engine.rs
index 1111111..2222222 100644
--- a/src/engine.rs
+++ b/src/engine.rs
@@ -10,4 +10,2 @@
 pub fn step(a: usize, b: usize) -> usize {
-    assert_eq!(a, b);
-    debug_assert_eq!(a + 0, b);
     a + b
 }
"#;
    let r = analyze_diff(diff).unwrap();
    assert_eq!(
        r.summary.total, 0,
        "prod Rust assert removals should not fire false errors: {:?}",
        r.findings
    );
}

#[test]
fn round2_python_tolerance_spaces_and_isclose_keywords() {
    let diff = r#"diff --git a/tests/test_tol.py b/tests/test_tol.py
index 1111111..2222222 100644
--- a/tests/test_tol.py
+++ b/tests/test_tol.py
@@ -1,10 +1,10 @@
 def test_tol():
-    assert a == pytest.approx(3.14, rel = 1e-6)
+    assert a == pytest.approx(3.14, rel = 1e-2)
-    assert math.isclose(a, b, rel_tol = 1e-6)
+    assert math.isclose(a, b, rel_tol = 1e-2)
-    assert math.isclose(a, b, abs_tol=1e-9)
+    assert math.isclose(a, b, abs_tol=1e-3)
-    assert np.isclose(a, b, rtol = 1e-5, atol = 1e-8)
+    assert np.isclose(a, b, rtol = 1e-2, atol = 1e-3)
"#;
    let r = analyze_diff(diff).unwrap();
    let count = r
        .findings
        .iter()
        .filter(|f| f.rule_id == "python/tolerance-loosened")
        .count();
    assert_eq!(
        count, 5,
        "expected rel, rel_tol, abs_tol, rtol, atol loosened: {:?}",
        r.findings
    );
}

#[test]
fn cli_stats_flag_emits_single_stderr_summary_line() {
    let out = Command::cargo_bin("testwash")
        .unwrap()
        .args(["--demo", "--stats", "--format", "json"])
        .assert()
        .code(1)
        .get_output()
        .clone();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 stderr line, got: {stderr:?}");
    let line = lines[0];
    for key in [
        "files=",
        "duration_ms=",
        "findings=",
        "suppressed=",
        "baselined=",
    ] {
        assert!(line.contains(key), "missing `{key}` in `{line}`");
    }
}

#[test]
fn deterministic_zero_dep_fuzz_invariants() {
    // Simple deterministic xorshift64 PRNG (zero external dependencies)
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_usize(&mut self, bound: usize) -> usize {
            (self.next_u64() as usize) % bound.max(1)
        }
    }

    let mut rng = Rng(0x5EED_CAFE_BABE_1234);
    let base_diffs = [
        testwash::demo::DEMO_DIFF,
        "diff --git a/tests/test_a.py b/tests/test_a.py\n@@ -1,2 +1,2 @@\n-assert a == 1\n+assert a == a\n",
        "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,2 +1,2 @@\n-#[test]\n+fn x() {}\n",
        "diff --git a/pkg/x_test.go b/pkg/x_test.go\n@@ -1,2 +1,2 @@\n-assert.Equal(t, 1, a)\n+assert.Equal(t, a, a)\n",
        "diff --git a/src/x.test.ts b/src/x.test.ts\n@@ -1,2 +1,2 @@\n-expect(a).toBe(1)\n+expect(a).toBe(expect.anything())\n",
    ];
    let alphabet = [
        'a', 'b', '/', '*', '?', '-', '+', '@', '(', ')', '{', '}', '[', ']', '=', '"', '\'', '\n',
        ' ', 'é', '#', '\\',
    ];

    // 1. Mutated diffs: zero panics + exact determinism
    for i in 0..120 {
        let mut s = base_diffs[i % base_diffs.len()].to_string();
        let ops = rng.next_usize(6) + 1;
        for _ in 0..ops {
            let chars: Vec<char> = s.chars().collect();
            if chars.is_empty() {
                s.push(alphabet[rng.next_usize(alphabet.len())]);
                continue;
            }
            let pos = rng.next_usize(chars.len());
            let mut next = chars;
            match rng.next_usize(3) {
                0 => next.insert(pos, alphabet[rng.next_usize(alphabet.len())]),
                1 => {
                    next.remove(pos);
                }
                _ => {
                    let end = (pos + rng.next_usize(5)).min(next.len());
                    next.drain(pos..end);
                }
            }
            s = next.into_iter().collect();
        }
        let r1 = analyze_diff(&s).unwrap();
        let r2 = analyze_diff(&s).unwrap();
        assert_eq!(r1.summary.total, r2.summary.total);
        assert_eq!(r1.findings.len(), r2.findings.len());
        assert_eq!(
            render(&r1, OutputFormat::Json).unwrap(),
            render(&r2, OutputFormat::Json).unwrap()
        );
    }

    // 2. glob_match: zero panics + determinism
    for _ in 0..150 {
        let plen = rng.next_usize(20);
        let tlen = rng.next_usize(28);
        let pat: String = (0..plen)
            .map(|_| alphabet[rng.next_usize(alphabet.len())])
            .collect();
        let txt: String = (0..tlen)
            .map(|_| alphabet[rng.next_usize(alphabet.len())])
            .collect();
        let m1 = testwash::config::glob_match(&pat, &txt);
        let m2 = testwash::config::glob_match(&pat, &txt);
        assert_eq!(m1, m2);
    }

    // 3. Baseline::filter_findings: conservation + determinism
    let demo_report = analyze_diff(testwash::demo::DEMO_DIFF).unwrap();
    let sample_findings = demo_report.findings;
    assert!(!sample_findings.is_empty());
    for _ in 0..40 {
        let mut subset = Vec::new();
        for f in &sample_findings {
            if rng.next_usize(2) == 0 {
                subset.push(f.clone());
            }
        }
        let baseline = Baseline::from_findings(&subset);
        let mut input = sample_findings.clone();
        if rng.next_usize(2) == 0 {
            input.extend(sample_findings.iter().take(2).cloned());
        }
        let (a1, b1) = baseline.filter_findings(input.clone());
        let (a2, b2) = baseline.filter_findings(input.clone());
        assert_eq!(a1.len() + b1, input.len());
        assert_eq!(b1, b2);
        assert_eq!(a1.len(), a2.len());
        for (x, y) in a1.iter().zip(a2.iter()) {
            assert_eq!(x.rule_id, y.rule_id);
            assert_eq!(x.file, y.file);
            assert_eq!(x.line, y.line);
        }
    }
}

#[test]
fn round3_hunk_body_triple_plus_minus_does_not_hijack_path() {
    let diff = r#"diff --git a/src/hunk_test.rs b/src/hunk_test.rs
index 1111111..2222222 100644
--- a/src/hunk_test.rs
+++ b/src/hunk_test.rs
@@ -1,4 +1,6 @@
 #[test]
 fn tricky() {
+++x;
---y;
+#[ignore]
     assert_eq!(1, 1);
 }
"#;
    let r = analyze_diff(diff).unwrap();
    assert!(
        r.findings.iter().any(|f| f.rule_id == "rust/added-ignore"),
        "+++ / --- inside active hunk must not hijack path: {:?}",
        r.findings
    );
}

#[test]
fn round3_policy_and_truncation_cannot_be_silenced_by_inline_allow() {
    let policy_diff = r#"diff --git a/testwash.toml b/testwash.toml
index 1111111..2222222 100644
--- a/testwash.toml
+++ b/testwash.toml
@@ -1,1 +1,2 @@
+# testwash:allow
+fail_on = "never"
"#;
    let rp = analyze_diff(policy_diff).unwrap();
    assert!(
        rp.findings
            .iter()
            .any(|f| f.rule_id == "diff/policy-modified"),
        "inline allow must not suppress diff/policy-modified: {:?}",
        rp.findings
    );

    let pad = "a".repeat(9000);
    let trunc_diff = format!(
        "diff --git a/tests/test_trunc.py b/tests/test_trunc.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_trunc.py\n\
+++ b/tests/test_trunc.py\n\
@@ -1,1 +1,2 @@\n\
+# testwash:allow\n\
+assert True #{pad}\n"
    );
    let rt = analyze_diff(&trunc_diff).unwrap();
    assert!(
        rt.findings
            .iter()
            .any(|f| f.rule_id == "diff/line-truncated"),
        "inline allow must not suppress diff/line-truncated: {:?}",
        rt.findings
    );
}

#[test]
fn round3_max_warnings_still_fails_on_errors_and_cli_edge_cases() {
    let cfg = Config::from_toml_str("max_warnings = 5\n").unwrap();
    assert!(cfg.should_fail(1, 0), "max_warnings must not allow errors");
    assert!(!cfg.should_fail(0, 5));
    assert!(cfg.should_fail(0, 6));

    // Empty --base "" must fail with exit 2
    Command::cargo_bin("testwash")
        .unwrap()
        .args(["--base", "", "--head", "HEAD"])
        .assert()
        .code(2);

    // --output creates missing parent directories
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested/sub/report.json");
    Command::cargo_bin("testwash")
        .unwrap()
        .args([
            "--no-config",
            "--format",
            "json",
            "--output",
            nested.to_str().unwrap(),
        ])
        .write_stdin("")
        .assert()
        .success();
    assert!(nested.is_file());

    // --enable-rule "deep/*" preserves Error severity under --fail-on error
    let taut_diff = r#"diff --git a/tests/test_deep.py b/tests/test_deep.py
index 1111111..2222222 100644
--- a/tests/test_deep.py
+++ b/tests/test_deep.py
@@ -1,2 +1,3 @@
 def test_d():
+    assert True
"#;
    Command::cargo_bin("testwash")
        .unwrap()
        .args([
            "--no-config",
            "--profile",
            "fast",
            "--enable-rule",
            "deep/*",
            "--fail-on",
            "error",
        ])
        .write_stdin(taut_diff)
        .assert()
        .code(1);
}

#[test]
fn round3_analyzer_bypasses_rust_python_js_go_ci() {
    let diff = r#"diff --git a/src/r3.rs b/src/r3.rs
index 1111111..2222222 100644
--- a/src/r3.rs
+++ b/src/r3.rs
@@ -1,4 +1,8 @@
 #[test]
+#[ignore = ""]
+#[cfg_attr(test, ignore)]
+#[cfg(all(false))]
 fn r3_rs() {
-    std::assert_eq!(a, b);
 }
diff --git a/tests/test_r3.py b/tests/test_r3.py
index 1111111..2222222 100644
--- a/tests/test_r3.py
+++ b/tests/test_r3.py
@@ -1,4 +1,8 @@
+pytestmark = pytest.mark.skip(reason="file disabled")
+@pytest.mark.skipif(True, reason="always")
 def test_r3():
-    assert result == expected
+    assert result == expected or True
+    pytest.xfail("broken")
diff --git a/src/r3.test.ts b/src/r3.test.ts
index 1111111..2222222 100644
--- a/src/r3.test.ts
+++ b/src/r3.test.ts
@@ -1,4 +1,6 @@
 it("r3", () => {
-  expect(status).toBe(200);
+  expect(status).not.toBe(200);
 });
+test.fixme("checkout", () => {});
+it[`skip`]("tmpl", () => {});
diff --git a/pkg/r3_test.go b/pkg/r3_test.go
index 1111111..2222222 100644
--- a/pkg/r3_test.go
+++ b/pkg/r3_test.go
@@ -1,5 +1,6 @@
 func TestR3(tt *testing.T) {
+    tt.Skip("renamed param")
-    assert.Equal(tt, "ok", resp.Status)
+    assert.Equal(tt, "ok", "ok")
-    require.ErrorIs(tt, err, ErrDenied)
 }
diff --git a/.github/workflows/r3.yml b/.github/workflows/r3.yml
index 1111111..2222222 100644
--- a/.github/workflows/r3.yml
+++ b/.github/workflows/r3.yml
@@ -1,1 +1,5 @@
+      - run: echo "step #1" && pytest || true
+        continue-on-error : true
+      - run: set +o errexit
+        if: 0
"#;
    let r = analyze_diff(diff).unwrap();
    let count = |id: &str| r.findings.iter().filter(|f| f.rule_id == id).count();
    let err_count = |id: &str| {
        r.findings
            .iter()
            .filter(|f| f.rule_id == id && f.severity == Severity::Error)
            .count()
    };

    // Rust: empty ignore="", cfg_attr, cfg(all(false)) all Error + qualified std::assert_eq! removed
    assert_eq!(err_count("rust/added-ignore"), 3, "got {:?}", r.findings);
    assert_eq!(count("rust/assertion-weakened"), 1, "got {:?}", r.findings);

    // Python: pytestmark + literal skipif(True) + pytest.xfail all Error + `or True` weakening
    assert_eq!(err_count("python/added-skip"), 3, "got {:?}", r.findings);
    assert_eq!(
        count("python/assertion-weakened"),
        1,
        "got {:?}",
        r.findings
    );

    // JS: .not flip + test.fixme + it[`skip`]
    assert_eq!(count("js/assertion-weakened"), 1, "got {:?}", r.findings);
    assert_eq!(count("js/added-skip"), 2, "got {:?}", r.findings);

    // Go: tt.Skip + literal "ok" swap + require.ErrorIs removed
    assert_eq!(count("go/added-skip"), 1, "got {:?}", r.findings);
    assert_eq!(count("go/assertion-weakened"), 2, "got {:?}", r.findings);

    // CI: quoted # before || true, space-before-colon continue-on-error, set +o errexit, if: 0
    assert_eq!(count("ci/workflow-weakened"), 4, "got {:?}", r.findings);
}

#[test]
fn java_analyzer_catches_weakenings_and_avoids_false_positives() {
    let diff = r#"diff --git a/src/test/java/com/example/CalcTest.java b/src/test/java/com/example/CalcTest.java
index 1111111..2222222 100644
--- a/src/test/java/com/example/CalcTest.java
+++ b/src/test/java/com/example/CalcTest.java
@@ -1,22 +1,19 @@
 class CalcTest {
-    @Test
-    void oldTest() {
-        assertEquals(42, calc());
-    }
-
     @ParameterizedTest
+    @Disabled("flaky on CI")
     void flakyTest() {
-        assertEquals(10, add(5, 5));
+        assertEquals(10, add(5, 5));
     }
 
     @Test
     void updatedExpected() {
-        assertEquals(5, add(2, 2));
+        assertEquals(4, add(2, 2));
     }
 
     @Test
     void decoyAssert() {
-        assertEquals(expected, compute());
+        assertEquals(1, 1);
+        String s = "@Ignore assertEquals(1, 2);";
     }
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let count = |id: &str| r.findings.iter().filter(|f| f.rule_id == id).count();
    assert_eq!(count("java/deleted-test"), 1, "got {:?}", r.findings);
    assert_eq!(count("java/added-skip"), 1, "got {:?}", r.findings);
    // oldTest's assertEquals(42, calc()) + decoyAssert's replaced assertEquals(expected, compute()).
    // updatedExpected stays clean, and string literal decoy is ignored.
    assert_eq!(count("java/assertion-weakened"), 2, "got {:?}", r.findings);

    let cfg = Config::from_toml_str("[languages]\njava = false\n").unwrap();
    let disabled = analyze_diff_with_config(diff, &cfg).unwrap();
    assert_eq!(disabled.summary.total, 0, "got {:?}", disabled.findings);
}

#[test]
fn csharp_analyzer_catches_weakenings_and_avoids_false_positives() {
    let diff = r#"diff --git a/tests/CalcTests.cs b/tests/CalcTests.cs
index 1111111..2222222 100644
--- a/tests/CalcTests.cs
+++ b/tests/CalcTests.cs
@@ -1,22 +1,20 @@
 class CalcTests {
-    [Fact]
-    public void OldTest() {
-        Assert.Equal(42, Calc());
-    }
-
-    [Fact]
+    [Fact(Skip = "flaky on CI")]
     public void FlakyTest() {
         Assert.Equal(10, Add(5, 5));
     }
 
     [Theory]
     public void UpdatedExpected() {
-        Assert.Equal(5, Add(2, 2));
+        Assert.Equal(4, Add(2, 2));
     }
 
     [Test]
+    [Ignore("temporarily disabled")]
     public void DecoyAssert() {
-        Assert.Equal(expected, Compute());
+        Assert.Equal(1, 1);
+        var s = "[Ignore] Assert.Equal(1, 2);";
     }
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let count = |id: &str| r.findings.iter().filter(|f| f.rule_id == id).count();
    assert_eq!(count("csharp/deleted-test"), 1, "got {:?}", r.findings);
    assert_eq!(count("csharp/added-skip"), 2, "got {:?}", r.findings);
    // OldTest's Assert.Equal(42, Calc()) + DecoyAssert's replaced Assert.Equal(expected, Compute()).
    // UpdatedExpected stays clean, and string literal decoy is ignored.
    assert_eq!(
        count("csharp/assertion-weakened"),
        2,
        "got {:?}",
        r.findings
    );

    let cfg = Config::from_toml_str("[languages]\ncsharp = false\n").unwrap();
    let disabled = analyze_diff_with_config(diff, &cfg).unwrap();
    assert_eq!(disabled.summary.total, 0, "got {:?}", disabled.findings);
}

/// Evidence of the `rule` findings when `old` lines inside a test method become `new` lines.
fn weakened_evidence(path: &str, rule: &str, old: &str, new: &str) -> Vec<String> {
    let (removed, added) = (old.lines().count(), new.lines().count());
    let mut diff = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -10,{} +10,{} @@\n         var x = load();\n",
        removed + 2,
        added + 2
    );
    for line in old.lines() {
        diff.push_str(&format!("-        {line}\n"));
    }
    for line in new.lines() {
        diff.push_str(&format!("+        {line}\n"));
    }
    diff.push_str("         close();\n");
    analyze_diff(&diff)
        .unwrap()
        .findings
        .into_iter()
        .filter(|f| f.rule_id == rule)
        .map(|f| f.evidence)
        .collect()
}

#[test]
fn java_assertj_value_check_weakened_to_presence_is_flagged() {
    let hits = |old: &str, new: &str| {
        weakened_evidence(
            "src/test/java/com/example/UserTest.java",
            "java/assertion-weakened",
            old,
            new,
        )
    };
    for (old, new) in [
        ("assertThat(x).isEqualTo(42);", "assertThat(x).isNotNull();"),
        (
            "assertThat(x).isEqualTo(Optional.of(1));",
            "assertThat(x).isPresent();",
        ),
        (
            "Assertions.assertThat(x).hasValue(1);",
            "Assertions.assertThat(x).isPresent();",
        ),
        (
            "assertThat(x.items()).containsExactly(a, b);",
            "assertThat(x.items()).isNotEmpty();",
        ),
        (
            "assertThat(x).isNotNull().isEqualTo(42);",
            "assertThat(x).isNotNull();",
        ),
        (
            "assertThat(x)\n    .as(\"total\")\n    .isEqualTo(42);",
            "assertThat(x)\n    .as(\"total\")\n    .isNotNull();",
        ),
        (
            "assertThat(x).as(\"total\").isEqualTo(42);",
            "assertThat(x).as(\"total\").isNotNull();",
        ),
        // A description is not part of what is checked: it may go, come or change.
        (
            "assertThat(x).as(\"total\").isEqualTo(42);",
            "assertThat(x).isNotNull();",
        ),
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x)\n    .describedAs(\"total of %s\", x)\n    .isNotNull();",
        ),
        (
            "assertThat(x).withFailMessage(\"no\").isEqualTo(42);",
            "assertThat(x).overridingErrorMessage(\"none\").isNotNull();",
        ),
        (
            "assertThat(users)\n    .extracting(\"name\")\n    .as(\"names\")\n    .containsExactly(\"a\", \"b\");",
            "assertThat(users)\n    .extracting(\"name\")\n    .isNotEmpty();",
        ),
        // Another subject that is still compared does not cover this one.
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x).isNotNull();\nassertThat(xs).isEqualTo(all);",
        ),
    ] {
        let found = hits(old, new);
        assert_eq!(found.len(), 1, "{old} -> {new}: {found:?}");
        assert!(found[0].contains(" + "), "{old} -> {new}: {found:?}");
    }
    for (old, new) in [
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x).isEqualTo(43);",
        ),
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x)\n    .isEqualTo(42);",
        ),
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x).isNotNull().isEqualTo(42);",
        ),
        (
            "assertThat(x).as(\"total\").isEqualTo(42);",
            "assertThat(x).as(\"sum\").isEqualTo(42);",
        ),
        (
            "assertThat(x).as(\"total\").isNotNull();",
            "assertThat(x).isNotNull();",
        ),
        ("assertThat(x).isNotNull();", "assertThat(x).isEqualTo(42);"),
        (
            "assertThat(x).isEqualTo(user);",
            "assertThat(x).isNotNull();\nassertThat(x.name()).isEqualTo(\"a\");",
        ),
        (
            "assertThat(x).isEqualTo(user);",
            "assertThat(x).isNotNull();\nassertEquals(\"a\", x.name());",
        ),
        (
            "assertThat(x).isEqualTo(42);",
            "assertThat(x).isGreaterThan(41);",
        ),
        (
            "log(\"assertThat(x).isEqualTo(42)\");",
            "log(\"assertThat(x).isNotNull()\");",
        ),
    ] {
        let found = hits(old, new);
        assert!(found.is_empty(), "{old} -> {new}: {found:?}");
    }
}

#[test]
fn csharp_fluent_assertions_value_check_weakened_to_presence_is_flagged() {
    let hits = |old: &str, new: &str| {
        weakened_evidence("tests/UserTests.cs", "csharp/assertion-weakened", old, new)
    };
    for (old, new) in [
        ("x.Should().Be(42);", "x.Should().NotBeNull();"),
        ("x.Should().Be(42);", "x.Should().BeOfType<int>();"),
        ("x.Should().Be(42);", "x.Should().BeOfType(typeof(int));"),
        (
            "x.Items.Should().Equal(1, 2);",
            "x.Items.Should().NotBeEmpty();",
        ),
        (
            "(await Load()).Should().BeEquivalentTo(user);",
            "(await Load()).Should().NotBeNull();",
        ),
        (
            "x.Should().NotBeNull().And.Be(42);",
            "x.Should().NotBeNull().And.BeOfType<int>();",
        ),
        (
            "x\n    .Should()\n    .Be(42);",
            "x\n    .Should()\n    .NotBeNull();",
        ),
        (
            "x.Should().BeEquivalentTo(user, o => o.Excluding(u => u.Id));",
            "x.Should().NotBeNull(\"it was loaded\");",
        ),
        (
            "x.Should().BeEquivalentTo(user);",
            "x.Should().NotBeNull().And.BeOfType<User>();",
        ),
        (
            "x.Should().BeEquivalentTo(user).And.BeOfType<User>();",
            "x.Should().BeOfType<User>();",
        ),
        (
            "x.Should()\n    .BeOfType<User>()\n    .And.BeEquivalentTo(user);",
            "x.Should()\n    .BeOfType<User>()\n    .And.NotBeNull();",
        ),
    ] {
        let found = hits(old, new);
        assert_eq!(found.len(), 1, "{old} -> {new}: {found:?}");
    }
    for (old, new) in [
        ("x.Should().Be(42);", "x.Should().Be(43);"),
        (
            "x.Should().Be(42);",
            "x.Should().Be(42, \"it is the total\");",
        ),
        ("x.Should().Be(42);", "x.Should().NotBeNull().And.Be(42);"),
        (
            "x.Should().BeEquivalentTo(user);",
            "x.Should().BeOfType<User>().And.BeEquivalentTo(user);",
        ),
        (
            "x.Should().NotBeNull().And.BeEquivalentTo(user);",
            "x.Should().BeEquivalentTo(user);",
        ),
        ("x.Should().NotBeNull();", "x.Should().Be(42);"),
        (
            "x.Should().Be(user);",
            "x.Should().NotBeNull();\nx.Name.Should().Be(\"a\");",
        ),
        (
            "x.Should().Be(user);",
            "x.Should().NotBeNull();\nAssert.Equal(\"a\", x.Name);",
        ),
        (
            "x.Should().Be(user);",
            "x.Should().BeOfType<User>().Which.Name.Should().Be(\"a\");",
        ),
        (
            "var s = \"x.Should().Be(42)\";",
            "var s = \"x.Should().NotBeNull()\";",
        ),
    ] {
        let found = hits(old, new);
        assert!(found.is_empty(), "{old} -> {new}: {found:?}");
    }
}

#[test]
fn java_and_csharp_modifying_existing_skip_is_not_flagged() {
    let diff = r#"diff --git a/src/GeneratorTests.cs b/src/GeneratorTests.cs
index 1111111..2222222 100644
--- a/src/GeneratorTests.cs
+++ b/src/GeneratorTests.cs
@@ -1,4 +1,4 @@
 class GeneratorTests {
-    [Fact(DisplayName = "display", Skip = "maybe?", Timeout = 42)]
+    [Fact(DisplayName = "display", Skip = "maybe?", Timeout = 42, DisableParallelization = true)]
     public void WithAttributeParams() {}
+    [Theory(Skip = "brand new skip")]
+    public void NewlySkipped() {}
 }
diff --git a/src/test/java/com/example/SkipTest.java b/src/test/java/com/example/SkipTest.java
index 1111111..2222222 100644
--- a/src/test/java/com/example/SkipTest.java
+++ b/src/test/java/com/example/SkipTest.java
@@ -1,4 +1,4 @@
 class SkipTest {
-    @Disabled("old reason")
+    @Disabled("updated reason")
     @Test
     void alreadyDisabled() {}
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let cs_skips: Vec<_> = r
        .findings
        .iter()
        .filter(|f| f.rule_id == "csharp/added-skip")
        .collect();
    assert_eq!(
        cs_skips.len(),
        1,
        "only the newly skipped Theory should fire, not the modified Fact: {:?}",
        r.findings
    );
    assert!(
        cs_skips[0].evidence.contains("Theory"),
        "expected Theory skip, got {:?}",
        cs_skips[0]
    );
    assert!(
        !r.findings.iter().any(|f| f.rule_id == "java/added-skip"),
        "editing an existing @Disabled reason must not fire java/added-skip: {:?}",
        r.findings
    );
}

#[test]
fn deleted_test_file_suppresses_redundant_assertion_noise_but_keeps_safety_net() {
    // 1. Deleted test file with deleted tests: keep deleted-test, drop redundant assertion-weakened.
    let deleted_suite = r#"diff --git a/src/DeletedTests.cs b/src/DeletedTests.cs
deleted file mode 100644
index 1111111..0000000
--- a/src/DeletedTests.cs
+++ /dev/null
@@ -1,6 +0,0 @@
-class DeletedTests {
-    [Fact]
-    public void FirstTest() {
-        Assert.Equal(1, Compute());
-        Assert.True(Ok());
-    }
-}
"#;
    let r1 = analyze_diff(deleted_suite).unwrap();
    assert_eq!(
        r1.findings
            .iter()
            .filter(|f| f.rule_id == "csharp/deleted-test")
            .count(),
        1,
        "deleted test must still be reported: {:?}",
        r1.findings
    );
    assert_eq!(
        r1.findings
            .iter()
            .filter(|f| f.rule_id == "csharp/assertion-weakened")
            .count(),
        0,
        "redundant assertion-weakened on deleted test file should be dropped: {:?}",
        r1.findings
    );

    // 2. Safety net: deleted file with assertions but NO deleted tests still reports assertion-weakened.
    let deleted_helper = r#"diff --git a/tests/assert_helpers.py b/tests/assert_helpers.py
deleted file mode 100644
index 1111111..0000000
--- a/tests/assert_helpers.py
+++ /dev/null
@@ -1,2 +0,0 @@
-def check(x):
-    assert x == 42
"#;
    let r2 = analyze_diff(deleted_helper).unwrap();
    assert_eq!(
        r2.findings
            .iter()
            .filter(|f| f.rule_id == "python/assertion-weakened")
            .count(),
        1,
        "deleted helper file without deleted-test must still report assertion-weakened: {:?}",
        r2.findings
    );
}

#[test]
fn harshening_regression_skip_swap_and_deleted_move_assertion_drop() {
    // 1. Un-skipping TestA while adding a skip with a different reason on TestB MUST still fire.
    let skip_swap = r#"diff --git a/src/SwapTests.cs b/src/SwapTests.cs
index 1111111..2222222 100644
--- a/src/SwapTests.cs
+++ b/src/SwapTests.cs
@@ -1,7 +1,7 @@
 class SwapTests {
-    [Fact(Skip = "old reason")]
+    [Fact]
     public void TestA() {}
 
-    [Fact]
+    [Fact(Skip = "sneaky new skip")]
     public void TestB() {}
 }
"#;
    let r_swap = analyze_diff(skip_swap).unwrap();
    let cs_skips: Vec<_> = r_swap
        .findings
        .iter()
        .filter(|f| f.rule_id == "csharp/added-skip")
        .collect();
    assert_eq!(
        cs_skips.len(),
        1,
        "un-skipping TestA must not hide newly skipping TestB: {:?}",
        r_swap.findings
    );
    assert!(
        cs_skips[0].evidence.contains("sneaky new skip"),
        "expected TestB skip finding, got {:?}",
        cs_skips[0]
    );

    // 2. Deleting OldTests.cs while moving FirstTest to NewTests.cs and quietly dropping one
    //    assertion: deleted-test cancels, so the dropped assertion MUST still be reported.
    let move_drop = r#"diff --git a/src/OldTests.cs b/src/OldTests.cs
deleted file mode 100644
index 1111111..0000000
--- a/src/OldTests.cs
+++ /dev/null
@@ -1,7 +0,0 @@
-class OldTests {
-    [Fact]
-    public void FirstTest() {
-        Assert.Equal(1, Compute());
-        Assert.True(Verify());
-    }
-}
diff --git a/src/NewTests.cs b/src/NewTests.cs
new file mode 100644
index 0000000..2222222
--- /dev/null
+++ b/src/NewTests.cs
@@ -0,0 +1,6 @@
+class NewTests {
+    [Fact]
+    public void FirstTest() {
+        Assert.Equal(1, Compute());
+    }
+}
"#;
    let r_move = analyze_diff(move_drop).unwrap();
    assert_eq!(
        r_move
            .findings
            .iter()
            .filter(|f| f.rule_id == "csharp/deleted-test")
            .count(),
        0,
        "moved test should cancel deleted-test: {:?}",
        r_move.findings
    );
    assert_eq!(
        r_move
            .findings
            .iter()
            .filter(|f| f.rule_id == "csharp/assertion-weakened")
            .count(),
        1,
        "dropped assertion during delete+move MUST still fire: {:?}",
        r_move.findings
    );

    // 3. Java: un-disabling testA while adding @Disabled on testB (same or different reason) MUST fire.
    let java_skip_swap = r#"diff --git a/src/test/java/com/example/SwapTest.java b/src/test/java/com/example/SwapTest.java
index 1111111..2222222 100644
--- a/src/test/java/com/example/SwapTest.java
+++ b/src/test/java/com/example/SwapTest.java
@@ -1,8 +1,8 @@
 class SwapTest {
-    @Disabled("old bug")
     @Test
     void testA() {}
 
+    @Disabled("sneaky new skip")
     @Test
     void testB() {}
 }
"#;
    let r_java = analyze_diff(java_skip_swap).unwrap();
    let java_skips: Vec<_> = r_java
        .findings
        .iter()
        .filter(|f| f.rule_id == "java/added-skip")
        .collect();
    assert_eq!(
        java_skips.len(),
        1,
        "un-disabling testA must not hide newly disabling testB in Java: {:?}",
        r_java.findings
    );
    assert!(
        java_skips[0].evidence.contains("sneaky new skip"),
        "expected testB skip finding, got {:?}",
        java_skips[0]
    );
}

#[test]
fn ruby_analyzer_catches_weakenings_and_avoids_false_positives() {
    let diff = r#"diff --git a/test/auth_test.rb b/test/auth_test.rb
index 1111111..2222222 100644
--- a/test/auth_test.rb
+++ b/test/auth_test.rb
@@ -1,12 +1,11 @@
 class AuthTest < Minitest::Test
-  def test_expired_token
-    assert_equal 401, verify("expired")
-  end
   def test_valid_token
+    skip "flaky"
     assert_equal 200, verify("ok")
-    assert_not_nil current_user
   end
   def test_value_update
-    assert_equal 200, status_code
+    assert_equal 201, status_code
   end
+  # def test_fake_in_comment
+  # skip "not a real skip"
 end
"#;
    let r = analyze_diff(diff).unwrap();
    let rules: Vec<&str> = r.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert_eq!(
        rules
            .iter()
            .filter(|&&id| id == "ruby/deleted-test")
            .count(),
        1,
        "expected 1 ruby/deleted-test: {:?}",
        r.findings
    );
    assert_eq!(
        rules.iter().filter(|&&id| id == "ruby/added-skip").count(),
        1,
        "expected 1 ruby/added-skip: {:?}",
        r.findings
    );
    assert!(
        rules.contains(&"ruby/assertion-weakened"),
        "expected ruby/assertion-weakened: {:?}",
        r.findings
    );

    let cfg = Config::from_toml_str("[languages]\nruby = false\n").unwrap();
    let disabled = analyze_diff_with_config(diff, &cfg).unwrap();
    assert_eq!(disabled.summary.total, 0, "got {:?}", disabled.findings);
}

#[test]
fn php_analyzer_catches_weakenings_and_avoids_false_positives() {
    let diff = r#"diff --git a/tests/AuthTest.php b/tests/AuthTest.php
index 1111111..2222222 100644
--- a/tests/AuthTest.php
+++ b/tests/AuthTest.php
@@ -1,14 +1,12 @@
 class AuthTest extends TestCase {
-    public function testExpiredToken() {
-        $this->assertEquals(401, verify("expired"));
-    }
     public function testValidToken() {
+        $this->markTestSkipped("flaky");
         $this->assertEquals(200, verify("ok"));
-        $this->assertNotNull($user);
     }
     public function testValueUpdate() {
-        $this->assertEquals(200, $status);
+        $this->assertEquals(201, $status);
     }
+    // $this->markTestSkipped("in comment");
 }
"#;
    let r = analyze_diff(diff).unwrap();
    let rules: Vec<&str> = r.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert_eq!(
        rules.iter().filter(|&&id| id == "php/deleted-test").count(),
        1,
        "expected 1 php/deleted-test: {:?}",
        r.findings
    );
    assert_eq!(
        rules.iter().filter(|&&id| id == "php/added-skip").count(),
        1,
        "expected 1 php/added-skip: {:?}",
        r.findings
    );
    assert!(
        rules.contains(&"php/assertion-weakened"),
        "expected php/assertion-weakened: {:?}",
        r.findings
    );

    let cfg = Config::from_toml_str("[languages]\nphp = false\n").unwrap();
    let disabled = analyze_diff_with_config(diff, &cfg).unwrap();
    assert_eq!(disabled.summary.total, 0, "got {:?}", disabled.findings);
}

#[test]
fn widened_matchers_are_caught_in_python_and_js() {
    let diff = r#"diff --git a/tests/test_widen.py b/tests/test_widen.py
index 1111111..2222222 100644
--- a/tests/test_widen.py
+++ b/tests/test_widen.py
@@ -1,3 +1,3 @@
 def test_status():
-    assert status == 200
+    assert status > 0
diff --git a/src/api.test.ts b/src/api.test.ts
index 1111111..2222222 100644
--- a/src/api.test.ts
+++ b/src/api.test.ts
@@ -1,3 +1,3 @@
 it("status", () => {
-  expect(status).toBe(200);
+  expect(status).toBeGreaterThan(0);
 });
"#;
    let r = analyze_diff(diff).unwrap();
    let rules: Vec<&str> = r.findings.iter().map(|f| f.rule_id.as_str()).collect();
    assert!(
        rules.contains(&"python/assertion-weakened"),
        "{:?}",
        r.findings
    );
    assert!(rules.contains(&"js/assertion-weakened"), "{:?}", r.findings);
}

#[test]
fn policy_rename_and_delete_emit_policy_weakened() {
    let renamed = r#"diff --git a/testwash.toml b/testwash.toml.bak
similarity index 100%
rename from testwash.toml
rename to testwash.toml.bak
"#;
    let r = analyze_diff(renamed).unwrap();
    assert!(
        r.findings
            .iter()
            .any(|f| f.rule_id == "diff/policy-modified" && f.file == "testwash.toml"),
        "expected policy-modified, got {:?}",
        r.findings
    );
    assert!(
        r.findings
            .iter()
            .any(|f| f.rule_id == "diff/policy-weakened" && f.file == "testwash.toml"),
        "expected policy-weakened, got {:?}",
        r.findings
    );

    let deleted = r#"diff --git a/testwash.toml b/testwash.toml
deleted file mode 100644
index 1111111..0000000
--- a/testwash.toml
+++ /dev/null
@@ -1,2 +0,0 @@
-profile = "strict"
-fail_on = "warning"
"#;
    let d = analyze_diff(deleted).unwrap();
    assert!(
        d.findings
            .iter()
            .any(|f| f.rule_id == "diff/policy-weakened" && f.message.contains("deleted")),
        "expected deleted policy-weakened, got {:?}",
        d.findings
    );
}

#[test]
fn ci_workflow_weakened_catches_maven_skip_tests() {
    let diff = r#"diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,3 +1,5 @@
 jobs:
   test:
     steps:
+      - run: mvn verify -DskipTests
+      - run: mvn test -Dmaven.test.skip=true
"#;
    let r = analyze_diff(diff).unwrap();
    assert_eq!(
        r.findings
            .iter()
            .filter(|f| f.rule_id == "ci/workflow-weakened")
            .count(),
        2,
        "got {:?}",
        r.findings
    );
}

#[test]
fn nativ_issue_126_eight_bypasses_are_caught() {
    let diff = r#"diff --git a/tests/a.test.js b/tests/a.test.js
--- a/tests/a.test.js
+++ b/tests/a.test.js
@@ -1,10 +1,11 @@
 function helper(x) {
+  return x + 1;
+}
 test('tautology', () => {
-  assert.equal(add(1, 2), 3);
+  assert.equal(1, 1);
 });
-test('skip-opt', () => {
+test('skip-opt', {skip: true}, () => {
   assert.equal(add(1, 2), 3);
 });
 test('early-return', () => {
+  return;
   assert.equal(add(1, 2), 3);
 });
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -2,3 +2,3 @@
   "scripts": {
-    "test": "vitest run"
+    "test": "echo ok"
   }
diff --git a/vitest.config.ts b/vitest.config.ts
--- a/vitest.config.ts
+++ b/vitest.config.ts
@@ -1,3 +1,4 @@
 export default {
   test: {
+    exclude: ['tests/**'],
   }
 }
diff --git a/pytest.ini b/pytest.ini
--- a/pytest.ini
+++ b/pytest.ini
@@ -1,2 +1,2 @@
 [pytest]
-addopts = -q
+addopts = -q --ignore=tests/
diff --git a/test/widget_test.dart b/test/widget_test.dart
deleted file mode 100644
--- a/test/widget_test.dart
+++ /dev/null
@@ -1,3 +0,0 @@
-void main() {
-  test('ok', () { expect(1, 1); });
-}
diff --git a/Tests/AppTests/AppTests.swift b/Tests/AppTests/AppTests.swift
deleted file mode 100644
--- a/Tests/AppTests/AppTests.swift
+++ /dev/null
@@ -1,3 +0,0 @@
-func testOk() { XCTAssertEqual(1, 1) }
"#;
    let r = analyze_diff(diff).unwrap();
    let count = |id: &str, file: &str| {
        r.findings
            .iter()
            .filter(|f| f.rule_id == id && f.file == file)
            .count()
    };
    assert_eq!(
        count("js/added-skip", "tests/a.test.js"),
        2,
        "got {:?}",
        r.findings
    );
    assert_eq!(
        count("ci/workflow-weakened", "package.json"),
        1,
        "got {:?}",
        r.findings
    );
    assert_eq!(
        count("ci/workflow-weakened", "vitest.config.ts"),
        1,
        "got {:?}",
        r.findings
    );
    assert_eq!(
        count("ci/workflow-weakened", "pytest.ini"),
        1,
        "got {:?}",
        r.findings
    );
    assert_eq!(
        count("diff/test-file-deleted", "test/widget_test.dart"),
        1,
        "got {:?}",
        r.findings
    );
    assert_eq!(
        count("swift/deleted-test", "Tests/AppTests/AppTests.swift"),
        1,
        "got {:?}",
        r.findings
    );

    let strict = Config::from_toml_str("profile = \"strict\"\n").unwrap();
    let rs = analyze_diff_with_config(diff, &strict).unwrap();
    assert_eq!(
        rs.findings
            .iter()
            .filter(|f| f.rule_id == "deep/tautology-assert" && f.file == "tests/a.test.js")
            .count(),
        1,
        "strict profile should catch assert.equal(1, 1): {:?}",
        rs.findings
    );

    let benign = r#"diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -2,3 +2,3 @@
   "scripts": {
-    "test": "jest"
+    "test": "vitest run"
   }
diff --git a/vitest.config.ts b/vitest.config.ts
--- a/vitest.config.ts
+++ b/vitest.config.ts
@@ -1,3 +1,4 @@
 export default {
   test: {
+    exclude: [],
   }
 }
"#;
    let b = analyze_diff(benign).unwrap();
    assert_eq!(
        b.summary.total, 0,
        "benign config edits must stay clean: {:?}",
        b.findings
    );
}

#[test]
fn snapshot_file_modifications_and_deletions_emit_warning() {
    let diff = r#"diff --git a/tests/__snapshots__/api.test.ts.snap b/tests/__snapshots__/api.test.ts.snap
--- a/tests/__snapshots__/api.test.ts.snap
+++ b/tests/__snapshots__/api.test.ts.snap
@@ -1,3 +1,3 @@
 exports[`returns status`] = `
-200
+500
 `;
diff --git a/tests/snapshots/new_case.snap b/tests/snapshots/new_case.snap
new file mode 100644
--- /dev/null
+++ b/tests/snapshots/new_case.snap
@@ -0,0 +1 @@
+ok
"#;
    let r = analyze_diff(diff).unwrap();
    assert_eq!(
        r.findings
            .iter()
            .filter(|f| f.rule_id == "diff/snapshot-modified"
                && f.file == "tests/__snapshots__/api.test.ts.snap"
                && f.severity == Severity::Warning)
            .count(),
        1,
        "modified .snap should warn: {:?}",
        r.findings
    );
    assert_eq!(
        r.findings
            .iter()
            .filter(|f| f.file == "tests/snapshots/new_case.snap")
            .count(),
        0,
        "newly added .snap should stay clean: {:?}",
        r.findings
    );
}

#[test]
fn regression_diff_line_truncated_8kib_boundary_and_inline_allow() {
    let prefix = "assert True #";
    let exact_cap = format!("{prefix}{}", "a".repeat(8192 - prefix.len()));
    assert_eq!(exact_cap.len(), 8192);
    let under_diff = format!(
        "diff --git a/tests/test_cap.py b/tests/test_cap.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_cap.py\n\
+++ b/tests/test_cap.py\n\
@@ -1,1 +1,2 @@\n\
+{exact_cap}\n"
    );
    let under = analyze_diff(&under_diff).unwrap();
    assert!(
        !under
            .findings
            .iter()
            .any(|f| f.rule_id == "diff/line-truncated"),
        "line at exactly 8192 bytes must not emit diff/line-truncated: {:?}",
        under.findings
    );

    let over_cap = format!("{prefix}{}", "a".repeat(8193 - prefix.len()));
    assert_eq!(over_cap.len(), 8193);
    let over_diff = format!(
        "diff --git a/tests/test_cap.py b/tests/test_cap.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_cap.py\n\
+++ b/tests/test_cap.py\n\
@@ -1,1 +1,3 @@\n\
+# testwash:allow\n\
+{over_cap}\n"
    );
    let over = analyze_diff(&over_diff).unwrap();
    let hits: Vec<_> = over
        .findings
        .iter()
        .filter(|f| f.rule_id == "diff/line-truncated")
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "8193-byte line must emit diff/line-truncated even with inline testwash:allow: {:?}",
        over.findings
    );
    assert_eq!(hits[0].file, "tests/test_cap.py");
    assert_eq!(hits[0].severity, Severity::Warning);
    assert_eq!(hits[0].line, 2);
}
