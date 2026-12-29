pub mod agent_config;
mod aliases;
mod cases;
pub mod ci;
mod cpp;
mod csharp;
pub mod deep;
mod fluent;
mod go;
mod java;
mod js;
mod kotlin;
mod php;
mod python;
mod ruby;
mod rust;
mod swift;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;

use crate::diff::{DiffLine, FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

/// Per-file analysis result supporting cross-file cancellation of moved tests and assertions.
pub struct FileAnalysis {
    pub findings: Vec<Finding>,
    pub removed_tests: Vec<(String, Finding)>,
    pub added_tests: Vec<String>,
    pub removed_asserts: Vec<(String, Finding)>,
    pub added_asserts: Vec<String>,
}

impl FileAnalysis {
    pub fn empty() -> Self {
        Self {
            findings: Vec::new(),
            removed_tests: Vec::new(),
            added_tests: Vec::new(),
            removed_asserts: Vec::new(),
            added_asserts: Vec::new(),
        }
    }
}

pub fn analyze_files(files: &[FileDiff]) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    let mut deleted_files: HashSet<String> = HashSet::new();
    let mut removed_tests_by_lang: BTreeMap<String, Vec<(String, Finding)>> = BTreeMap::new();
    let mut added_tests_by_lang: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut removed_asserts_by_lang: BTreeMap<String, Vec<(String, Finding)>> = BTreeMap::new();
    let mut added_asserts_by_lang: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for file in files {
        if file.is_binary {
            continue;
        }
        if file.is_deleted {
            deleted_files.insert(file.path().to_string());
        }

        // Catch git renames that move a test file out of test discovery (or to a non-code extension).
        if let Some(old_path) = file.renamed_from.as_deref() {
            let old_is_code_test =
                is_test_path(old_path) && Language::from_path(old_path).is_some();
            let new_is_active_test =
                is_test_path(&file.new_path) && Language::from_path(&file.new_path).is_some();
            if old_is_code_test && !new_is_active_test {
                let lang = Language::from_path(old_path)
                    .or_else(|| Language::from_path(&file.new_path))
                    .unwrap_or(Language::Python);
                findings.push(Finding {
                    rule_id: "diff/test-file-renamed".to_string(),
                    severity: Severity::Error,
                    language: lang,
                    file: file.new_path.clone(),
                    line: 1,
                    message: format!(
                        "Test file `{}` renamed to non-test path `{}`",
                        old_path, file.new_path
                    ),
                    evidence: format!("rename from {old_path} -> {}", file.new_path),
                });
            }
        }

        let Some(lang) = Language::from_path(file.path()) else {
            continue;
        };

        if lang == Language::Yaml {
            findings.extend(ci::analyze(file));
            continue;
        }

        let bucket = match lang {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::Go => "go",
            Language::Java => "java",
            Language::CSharp => "csharp",
            Language::Ruby => "ruby",
            Language::Php => "php",
            Language::Cpp => "cpp",
            Language::Kotlin => "kotlin",
            Language::Swift => "swift",
            Language::JavaScript | Language::TypeScript | Language::Tsx => "js",
            Language::Yaml => unreachable!(),
        };

        let res = match lang {
            Language::Rust => rust::analyze(file)?,
            Language::Python => python::analyze(file)?,
            Language::Go => go::analyze(file)?,
            Language::Java => java::analyze(file)?,
            Language::CSharp => csharp::analyze(file)?,
            Language::Ruby => ruby::analyze(file)?,
            Language::Php => php::analyze(file)?,
            Language::Cpp => cpp::analyze(file)?,
            Language::Kotlin => kotlin::analyze(file)?,
            Language::Swift => swift::analyze(file)?,
            Language::JavaScript | Language::TypeScript | Language::Tsx => js::analyze(file, lang)?,
            Language::Yaml => unreachable!(),
        };

        findings.extend(res.findings);
        removed_tests_by_lang
            .entry(bucket.to_string())
            .or_default()
            .extend(res.removed_tests);
        removed_asserts_by_lang
            .entry(bucket.to_string())
            .or_default()
            .extend(res.removed_asserts);
        // Only allow active test destinations to cancel deleted tests/assertions across files.
        // Rust allows inline `#[cfg(test)]` unit tests in any `.rs` file; Python/JS/Go discover tests by path.
        if lang == Language::Rust || is_test_path(file.path()) {
            added_tests_by_lang
                .entry(bucket.to_string())
                .or_default()
                .extend(res.added_tests);
            added_asserts_by_lang
                .entry(bucket.to_string())
                .or_default()
                .extend(res.added_asserts);
        }
    }

    // Cross-file cancellation so moving a test or assertion from file A -> file B is clean.
    for (bucket, removed) in removed_tests_by_lang {
        let added = added_tests_by_lang.remove(&bucket).unwrap_or_default();
        let mut added_counts: HashMap<String, usize> = HashMap::new();
        for key in added {
            *added_counts.entry(key).or_insert(0) += 1;
        }
        for (key, finding) in removed {
            if let Some(count) = added_counts.get_mut(&key) {
                if *count > 0 {
                    *count -= 1;
                    continue;
                }
            }
            findings.push(finding);
        }
    }

    for (bucket, removed) in removed_asserts_by_lang {
        let added = added_asserts_by_lang.remove(&bucket).unwrap_or_default();
        let mut added_counts: HashMap<String, usize> = HashMap::new();
        for key in added {
            *added_counts.entry(key).or_insert(0) += 1;
        }
        for (key, finding) in removed {
            if let Some(count) = added_counts.get_mut(&key) {
                if *count > 0 {
                    *count -= 1;
                    continue;
                }
            }
            findings.push(finding);
        }
    }

    // Avoid flooding output with redundant assertion-weakened findings on a deleted test file
    // that already reports deleted-test findings after cross-file move cancellation.
    // Safety net: if a deleted file has no surviving deleted-test findings (e.g. a helper file or
    // moved tests with a dropped assertion), keep its assertion-weakened findings.
    if !deleted_files.is_empty() {
        let deleted_with_removed_tests: HashSet<String> = findings
            .iter()
            .filter(|f| deleted_files.contains(&f.file) && f.rule_id.ends_with("/deleted-test"))
            .map(|f| f.file.clone())
            .collect();
        if !deleted_with_removed_tests.is_empty() {
            findings.retain(|f| {
                !(deleted_with_removed_tests.contains(&f.file)
                    && f.rule_id.ends_with("/assertion-weakened"))
            });
        }
    }

    findings.extend(aliases::analyze_cross_file_aliases(files, &findings));
    for file in files {
        findings.extend(agent_config::analyze(file));
    }

    Ok(findings)
}

