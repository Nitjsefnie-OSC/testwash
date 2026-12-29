pub mod analyzer;
pub mod baseline;
pub mod config;
pub mod demo;
pub mod diff;
pub mod mcp;
pub mod model;
pub mod output;
pub mod policy_diff;
pub mod receipt;
pub mod rules;
pub mod verify;

use std::collections::BTreeSet;

use anyhow::Result;

use crate::analyzer::is_test_path;
use crate::baseline::Baseline;
use crate::config::Config;
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Report, Severity, Summary};

/// Return true only when `testwash:allow` appears inside a real comment (`//`, `#`, `/*`),
/// ignoring comment-like substrings inside quoted strings (e.g., URLs).
fn line_has_allow_comment(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => {
                quote = Some(b);
                i += 1;
            }
            b'#' => {
                return content[i + 1..]
                    .to_ascii_lowercase()
                    .contains("testwash:allow");
            }
            b'/' if i + 1 < bytes.len() && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*') => {
                return content[i + 2..]
                    .to_ascii_lowercase()
                    .contains("testwash:allow");
            }
            _ => i += 1,
        }
    }
    false
}

fn collect_inline_allow_lines(files: &[FileDiff]) -> BTreeSet<(String, usize)> {
    let mut out = BTreeSet::new();
    for file in files {
        let path = file.path().to_string();
        for hunk in &file.hunks {
            for dl in &hunk.lines {
                if dl.kind == LineKind::Added && line_has_allow_comment(&dl.content) {
                    if let Some(ln) = dl.new_line {
                        out.insert((path.clone(), ln));
                        out.insert((path.clone(), ln.saturating_add(1)));
                    }
                }
            }
        }
    }
    out
}

/// Analyze a unified diff string using default settings and return a structured [`Report`].
pub fn analyze_diff(input: &str) -> Result<Report> {
    analyze_diff_with_config(input, &Config::default())
}

/// Analyze a unified diff string with a custom [`Config`] and return a structured [`Report`].
pub fn analyze_diff_with_config(input: &str, config: &Config) -> Result<Report> {
    analyze_diff_with_config_and_baseline(input, config, None)
}