/// Normalize whitespace for comparing removed vs added code snippets.
pub fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Return true when two assertion operands are trivially identical (e.g. `x` and `x`)
/// after stripping whitespace, so self-comparisons cannot cancel removed assertions.
pub fn is_self_comparison(lhs: &str, rhs: &str) -> bool {
    let a: String = lhs.chars().filter(|c| !c.is_whitespace()).collect();
    let b: String = rhs.chars().filter(|c| !c.is_whitespace()).collect();
    !a.is_empty() && a == b
}

/// Build one side of a hunk (`Context` + `Removed` for old side, `Context` + `Added` for new side).
/// Returns `(snippet, line_map)` where `line_map[row] = (1-based line number, is_changed)`.
pub fn build_hunk_side(
    lines: &[DiffLine],
    target: LineKind,
    dedent: bool,
) -> (String, Vec<(usize, bool)>) {
    let selected: Vec<&DiffLine> = lines
        .iter()
        .filter(|l| l.kind == LineKind::Context || l.kind == target)
        .collect();

    let min_indent = if dedent {
        selected
            .iter()
            .filter(|l| !l.content.trim().is_empty())
            .map(|l| l.content.len() - l.content.trim_start().len())
            .min()
            .unwrap_or(0)
    } else {
        0
    };

    let mut snippet = String::new();
    let mut map = Vec::with_capacity(selected.len());
    for dl in selected {
        let slice = if dedent && dl.content.len() >= min_indent && !dl.content.trim().is_empty() {
            &dl.content[min_indent..]
        } else {
            dl.content.as_str()
        };
        snippet.push_str(slice);
        snippet.push('\n');
        let line_no = if target == LineKind::Added {
            dl.new_line.unwrap_or(0)
        } else {
            dl.old_line.unwrap_or(0)
        };
        map.push((line_no, dl.kind == target));
    }

    (snippet, map)
}