fn collect_diff_hygiene_findings(files: &[FileDiff]) -> Vec<Finding> {
    let mut out = Vec::new();
    for file in files {
        let path = file.path();
        let renamed_from_policy = file
            .renamed_from
            .as_deref()
            .is_some_and(diff::is_policy_path);
        let is_policy = diff::is_policy_path(path);
        if is_policy || renamed_from_policy {
            let report_path = if is_policy {
                path
            } else {
                file.renamed_from.as_deref().unwrap_or(path)
            };
            let line = file
                .hunks
                .first()
                .and_then(|h| {
                    h.lines
                        .iter()
                        .find(|l| l.kind != LineKind::Context)
                        .and_then(|l| l.new_line.or(l.old_line))
                })
                .unwrap_or(1);
            out.push(Finding {
                rule_id: "diff/policy-modified".to_string(),
                severity: Severity::Warning,
                language: Language::Yaml,
                file: report_path.to_string(),
                line,
                message: format!(
                    "Policy/baseline file `{report_path}` was modified — verify checks were not weakened"
                ),
                evidence: report_path.to_string(),
            });
            if (is_policy && file.is_deleted) || (renamed_from_policy && !is_policy) {
                let reason = if file.is_deleted {
                    format!("Policy/baseline file `{report_path}` was deleted")
                } else {
                    format!(
                        "Policy/baseline file `{report_path}` was renamed to non-policy path `{path}`"
                    )
                };
                out.push(Finding {
                    rule_id: "diff/policy-weakened".to_string(),
                    severity: Severity::Error,
                    language: Language::Yaml,
                    file: report_path.to_string(),
                    line,
                    message: reason,
                    evidence: format!("{report_path} -> {path}"),
                });
            }
            if is_policy {
                out.extend(policy_diff::analyze_file(file));
            }
        }
        out.extend(analyzer::ci::analyze_test_config(file));
        if diff::is_test_harness_path(path) {
            let line = file
                .hunks
                .first()
                .and_then(|h| {
                    h.lines
                        .iter()
                        .find(|l| l.kind != LineKind::Context)
                        .and_then(|l| l.new_line.or(l.old_line))
                })
                .unwrap_or(1);
            let msg = if file.is_deleted {
                format!("Shared test harness file `{path}` was deleted — review impact on suite")
            } else {
                format!(
                    "Shared test harness file `{path}` was modified — review fixtures, hooks, and skip rules"
                )
            };
            out.push(Finding {
                rule_id: "diff/harness-modified".to_string(),
                severity: Severity::Warning,
                language: Language::from_path(path).unwrap_or(Language::Yaml),
                file: path.to_string(),
                line,
                message: msg,
                evidence: path.to_string(),
            });
        }
        if diff::is_snapshot_path(path) && !file.is_added {
            let line = file
                .hunks
                .first()
                .and_then(|h| {
                    h.lines
                        .iter()
                        .find(|l| l.kind != LineKind::Context)
                        .and_then(|l| l.new_line.or(l.old_line))
                })
                .unwrap_or(1);
            let msg = if file.is_deleted {
                format!(
                    "Snapshot file `{path}` was deleted — verify expected outputs remain covered"
                )
            } else {
                format!("Snapshot file `{path}` was modified — review updated expectations")
            };
            out.push(Finding {
                rule_id: "diff/snapshot-modified".to_string(),
                severity: Severity::Warning,
                language: Language::Yaml,
                file: path.to_string(),
                line,
                message: msg,
                evidence: path.to_string(),
            });
        }
        if file.is_deleted && is_test_path(path) && Language::from_path(path).is_none() {
            let lower = path.to_ascii_lowercase();
            let is_known_unsupported_test_ext = [
                ".dart", ".swift", ".kt", ".kts", ".m", ".mm", ".scala", ".ex", ".exs", ".zig",
                ".lua", ".hs", ".r", ".t", ".jl", ".clj", ".cljs", ".erl", ".ml",
            ]
            .iter()
            .any(|ext| lower.ends_with(ext));
            if is_known_unsupported_test_ext {
                out.push(Finding {
                    rule_id: "diff/test-file-deleted".to_string(),
                    severity: Severity::Error,
                    language: Language::Yaml,
                    file: path.to_string(),
                    line: 1,
                    message: format!("Test file `{path}` was deleted"),
                    evidence: format!("deleted {path}"),
                });
            }
        }
        if !file.is_deleted && is_test_path(path) && Language::from_path(path).is_none() {
            let lower = path.to_ascii_lowercase();
            let is_kt = lower.ends_with(".kt") || lower.ends_with(".kts");
            let is_swift = lower.ends_with(".swift");
            let is_dart = lower.ends_with(".dart");
            let is_scala = lower.ends_with(".scala");
            let is_elixir = lower.ends_with(".ex") || lower.ends_with(".exs");
            let is_zig = lower.ends_with(".zig");
            let is_lua = lower.ends_with(".lua");
            let is_r = lower.ends_with(".r");
            let is_hs = lower.ends_with(".hs");
            let is_perl = lower.ends_with(".t") || lower.ends_with(".pl");
            let is_julia = lower.ends_with(".jl");
            let is_clojure = lower.ends_with(".clj") || lower.ends_with(".cljs");
            let is_erlang = lower.ends_with(".erl");
            let is_ocaml = lower.ends_with(".ml");
            if is_kt
                || is_swift
                || is_dart
                || is_scala
                || is_elixir
                || is_zig
                || is_lua
                || is_r
                || is_hs
                || is_perl
                || is_julia
                || is_clojure
                || is_erlang
                || is_ocaml
            {
                for hunk in &file.hunks {
                    for dl in &hunk.lines {
                        if dl.kind != LineKind::Added {
                            continue;
                        }
                        let trimmed = dl.content.trim();
                        if trimmed.starts_with("//")
                            || trimmed.starts_with("/*")
                            || ((is_elixir || is_r || is_perl || is_julia)
                                && trimmed.starts_with('#'))
                            || ((is_lua || is_hs) && trimmed.starts_with("--"))
                            || ((is_clojure || is_erlang) && trimmed.starts_with([';', '%']))
                            || (is_ocaml && trimmed.starts_with("(*"))
                        {
                            continue;
                        }
                        let matched = (is_kt
                            && (trimmed.contains("@Ignore") || trimmed.contains("@Disabled")))
                            || (is_swift
                                && (trimmed.contains("XCTSkip(")
                                    || trimmed.contains("XCTSkipIf(")
                                    || trimmed.contains("XCTSkipUnless(")
                                    || trimmed.contains("withKnownIssue(")))
                            || (is_dart
                                && (trimmed.contains("skip: true")
                                    || trimmed.contains("skip: '")
                                    || trimmed.contains("skip: \"")))
                            || (is_scala
                                && (trimmed.contains("@Ignore")
                                    || trimmed.starts_with("ignore(")
                                    || trimmed == "pending"))
                            || (is_elixir
                                && (trimmed.contains("@tag :skip")
                                    || trimmed.contains("@tag skip:")))
                            || (is_zig && trimmed.contains("error.SkipZigTest"))
                            || (is_lua
                                && (trimmed.starts_with("pending(")
                                    || trimmed.contains("it.skip(")
                                    || trimmed.contains("describe.skip(")))
                            || (is_r
                                && (trimmed.starts_with("skip(")
                                    || trimmed.starts_with("skip_if(")
                                    || trimmed.starts_with("skip_if_not(")
                                    || trimmed.starts_with("skip_on_")))
                            || (is_hs
                                && (trimmed == "pending" || trimmed.starts_with("pendingWith ")))
                            || (is_perl
                                && (trimmed.contains("plan skip_all")
                                    || trimmed.starts_with("skip(")
                                    || trimmed.starts_with("skip ")
                                    || trimmed.starts_with("TODO:")))
                            || (is_julia
                                && (trimmed.contains("@test_broken")
                                    || trimmed.contains("@test_skip")))
                            || (is_clojure && trimmed.starts_with("(comment"))
                            || (is_erlang && trimmed.contains("{skip,"))
                            || (is_ocaml
                                && (trimmed.contains("Alcotest.skip")
                                    || trimmed.contains("skip_if ")));
                        if matched {
                            out.push(Finding {
                                rule_id: "diff/added-skip".to_string(),
                                severity: Severity::Warning,
                                language: Language::Yaml,
                                file: path.to_string(),
                                line: dl.new_line.unwrap_or(1),
                                message: format!("Added skip in test file `{trimmed}`"),
                                evidence: trimmed.to_string(),
                            });
                        }
                    }
                }
            }
        }
        if is_test_path(path) && !file.truncated_lines.is_empty() {
            let lang = Language::from_path(path).unwrap_or(Language::Python);
            for &line in &file.truncated_lines {
                out.push(Finding {
                    rule_id: "diff/line-truncated".to_string(),
                    severity: Severity::Warning,
                    language: lang,
                    file: path.to_string(),
                    line,
                    message: "Diff line exceeded 8 KiB parser cap and was not inspected"
                        .to_string(),
                    evidence: format!("line {line} (> 8192 bytes)"),
                });
            }
        }
        if is_hidden_unicode_scope(path) && !file.is_deleted {
            let lang = Language::from_path(path).unwrap_or(Language::Yaml);
            for hunk in &file.hunks {
                for dl in &hunk.lines {
                    if dl.kind != LineKind::Added {
                        continue;
                    }
                    let line_no = dl.new_line.unwrap_or(1);
                    let mut codes: Vec<String> = Vec::new();
                    let mut escaped = String::with_capacity(dl.content.len());
                    for (idx, ch) in dl.content.char_indices() {
                        if hidden_unicode_kind(ch, idx, line_no).is_some() {
                            let tag = format!("U+{:04X}", ch as u32);
                            if !codes.contains(&tag) {
                                codes.push(tag.clone());
                            }
                            escaped.push('[');
                            escaped.push_str(&tag);
                            escaped.push(']');
                        } else {
                            escaped.push(ch);
                        }
                    }
                    if !codes.is_empty() {
                        let list = codes.join(", ");
                        out.push(Finding {
                            rule_id: "diff/hidden-unicode".to_string(),
                            severity: Severity::Error,
                            language: lang,
                            file: path.to_string(),
                            line: line_no,
                            message: format!(
                                "Added line contains hidden Unicode control character(s): {list}"
                            ),
                            evidence: escaped.trim().to_string(),
                        });
                    }
                }
            }
        }
    }
    out
}

fn is_hidden_unicode_scope(path: &str) -> bool {
    is_test_path(path)
        || diff::is_policy_path(path)
        || diff::is_test_config_path(path)
        || diff::is_test_harness_path(path)
        || analyzer::ci::is_ci_config_path(path)
}

fn hidden_unicode_kind(ch: char, byte_offset: usize, line_no: usize) -> Option<&'static str> {
    match ch {
        '\u{202A}'..='\u{202E}' => Some("bidirectional override/embedding"),
        '\u{2066}'..='\u{2069}' => Some("bidirectional isolate"),
        '\u{200B}'..='\u{200F}' => Some("invisible zero-width/directional control"),
        '\u{FEFF}' if !(line_no == 1 && byte_offset == 0) => Some("mid-file byte-order mark"),
        _ => None,
    }
}

fn collect_custom_rule_findings(files: &[FileDiff], config: &Config) -> Vec<Finding> {
    let mut out = Vec::new();
    for rule in &config.custom_rules {
        let Some(severity) = rule
            .severity
            .unwrap_or(crate::config::RuleMode::Warning)
            .to_severity()
        else {
            continue;
        };
        let paths = rule.paths.as_deref().unwrap_or(&[]);
        for file in files {
            let path = file.path();
            if !paths.is_empty() && !paths.iter().any(|pat| config::glob_match(pat, path)) {
                continue;
            }
            let language = Language::from_path(path).unwrap_or(Language::Yaml);
            for hunk in &file.hunks {
                for dl in &hunk.lines {
                    if dl.kind != LineKind::Added {
                        continue;
                    }
                    let trimmed = dl.content.trim();
                    if trimmed.starts_with("//") || trimmed.starts_with('#') {
                        continue;
                    }
                    if !dl.content.contains(&rule.pattern) {
                        continue;
                    }
                    let message = rule.message.clone().unwrap_or_else(|| {
                        format!("Custom rule `{}` matched `{}`", rule.id, rule.pattern)
                    });
                    out.push(Finding {
                        rule_id: rule.id.clone(),
                        severity,
                        language,
                        file: path.to_string(),
                        line: dl.new_line.unwrap_or(1),
                        message,
                        evidence: trimmed.to_string(),
                    });
                }
            }
        }
    }
    out
}