/// Return true if an AST node's `[start_row..=end_row]` touches at least one changed line.
/// Returns `Some(first_changed_line_number)` when it does.
pub fn touches_changed(
    start_row: usize,
    end_row: usize,
    line_map: &[(usize, bool)],
    row_offset: usize,
) -> Option<usize> {
    for row in start_row..=end_row {
        if row < row_offset {
            continue;
        }
        if let Some(&(line_no, changed)) = line_map.get(row - row_offset) {
            if changed {
                return Some(line_no);
            }
        }
    }
    None
}

/// Return true if a path looks like a test file (used for renames and suppression gating).
pub fn is_test_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/")
        || lower.starts_with("tests/")
        || lower.starts_with("test/")
        || filename.starts_with("test_")
        || filename.ends_with("_test.py")
        || filename.ends_with("_test.rs")
        || filename.ends_with("_test.go")
        || filename.ends_with(".test.ts")
        || filename.ends_with(".test.mts")
        || filename.ends_with(".test.cts")
        || filename.ends_with(".test.tsx")
        || filename.ends_with(".test.js")
        || filename.ends_with(".test.jsx")
        || filename.ends_with(".spec.ts")
        || filename.ends_with(".spec.mts")
        || filename.ends_with(".spec.cts")
        || filename.ends_with(".spec.tsx")
        || filename.ends_with(".spec.js")
        || filename.ends_with(".spec.jsx")
        || filename.ends_with("test.java")
        || filename.ends_with("tests.java")
        || filename.ends_with("it.java")
        || filename.ends_with("testcase.java")
        || filename.ends_with("test.cs")
        || filename.ends_with("tests.cs")
        || filename.ends_with("_test.rb")
        || filename.ends_with("_spec.rb")
        || filename.ends_with("test.php")
        || filename.ends_with("tests.php")
        || filename.ends_with("_test.dart")
        || filename.ends_with("tests.dart")
        || filename.ends_with("test.kt")
        || filename.ends_with("tests.kt")
        || filename.ends_with("spec.kt")
        || filename.ends_with("test.swift")
        || filename.ends_with("tests.swift")
        || filename.ends_with("_test.zig")
        || filename.ends_with("_spec.lua")
        || filename.ends_with("_test.exs")
        || filename.ends_with("spec.hs")
        || filename.ends_with("spec.scala")
        || filename.ends_with("_test.jl")
        || filename == "runtests.jl"
        || filename.ends_with("_test.clj")
        || filename.ends_with("_tests.erl")
        || filename.ends_with("_suite.erl")
        || (lower.starts_with("t/") || lower.contains("/t/")) && filename.ends_with(".t")
        || filename.ends_with("_test.cc")
        || filename.ends_with("_test.cpp")
        || filename.ends_with("_test.cxx")
        || filename.ends_with("_unittest.cc")
        || filename.ends_with("_unittest.cpp")
        || filename.ends_with("_unittest.cxx")
        || filename == "conftest.py"
}

/// Return true if any line in the file diff matches `predicate`.
pub fn file_contains_any<F: Fn(&str) -> bool>(file: &FileDiff, predicate: F) -> bool {
    file.hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .any(|l| predicate(&l.content))
}