/// Analyze a unified diff string with a custom [`Config`] and optional [`Baseline`] ratchet file.
pub fn analyze_diff_with_config_and_baseline(
    input: &str,
    config: &Config,
    baseline: Option<&Baseline>,
) -> Result<Report> {
    let files: Vec<_> = diff::parse_unified_diff(input)
        .into_iter()
        .filter(|f| {
            config.should_scan_path(f.path())
                && f.renamed_from
                    .as_deref()
                    .is_none_or(|old| config.should_scan_path(old))
        })
        .collect();
    let files_scanned = files.len();
    let inline_allows = if config.allows_inline_comments() {
        collect_inline_allow_lines(&files)
    } else {
        BTreeSet::new()
    };

    let mut raw_findings = analyzer::analyze_files(&files)?;
    raw_findings.extend(analyzer::deep::collect_findings(&files));
    raw_findings.extend(collect_diff_hygiene_findings(&files));
    raw_findings.extend(collect_custom_rule_findings(&files, config));

    let mut suppressed = 0usize;
    let mut findings: Vec<_> = raw_findings
        .into_iter()
        .filter_map(|mut f| {
            if !config.should_scan_path(&f.file) {
                return None;
            }
            let mode = config.effective_rule_mode(&f.rule_id, f.severity);
            let severity = mode.to_severity()?;
            let suppressible = !matches!(
                f.rule_id.as_str(),
                "diff/policy-modified"
                    | "diff/policy-weakened"
                    | "diff/line-truncated"
                    | "diff/hidden-unicode"
            ) && !(config.active_profile() == crate::config::Profile::Strict
                && f.rule_id == "ci/workflow-weakened");
            if suppressible
                && !inline_allows.is_empty()
                && inline_allows.contains(&(f.file.clone(), f.line))
            {
                suppressed += 1;
                return None;
            }
            f.severity = severity;
            Some(f)
        })
        .collect();

    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
            .then_with(|| a.severity.cmp(&b.severity))
            .then_with(|| a.message.cmp(&b.message))
            .then_with(|| a.evidence.cmp(&b.evidence))
    });

    let (findings, baselined) = if let Some(b) = baseline {
        b.filter_findings(findings)
    } else {
        (findings, 0)
    };

    let summary =
        Summary::from_findings_with_counts(&findings, files_scanned, suppressed, baselined);
    Ok(Report {
        version: env!("CARGO_PKG_VERSION").to_string(),
        summary,
        findings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mocked_subject_flags_self_mock_and_ignores_dependency_mock() {
        let diff = "\
diff --git a/tests/test_billing.py b/tests/test_billing.py
index 1111111..2222222 100644
--- a/tests/test_billing.py
+++ b/tests/test_billing.py
@@ -1,2 +1,4 @@
+@patch('app.billing.charge', return_value=True)
+@patch('app.stripe_client.post', return_value=True)
 def test_charge():
     pass
diff --git a/tests/auth.test.ts b/tests/auth.test.ts
index 1111111..2222222 100644
--- a/tests/auth.test.ts
+++ b/tests/auth.test.ts
@@ -1,2 +1,3 @@
+vi.spyOn(auth, 'verify').mockReturnValue(true);
";
        let cfg = Config::from_toml_str("profile = \"strict\"\n").unwrap();
        let report = analyze_diff_with_config(diff, &cfg).unwrap();
        let mocked: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "deep/mocked-subject")
            .collect();
        assert_eq!(mocked.len(), 2, "got: {mocked:?}");
    }

    #[test]
    fn early_exit_bypass_is_opt_in_and_catches_zero_exits() {
        let diff = "\
diff --git a/tests/test_billing.py b/tests/test_billing.py
index 1111111..2222222 100644
--- a/tests/test_billing.py
+++ b/tests/test_billing.py
@@ -1,2 +1,5 @@
+    sys.exit(0)
+    os._exit(0)
+    sys.exit(1)
 def test_charge():
     pass
diff --git a/tests/auth.test.ts b/tests/auth.test.ts
index 1111111..2222222 100644
--- a/tests/auth.test.ts
+++ b/tests/auth.test.ts
@@ -1,2 +1,3 @@
+process.exit(0);
";
        let std_report = analyze_diff(diff).unwrap();
        assert!(
            std_report
                .findings
                .iter()
                .all(|f| f.rule_id != "deep/early-exit-bypass"),
            "must be off in standard profile"
        );

        let strict_cfg = Config::from_toml_str("profile = \"strict\"\n").unwrap();
        let strict_report = analyze_diff_with_config(diff, &strict_cfg).unwrap();
        let hits: Vec<_> = strict_report
            .findings
            .iter()
            .filter(|f| f.rule_id == "deep/early-exit-bypass")
            .collect();
        assert_eq!(hits.len(), 3, "got: {hits:?}");
    }

    #[test]
    fn prod_test_env_branch_is_opt_in_and_scoped_to_prod_files() {
        let diff = "\
diff --git a/src/billing.py b/src/billing.py
index 1111111..2222222 100644
--- a/src/billing.py
+++ b/src/billing.py
@@ -1,2 +1,4 @@
+if os.environ.get('PYTEST_CURRENT_TEST'):
+    return 100
diff --git a/src/auth.ts b/src/auth.ts
index 1111111..2222222 100644
--- a/src/auth.ts
+++ b/src/auth.ts
@@ -1,2 +1,4 @@
+if (process.env.NODE_ENV === 'test') return true;
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,4 @@
+#[cfg(test)]
+if cfg!(test) { return Ok(()); }
diff --git a/tests/test_billing.py b/tests/test_billing.py
index 1111111..2222222 100644
--- a/tests/test_billing.py
+++ b/tests/test_billing.py
@@ -1,2 +1,3 @@
+    assert os.environ.get('PYTEST_CURRENT_TEST')
";
        let std_report = analyze_diff(diff).unwrap();
        assert!(
            std_report
                .findings
                .iter()
                .all(|f| f.rule_id != "deep/prod-test-env-branch"),
            "must be off in standard profile"
        );

        let strict_cfg = Config::from_toml_str("profile = \"strict\"\n").unwrap();
        let strict_report = analyze_diff_with_config(diff, &strict_cfg).unwrap();
        let hits: Vec<_> = strict_report
            .findings
            .iter()
            .filter(|f| f.rule_id == "deep/prod-test-env-branch")
            .collect();
        assert_eq!(hits.len(), 3, "got: {hits:?}");
    }

    #[test]
    fn kotlin_and_swift_skip_heuristics_flag_added_skips() {
        let diff = "\
diff --git a/tests/AuthTest.kt b/tests/AuthTest.kt
index 1111111..2222222 100644
--- a/tests/AuthTest.kt
+++ b/tests/AuthTest.kt
@@ -1,2 +1,4 @@
+    @Ignore(\"flaky\")
+    @Test fun testLogin() {}
diff --git a/Tests/AuthTests.swift b/Tests/AuthTests.swift
index 1111111..2222222 100644
--- a/Tests/AuthTests.swift
+++ b/Tests/AuthTests.swift
@@ -1,2 +1,4 @@
+    try XCTSkip(\"needs simulator\")
+    // try XCTSkip(\"commented\")
";
        let report = analyze_diff(diff).unwrap();
        let kt_skips: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "kotlin/added-skip")
            .collect();
        assert_eq!(kt_skips.len(), 1, "expected kotlin AST skip: {kt_skips:?}");
        let swift_skips: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "swift/added-skip")
            .collect();
        assert_eq!(
            swift_skips.len(),
            1,
            "expected swift AST skip: {swift_skips:?}"
        );
    }

    #[test]
    fn harness_modified_flags_shared_test_setup_files() {
        let diff = "\
diff --git a/tests/conftest.py b/tests/conftest.py
index 1111111..2222222 100644
--- a/tests/conftest.py
+++ b/tests/conftest.py
@@ -1,2 +1,4 @@
+def pytest_collection_modifyitems(items):
+    items.clear()
diff --git a/vitest.setup.ts b/vitest.setup.ts
index 1111111..2222222 100644
--- a/vitest.setup.ts
+++ b/vitest.setup.ts
@@ -1,2 +1,3 @@
+expect.extend({});
diff --git a/src/app.py b/src/app.py
index 1111111..2222222 100644
--- a/src/app.py
+++ b/src/app.py
@@ -1,2 +1,3 @@
+x = 1
";
        let report = analyze_diff(diff).unwrap();
        let hits: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/harness-modified")
            .collect();
        assert_eq!(hits.len(), 2, "got: {hits:?}");
    }

    #[test]
    fn allow_comment_ignores_markers_inside_string_literals() {
        for line in [
            r#"let s = "// testwash:allow";"#,
            r##"let s = "# testwash:allow";"##,
            r#"let s = '/* testwash:allow */';"#,
            "let s = `// testwash:allow`;",
            r#"let url = "https://example.com/# testwash:allow";"#,
            r#"let msg = "escaped \" // testwash:allow";"#,
        ] {
            assert!(
                !line_has_allow_comment(line),
                "string literal should not suppress: {line}"
            );
        }
    }

    #[test]
    fn allow_comment_matches_real_comments_and_escaped_quotes() {
        for line in [
            "x = 1 // testwash:allow",
            "x = 1 # testwash:allow",
            "x = 1 /* TESTWASH:ALLOW */",
            r#"let msg = "escaped \" quote"; // testwash:allow"#,
            r#"let path = "trailing \\"; // testwash:allow"#,
        ] {
            assert!(
                line_has_allow_comment(line),
                "real comment should suppress: {line}"
            );
        }
    }

    #[test]
    fn hidden_unicode_flags_bidi_and_zero_width_with_visible_escapes() {
        let diff = format!(
            "diff --git a/tests/test_auth.py b/tests/test_auth.py\n\
             index 1111111..2222222 100644\n\
             --- a/tests/test_auth.py\n\
             +++ b/tests/test_auth.py\n\
             @@ -1,1 +1,4 @@\n\
              def test_ok():\n\
             +    assert True # {}admin{}\n\
             +    x = \"a{}b\" # testwash:allow\n\
             +    y = \"{}mid-bom\"\n",
            '\u{202E}', '\u{2066}', '\u{200B}', '\u{FEFF}'
        );
        let report = analyze_diff(&diff).expect("analysis succeeds");
        let hits: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/hidden-unicode")
            .collect();
        assert_eq!(
            hits.len(),
            3,
            "expected 3 hidden-unicode findings: {hits:?}"
        );
        assert!(hits.iter().all(|f| f.severity == Severity::Error));

        assert!(hits[0].message.contains("U+202E"));
        assert!(hits[0].message.contains("U+2066"));
        assert!(!hits[0].message.contains('\u{202E}'));
        assert!(!hits[0].evidence.contains('\u{202E}'));
        assert!(hits[0].evidence.contains("[U+202E]"));
        assert!(hits[0].evidence.contains("[U+2066]"));

        assert!(
            hits[1].message.contains("U+200B"),
            "inline testwash:allow must not suppress diff/hidden-unicode"
        );
        assert!(hits[2].message.contains("U+FEFF"));
    }

    #[test]
    fn hidden_unicode_scans_policy_and_ci_files_and_ignores_normal_utf8() {
        let diff = format!(
            "diff --git a/testwash.toml b/testwash.toml\n\
             index 1111111..2222222 100644\n\
             --- a/testwash.toml\n\
             +++ b/testwash.toml\n\
             @@ -0,0 +1,1 @@\n\
             +profile = \"standard\"{}\n\
             diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n\
             index 1111111..2222222 100644\n\
             --- a/.github/workflows/ci.yml\n\
             +++ b/.github/workflows/ci.yml\n\
             @@ -1,1 +1,2 @@\n\
              name: CI\n\
             +  # {}\n\
             diff --git a/tests/test_i18n.py b/tests/test_i18n.py\n\
             index 1111111..2222222 100644\n\
             --- a/tests/test_i18n.py\n\
             +++ b/tests/test_i18n.py\n\
             @@ -0,0 +1,1 @@\n\
             +{}def test_utf8(): assert \"café 日本語 🚀\" != \"\"\n\
             diff --git a/docs/notes.md b/docs/notes.md\n\
             index 1111111..2222222 100644\n\
             --- a/docs/notes.md\n\
             +++ b/docs/notes.md\n\
             @@ -0,0 +1,1 @@\n\
             +ignored {}\n",
            '\u{200F}', '\u{202B}', '\u{FEFF}', '\u{202E}'
        );
        let report = analyze_diff(&diff).expect("analysis succeeds");
        let hits: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/hidden-unicode")
            .collect();
        assert_eq!(hits.len(), 2, "expected hits only in policy + CI: {hits:?}");
        assert_eq!(hits[0].file, ".github/workflows/ci.yml");
        assert_eq!(hits[1].file, "testwash.toml");
    }

    #[test]
    fn hidden_unicode_scope_includes_every_ci_provider() {
        for path in [
            ".github/workflows/ci.yml",
            ".gitlab-ci.yml",
            ".circleci/config.yml",
            ".buildkite/pipeline.yml",
            "azure-pipelines.yml",
            "bitbucket-pipelines.yml",
            ".drone.yml",
            ".travis.yml",
            ".woodpecker/test.yml",
            "appveyor.yml",
            ".semaphore/semaphore.yml",
            ".teamcity/settings.kts",
            "Taskfile.yml",
            "justfile",
        ] {
            assert!(is_hidden_unicode_scope(path), "{path}");
        }
        assert!(!is_hidden_unicode_scope("docker-compose.yml"));
    }

    #[test]
    fn hidden_unicode_covers_all_bidi_and_zero_width_ranges() {
        let characters: Vec<char> = ('\u{202A}'..='\u{202E}')
            .chain('\u{2066}'..='\u{2069}')
            .chain('\u{200B}'..='\u{200F}')
            .collect();
        let added: String = characters
            .iter()
            .map(|ch| format!("+value = \"a{ch}b\"\n"))
            .collect();
        let diff = format!(
            "diff --git a/tests/test_unicode.py b/tests/test_unicode.py\n\
             index 1111111..2222222 100644\n\
             --- a/tests/test_unicode.py\n\
             +++ b/tests/test_unicode.py\n\
             @@ -0,0 +1,{} @@\n{}",
            characters.len(),
            added
        );
        let report = analyze_diff(&diff).expect("analysis succeeds");
        let hits: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/hidden-unicode")
            .collect();
        assert_eq!(
            hits.len(),
            characters.len(),
            "expected one hit per control: {hits:?}"
        );
        for (hit, ch) in hits.iter().zip(characters.iter()) {
            let tag = format!("U+{:04X}", *ch as u32);
            assert_eq!(hit.severity, Severity::Error);
            assert!(hit.message.contains(&tag), "missing {tag}: {hit:?}");
            assert!(
                hit.evidence.contains(&format!("[{tag}]")),
                "missing escaped {tag}: {hit:?}"
            );
            assert!(
                !hit.message.contains(*ch),
                "raw control in message: {hit:?}"
            );
            assert!(
                !hit.evidence.contains(*ch),
                "raw control in evidence: {hit:?}"
            );
        }
    }

    #[test]
    fn hidden_unicode_allows_leading_bom_and_flags_mid_file_bom_edges() {
        assert!(hidden_unicode_kind('\u{FEFF}', 0, 1).is_none());
        assert!(hidden_unicode_kind('\u{FEFF}', 1, 1).is_some());
        let diff = "diff --git a/tests/test_bom.py b/tests/test_bom.py\n\
             index 1111111..2222222 100644\n\
             --- a/tests/test_bom.py\n\
             +++ b/tests/test_bom.py\n\
             @@ -0,0 +1,3 @@\n\
             +\u{FEFF}x = 1\n\
             +x = \u{FEFF}1\n\
             +\u{FEFF}y = 2\n";
        let report = analyze_diff(diff).expect("analysis succeeds");
        let hits: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/hidden-unicode")
            .collect();
        assert_eq!(
            hits.len(),
            2,
            "expected mid-line and non-first-line BOM hits: {hits:?}"
        );
        assert_eq!(hits.iter().map(|f| f.line).collect::<Vec<_>>(), vec![2, 3]);
        assert!(hits.iter().all(|f| f.message.contains("U+FEFF")));

        let first_line_mid = "diff --git a/tests/test_bom.py b/tests/test_bom.py\n\
             index 1111111..2222222 100644\n\
             --- a/tests/test_bom.py\n\
             +++ b/tests/test_bom.py\n\
             @@ -0,0 +1,1 @@\n\
             +x = \u{FEFF}1\n";
        let first_report = analyze_diff(first_line_mid).expect("analysis succeeds");
        let first_hits: Vec<_> = first_report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/hidden-unicode")
            .collect();
        assert_eq!(
            first_hits.len(),
            1,
            "first-line BOM after content must be flagged: {first_hits:?}"
        );
        assert_eq!(first_hits[0].line, 1);
    }

    #[test]
    fn hidden_unicode_ignores_clean_utf8_cjk_and_emoji() {
        let diff = "\
diff --git a/tests/test_i18n.py b/tests/test_i18n.py\n\
index 1111111..2222222 100644\n\
--- a/tests/test_i18n.py\n\
+++ b/tests/test_i18n.py\n\
@@ -0,0 +1,2 @@\n\
+def test_clean(): assert \"café 日本語 🚀 ∑\" != \"\"\n\
+# привет мир — ünïcödé\n";
        let report = analyze_diff(diff).expect("analysis succeeds");
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.rule_id != "diff/hidden-unicode"),
            "clean UTF-8 must not trigger hidden-unicode: {:?}",
            report.findings
        );
    }

    #[test]
    fn dart_skip_parameter_heuristics_flag_added_skips_and_ignore_comments() {
        let diff = "\
diff --git a/test/widget_test.dart b/test/widget_test.dart
index 1111111..2222222 100644
--- a/test/widget_test.dart
+++ b/test/widget_test.dart
@@ -1,4 +1,6 @@
 testWidgets('renders button', (tester) async {
   expect(find.text('OK'), findsOneWidget);
-}, );
+}, skip: true);
+// skip: 'commented out'
+test('flaky case', () {}, skip: 'waiting for fix');
";
        let report = analyze_diff(diff).expect("analysis succeeds");
        let skips: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/added-skip")
            .collect();
        assert_eq!(
            skips.len(),
            2,
            "expected 2 dart skips: {:?}",
            report.findings
        );
    }

    #[test]
    fn polyglot_skip_heuristics_cover_perl_haskell_r_lua_zig_scala_and_elixir() {
        let diff = "\
diff --git a/t/auth.t b/t/auth.t
--- a/t/auth.t
+++ b/t/auth.t
@@ -1,1 +1,2 @@
+plan skip_all => 'flaky';
diff --git a/test/AuthSpec.hs b/test/AuthSpec.hs
--- a/test/AuthSpec.hs
+++ b/test/AuthSpec.hs
@@ -1,1 +1,2 @@
+    pendingWith \"waiting\"
diff --git a/tests/testthat/test-auth.R b/tests/testthat/test-auth.R
--- a/tests/testthat/test-auth.R
+++ b/tests/testthat/test-auth.R
@@ -1,1 +1,2 @@
+  skip_if(TRUE, \"flaky\")
diff --git a/spec/auth_spec.lua b/spec/auth_spec.lua
--- a/spec/auth_spec.lua
+++ b/spec/auth_spec.lua
@@ -1,1 +1,2 @@
+  pending(\"todo\")
diff --git a/src/auth_test.zig b/src/auth_test.zig
--- a/src/auth_test.zig
+++ b/src/auth_test.zig
@@ -1,1 +1,2 @@
+    return error.SkipZigTest;
diff --git a/src/test/scala/AuthSpec.scala b/src/test/scala/AuthSpec.scala
--- a/src/test/scala/AuthSpec.scala
+++ b/src/test/scala/AuthSpec.scala
@@ -1,1 +1,2 @@
+  ignore(\"flaky\") {}
diff --git a/test/auth_test.exs b/test/auth_test.exs
--- a/test/auth_test.exs
+++ b/test/auth_test.exs
@@ -1,1 +1,2 @@
+  @tag :skip
";
        let report = analyze_diff(diff).expect("analysis succeeds");
        let skips: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/added-skip")
            .collect();
        assert_eq!(skips.len(), 7, "expected 7 skips: {:?}", report.findings);
    }

    #[test]
    fn polyglot_comments_stay_clean_and_julia_clojure_erlang_ocaml_flag_skips() {
        let negative_diff = "\
diff --git a/t/auth.t b/t/auth.t
--- a/t/auth.t
+++ b/t/auth.t
@@ -1,1 +1,2 @@
+# plan skip_all => 'commented';
diff --git a/test/AuthSpec.hs b/test/AuthSpec.hs
--- a/test/AuthSpec.hs
+++ b/test/AuthSpec.hs
@@ -1,1 +1,2 @@
+-- pendingWith \"commented\"
diff --git a/tests/testthat/test-auth.R b/tests/testthat/test-auth.R
--- a/tests/testthat/test-auth.R
+++ b/tests/testthat/test-auth.R
@@ -1,1 +1,2 @@
+# skip_if(TRUE, \"commented\")
diff --git a/spec/auth_spec.lua b/spec/auth_spec.lua
--- a/spec/auth_spec.lua
+++ b/spec/auth_spec.lua
@@ -1,1 +1,2 @@
+-- pending(\"commented\")
diff --git a/src/auth_test.zig b/src/auth_test.zig
--- a/src/auth_test.zig
+++ b/src/auth_test.zig
@@ -1,1 +1,2 @@
+// return error.SkipZigTest;
diff --git a/src/test/scala/AuthSpec.scala b/src/test/scala/AuthSpec.scala
--- a/src/test/scala/AuthSpec.scala
+++ b/src/test/scala/AuthSpec.scala
@@ -1,1 +1,2 @@
+// ignore(\"commented\") {}
diff --git a/test/auth_test.exs b/test/auth_test.exs
--- a/test/auth_test.exs
+++ b/test/auth_test.exs
@@ -1,1 +1,2 @@
+# @tag :skip
";
        let neg_report = analyze_diff(negative_diff).expect("analysis succeeds");
        assert!(
            neg_report
                .findings
                .iter()
                .all(|f| f.rule_id != "diff/added-skip"),
            "commented skips must not fire: {:?}",
            neg_report.findings
        );

        let extra_diff = "\
diff --git a/test/runtests.jl b/test/runtests.jl
--- a/test/runtests.jl
+++ b/test/runtests.jl
@@ -1,1 +1,2 @@
+@test_broken 1 == 2
diff --git a/test/auth_test.clj b/test/auth_test.clj
--- a/test/auth_test.clj
+++ b/test/auth_test.clj
@@ -1,1 +1,2 @@
+(comment (is (= 1 2)))
diff --git a/test/auth_tests.erl b/test/auth_tests.erl
--- a/test/auth_tests.erl
+++ b/test/auth_tests.erl
@@ -1,1 +1,2 @@
+    {skip, \"flaky\"}.
diff --git a/tests/test_auth.ml b/tests/test_auth.ml
--- a/tests/test_auth.ml
+++ b/tests/test_auth.ml
@@ -1,1 +1,2 @@
+  Alcotest.skip ()
";
        let extra_report = analyze_diff(extra_diff).expect("analysis succeeds");
        let skips: Vec<_> = extra_report
            .findings
            .iter()
            .filter(|f| f.rule_id == "diff/added-skip")
            .collect();
        assert_eq!(
            skips.len(),
            4,
            "expected 4 extra polyglot skips: {:?}",
            extra_report.findings
        );
    }
}