/// Remove matching elements from `removed` that also exist in `added` (1-to-1 multiset cancellation).
pub fn cancel_unchanged<T, K, F>(removed: Vec<T>, added: Vec<T>, key: F) -> (Vec<T>, Vec<T>)
where
    K: Eq + std::hash::Hash,
    F: Fn(&T) -> K,
{
    let mut added_counts: HashMap<K, usize> = HashMap::new();
    for item in &added {
        *added_counts.entry(key(item)).or_insert(0) += 1;
    }

    let mut remaining_removed = Vec::new();
    let mut removed_cancelled: HashMap<K, usize> = HashMap::new();
    for item in removed {
        let k = key(&item);
        if let Some(count) = added_counts.get_mut(&k) {
            if *count > 0 {
                *count -= 1;
                *removed_cancelled.entry(k).or_insert(0) += 1;
                continue;
            }
        }
        remaining_removed.push(item);
    }

    let mut remaining_added = Vec::new();
    for item in added {
        let k = key(&item);
        if let Some(count) = removed_cancelled.get_mut(&k) {
            if *count > 0 {
                *count -= 1;
                continue;
            }
        }
        remaining_added.push(item);
    }

    (remaining_removed, remaining_added)
}

/// `Severity rule evidence` of each finding of one hunk, given without its header.
#[cfg(test)]
fn findings_of_hunk(path: &str, hunk: &str) -> Vec<String> {
    findings_in_section(path, "", hunk)
}

/// The same with the line that git writes after the second `@@`.
#[cfg(test)]
fn findings_in_section(path: &str, section: &str, hunk: &str) -> Vec<String> {
    let count = |side: char| {
        let lines = hunk.lines();
        lines.filter(|l| l.starts_with([' ', side])).count()
    };
    let diff = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -9,{} +9,{} @@ {section}\n{hunk}",
        count('-'),
        count('+')
    );
    analyze_files(&crate::diff::parse_unified_diff(&diff))
        .unwrap()
        .into_iter()
        .map(|f| format!("{:?} {} {}", f.severity, f.rule_id, f.evidence))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    #[test]
    fn fixture_json_rename_does_not_trigger_test_file_renamed() {
        let diff = "\
diff --git a/tests/fixtures/v0.1.0/snapshot.json b/tests/fixtures/v0.2.0/snapshot.json
similarity index 90%
rename from tests/fixtures/v0.1.0/snapshot.json
rename to tests/fixtures/v0.2.0/snapshot.json
--- a/tests/fixtures/v0.1.0/snapshot.json
+++ b/tests/fixtures/v0.2.0/snapshot.json
@@ -1 +1 @@
-{\"v\": 1}
+{\"v\": 2}
diff --git a/tests/test_auth.py b/tests/test_auth.py.bak
similarity index 100%
rename from tests/test_auth.py
rename to tests/test_auth.py.bak
";
        let files = parse_unified_diff(diff);
        let findings = analyze_files(&files).unwrap();
        let renamed: Vec<_> = findings
            .iter()
            .filter(|f| f.rule_id == "diff/test-file-renamed")
            .collect();
        assert_eq!(renamed.len(), 1, "got: {renamed:?}");
        assert_eq!(renamed[0].file, "tests/test_auth.py.bak");
    }

    #[test]
    fn gtest_and_bazel_build_paths_match_expected_analyzers() {
        for p in [
            "src/codec_test.cc",
            "src/codec_test.cpp",
            "tests/integration_unittest.cc",
            "src/codec_test.cxx",
            r"src\codec_test.cc",
        ] {
            assert!(is_test_path(p), "expected C++ test path: {p}");
        }
        assert!(!is_test_path("src/codec.cc"));
        assert!(!is_test_path("src/contest.cpp"));

        assert!(crate::diff::is_test_config_path("BUILD"));
        assert!(crate::diff::is_test_config_path("BUILD.bazel"));
        assert!(crate::diff::is_test_config_path(
            "services/grpc/BUILD.bazel"
        ));
        assert!(crate::diff::is_test_config_path(r"services\grpc\BUILD"));
        assert!(!crate::diff::is_test_config_path("services/grpc/build.sh"));
        assert!(crate::diff::is_test_config_path(".config/nextest.toml"));
    }
}
