use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

use crate::analyzer::cases::{closed, list_cases, reopened, unmatched, Cases, UNSEEN};
use crate::analyzer::{
    build_hunk_side, cancel_unchanged, file_contains_any, is_self_comparison, is_test_path,
    normalize_ws, touches_changed, FileAnalysis,
};
use crate::diff::{FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Debug, Clone)]
struct JsItem {
    line: usize,
    evidence: String,
    key: String,
}

#[derive(Debug, Clone)]
struct JsExpect {
    matcher: String,
    polarity: String,
    is_strong: bool,
    line: usize,
    evidence: String,
    norm: String,
}

fn new_parser(lang: Language) -> Result<Parser> {
    let mut parser = Parser::new();
    let ts_lang = match lang {
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        _ => unreachable!(),
    };
    parser
        .set_language(&ts_lang)
        .context("failed to load JS/TS tree-sitter grammar")?;
    Ok(parser)
}

fn is_strong_matcher(name: &str) -> bool {
    matches!(
        name,
        "toBe"
            | "toEqual"
            | "toStrictEqual"
            | "toMatchObject"
            | "toContain"
            | "toContainEqual"
            | "toHaveLength"
            | "toHaveBeenCalledWith"
            | "toHaveBeenCalledTimes"
            | "toMatch"
            | "toThrow"
    )
}

fn is_weak_matcher(name: &str) -> bool {
    matches!(
        name,
        "toBeDefined"
            | "toBeTruthy"
            | "toBeFalsy"
            | "toBeNull"
            | "toBeUndefined"
            | "toHaveBeenCalled"
    )
}

fn is_suppression_comment(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("eslint-disable") {
        Some("eslint-disable")
    } else if lower.contains("@ts-ignore") {
        Some("@ts-ignore")
    } else if lower.contains("@ts-expect-error") {
        Some("@ts-expect-error")
    } else {
        None
    }
}

fn is_skip_or_only_callee(func_text: &str) -> bool {
    matches!(
        func_text,
        "xtest"
            | "xit"
            | "xdescribe"
            | "it[\"skip\"]"
            | "it['skip']"
            | "it[`skip`]"
            | "test[\"skip\"]"
            | "test['skip']"
            | "test[`skip`]"
            | "describe[\"skip\"]"
            | "describe['skip']"
            | "describe[`skip`]"
            | "it[\"only\"]"
            | "it['only']"
            | "it[`only`]"
            | "test[\"only\"]"
            | "test['only']"
            | "test[`only`]"
            | "describe[\"only\"]"
            | "describe['only']"
            | "describe[`only`]"
            | "test.fixme"
            | "describe.fixme"
            | "it.fails"
            | "it.failing"
            | "test.fails"
            | "test.failing"
            | "it.skipIf"
            | "test.skipIf"
            | "describe.skipIf"
            | "it.runIf"
            | "test.runIf"
            | "describe.runIf"
            | "it.if"
            | "test.if"
            | "describe.if"
            | "it.todoIf"
            | "test.todoIf"
            | "describe.todoIf"
    ) || func_text.ends_with(".skip")
        || func_text.ends_with(".skip.each")
        || func_text.ends_with(".each.skip")
        || func_text.ends_with(".only")
        || func_text.ends_with(".only.each")
        || func_text.ends_with(".each.only")
        || func_text.ends_with(".todo")
        || func_text.ends_with(".fixme")
}

/// Whether the condition of `skipIf` and its siblings has to be true (`Some(true)`) or false
/// (`Some(false)`) for the test to be skipped. `None` for any other callee.
fn skip_condition(callee: &str) -> Option<bool> {
    if callee.ends_with(".skipIf") || callee.ends_with(".todoIf") {
        Some(true)
    } else if callee.ends_with(".runIf") || callee.ends_with(".if") {
        Some(false)
    } else {
        None
    }
}

/// `test` or `it` of `test.skipIf(cond)('name', fn)`, given the function of the outer call.
fn conditional_test_base<'a>(func: Node<'_>, src: &'a [u8]) -> Option<&'a str> {
    let inner = func.child_by_field_name("function")?.utf8_text(src).ok()?;
    let (base, _) = inner.split_once('.')?;
    (skip_condition(inner).is_some() && matches!(base, "it" | "test")).then_some(base)
}

fn first_arg_text(node: Node<'_>, src: &[u8]) -> Option<String> {
    let arg = node.child_by_field_name("arguments")?.named_child(0)?;
    arg.utf8_text(src).ok().map(normalize_ws)
}

/// Title of the test that a `test.each(table)` call makes: `adds %i` in `test.each(table)('adds %i', fn)`.
fn each_title(each: Node<'_>, src: &[u8]) -> Option<String> {
    let test = each
        .parent()
        .filter(|call| call.child_by_field_name("function") == Some(each))?;
    let title = first_arg_text(test, src)?;
    Some(title.trim_matches(['\'', '"', '`']).to_string())
}

/// The table of a `test.each(table)` call, without `as const` and the like.
fn each_table(each: Node<'_>) -> Option<Node<'_>> {
    let mut table = each.child_by_field_name("arguments")?;
    while matches!(
        table.kind(),
        "arguments" | "as_expression" | "satisfies_expression" | "parenthesized_expression"
    ) {
        table = table.named_child(0)?;
    }
    Some(table)
}

/// Start of a `test.each([` table that the hunk only shows the end of: `])(` and the title.
fn each_head(snippet: &str) -> Option<String> {
    let (closing, _) = unmatched(snippet, "//");
    let end = (1..closing.len()).find(|&i| {
        let (at, ch) = closing[i];
        let title = snippet[at + 1..].trim_start().strip_prefix('(');
        (closing[i - 1].1, ch) == (']', ')')
            && title.is_some_and(|t| t.trim_start().starts_with(['\'', '"', '`']))
    })?;
    Some(reopened("test.each([", &closing[..end - 1]))
}

/// Detect `node:test` style option-object flags such as `test('name', { skip: true }, fn)`.
/// A string is a reason and skips too. Any other value of `skip` is returned as a condition.
fn test_option_flag(node: Node<'_>, src: &[u8]) -> Option<(&'static str, Option<String>)> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() != "object" {
            continue;
        }
        let mut p_cursor = child.walk();
        for prop in child.children(&mut p_cursor) {
            if prop.kind() != "pair" {
                continue;
            }
            let (Some(k), Some(v)) = (
                prop.child_by_field_name("key"),
                prop.child_by_field_name("value"),
            ) else {
                continue;
            };
            let key_text = k
                .utf8_text(src)
                .ok()
                .map(|s| s.trim().trim_matches(|c| c == '"' || c == '\''))?;
            let val_text = v.utf8_text(src).ok().map(|s| s.trim())?;
            let is_reason = matches!(v.kind(), "string" | "template_string") && val_text.len() > 2;
            if val_text == "true" || (is_reason && key_text != "only") {
                match key_text {
                    "skip" => return Some(("skip", None)),
                    "only" => return Some(("only", None)),
                    "todo" => return Some(("todo", None)),
                    _ => {}
                }
            } else if key_text == "skip"
                && !matches!(v.kind(), "false" | "null" | "undefined" | "string")
            {
                return Some(("skip", Some(normalize_ws(val_text))));
            }
        }
    }
    None
}

/// Detect a bare `return;` or `return undefined;` directly inside a `test(...)`/`it(...)`
/// callback body when at least one statement follows it.
fn find_early_returns_in_test_call(
    call_node: Node<'_>,
    src: &[u8],
    lines: &[&str],
    line_map: &[(usize, bool)],
    out: &mut JsSideItems,
) {
    let Some(args) = call_node.child_by_field_name("arguments") else {
        return;
    };
    let mut cursor = args.walk();
    for arg in args.children(&mut cursor) {
        if !matches!(arg.kind(), "arrow_function" | "function_expression") {
            continue;
        }
        let Some(body) = arg.child_by_field_name("body") else {
            continue;
        };
        if body.kind() != "statement_block" {
            continue;
        }
        let mut b_cursor = body.walk();
        let stmts: Vec<Node<'_>> = body
            .children(&mut b_cursor)
            .filter(|c| c.is_named())
            .collect();
        for (idx, stmt) in stmts.iter().enumerate() {
            if stmt.kind() != "return_statement" || idx + 1 >= stmts.len() {
                continue;
            }
            let raw = stmt.utf8_text(src).unwrap_or("").trim();
            let compact: String = raw
                .trim_end_matches(';')
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            if compact != "return" && compact != "returnundefined" {
                continue;
            }
            let s_row = stmt.start_position().row;
            let e_row = stmt.end_position().row;
            if let Some(line_no) = touches_changed(s_row, e_row, line_map, 0) {
                let ev = lines.get(s_row).copied().unwrap_or(raw).trim();
                out.skips.push(JsItem {
                    line: line_no,
                    evidence: ev.to_string(),
                    key: format!("early-return:{line_no}:{ev}"),
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
struct JsEach {
    line: usize,
    evidence: String,
    callee: String,
    arg: String,
    is_empty: bool,
}

#[derive(Default)]
struct JsSideItems {
    tests: Vec<JsItem>,
    skips: Vec<JsItem>,
    suppressions: Vec<JsItem>,
    expects: Vec<JsExpect>,
    aliases: HashMap<String, String>,
    each_calls: Vec<JsEach>,
    /// Key in `tests` and title of each `.each` test.
    each_titles: Vec<(String, String)>,
    cases: Cases,
}

fn extract_side_items(
    parser: &mut Parser,
    snippet: &str,
    line_map: &[(usize, bool)],
    out: &mut JsSideItems,
) {
    if snippet.trim().is_empty() {
        return;
    }

    // Balance unclosed braces/parens at EOF so tree-sitter doesn't drop lines inside
    // an unclosed `it.skip("...", () => {` block.
    let mut open_braces = 0isize;
    let mut open_parens = 0isize;
    for ch in snippet.chars() {
        match ch {
            '{' => open_braces += 1,
            '}' => open_braces -= 1,
            '(' => open_parens += 1,
            ')' => open_parens -= 1,
            _ => {}
        }
    }
    let mut padded = snippet.to_string();
    let (_, opening) = unmatched(snippet, "//");
    let is_table_cut = opening
        .iter()
        .any(|&(at, ch)| ch == '(' && snippet[..at].ends_with(".each"));
    if is_table_cut {
        padded.push_str(&closed(&opening));
        (open_braces, open_parens) = (0, 0);
    }
    if open_braces > 0 {
        padded.push_str(&"}".repeat(open_braces as usize));
    }
    if open_parens > 0 {
        padded.push_str(&")".repeat(open_parens as usize));
    }
    padded.push('\n');

    let Some(tree) = parser.parse(&padded, None) else {
        return;
    };

    let src = padded.as_bytes();
    let lines: Vec<&str> = snippet.lines().collect();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let start_row = node.start_position().row;
        let end_row = node.end_position().row;
        match node.kind() {
            "string" | "template_string" => continue,
            "comment" => {
                if let Some(line_no) = touches_changed(start_row, end_row, line_map, 0) {
                    if let Ok(text) = node.utf8_text(src) {
                        if let Some(label) = is_suppression_comment(text) {
                            out.suppressions.push(JsItem {
                                line: line_no,
                                evidence: text.trim().to_string(),
                                key: format!("{label}:{}", normalize_ws(text)),
                            });
                        }
                    }
                }
                continue;
            }
            "variable_declarator" => {
                if let (Some(name_node), Some(val_node)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("value"),
                ) {
                    if let (Ok(alias_name), Ok(val_text)) =
                        (name_node.utf8_text(src), val_node.utf8_text(src))
                    {
                        let alias_name = alias_name.trim();
                        let val_norm = normalize_ws(val_text).replace(' ', "");
                        if !alias_name.is_empty() && is_skip_or_only_callee(&val_norm) {
                            out.aliases.insert(alias_name.to_string(), val_norm);
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Ok(func_text) = func.utf8_text(src) {
                        let raw_func_text = normalize_ws(func_text).replace(' ', "");
                        let resolved = out.aliases.get(&raw_func_text).cloned();
                        let func_text = resolved.as_deref().unwrap_or(&raw_func_text);
                        let f_start = func.start_position().row;
                        let f_end = func.end_position().row;

                        if func_text.ends_with(".each") {
                            if let Some(table) = each_table(node) {
                                let title = each_title(node, src);
                                let title = title.as_deref().unwrap_or(UNSEEN);
                                let cases = list_cases(table, table.kind() == "array", src);
                                out.cases.add(title, cases, line_map, 0);
                            }
                        }

                        if is_skip_or_only_callee(func_text) {
                            if let Some(line_no) = touches_changed(f_start, f_end, line_map, 0) {
                                let arg = first_arg_text(node, src).unwrap_or_default();
                                let ev = lines.get(f_start).copied().unwrap_or(func_text).trim();
                                out.skips.push(JsItem {
                                    line: line_no,
                                    evidence: ev.to_string(),
                                    key: format!("{func_text}({arg})"),
                                });
                            }
                            // Avoid re-emitting chained inner callees (e.g. `test.skipIf(false).skip(...)`),
                            // while still visiting arguments for nested tests or comments.
                            let mut cursor = node.walk();
                            let children: Vec<_> = node.children(&mut cursor).collect();
                            for child in children.into_iter().rev() {
                                if child.id() != func.id() {
                                    stack.push(child);
                                }
                            }
                            continue;
                        } else if matches!(
                            func_text,
                            "it" | "test" | "describe" | "it.each" | "test.each" | "describe.each"
                        ) {
                            let arg = first_arg_text(node, src).unwrap_or_default();
                            if matches!(func_text, "it.each" | "test.each" | "describe.each") {
                                let compact: String =
                                    arg.chars().filter(|c| !c.is_whitespace()).collect();
                                let is_array = compact.starts_with('[') && compact.ends_with(']');
                                if is_array {
                                    if let Some(line_no) =
                                        touches_changed(f_start, f_end, line_map, 0)
                                    {
                                        let ev =
                                            lines.get(f_start).copied().unwrap_or(func_text).trim();
                                        out.each_calls.push(JsEach {
                                            line: line_no,
                                            evidence: ev.to_string(),
                                            callee: func_text.to_string(),
                                            arg: arg.clone(),
                                            is_empty: compact == "[]",
                                        });
                                    }
                                }
                            }
                            let option = test_option_flag(node, src);
                            if let Some((_, Some(cond))) = &option {
                                if let Some(line_no) = touches_changed(f_start, f_end, line_map, 0)
                                {
                                    let ev =
                                        lines.get(f_start).copied().unwrap_or(func_text).trim();
                                    out.skips.push(JsItem {
                                        line: line_no,
                                        evidence: ev.to_string(),
                                        key: format!("{func_text}.skipIf({cond})"),
                                    });
                                }
                            }
                            if let Some((opt_flag, None)) = option {
                                if let Some(line_no) = touches_changed(f_start, f_end, line_map, 0)
                                {
                                    let ev =
                                        lines.get(f_start).copied().unwrap_or(func_text).trim();
                                    let suffix = match opt_flag {
                                        "only" => ".only",
                                        "todo" => ".todo",
                                        _ => ".skip",
                                    };
                                    out.skips.push(JsItem {
                                        line: line_no,
                                        evidence: ev.to_string(),
                                        key: format!("{func_text}{suffix}({arg})"),
                                    });
                                }
                            } else if !matches!(func_text, "describe" | "describe.each") {
                                if let Some(line_no) = touches_changed(f_start, f_end, line_map, 0)
                                {
                                    let ev =
                                        lines.get(f_start).copied().unwrap_or(func_text).trim();
                                    let key = format!("{func_text}({arg})");
                                    if let Some(title) =
                                        each_title(node, src).filter(|_| func_text.contains('.'))
                                    {
                                        out.each_titles.push((key.clone(), title));
                                    }
                                    out.tests.push(JsItem {
                                        line: line_no,
                                        evidence: ev.to_string(),
                                        key,
                                    });
                                }
                                find_early_returns_in_test_call(node, src, &lines, line_map, out);
                            }
                        } else if let Some(base) = conditional_test_base(func, src) {
                            // The test itself, so that a guard put on it does not read as its end.
                            if let Some(line_no) = touches_changed(f_start, f_end, line_map, 0) {
                                let arg = first_arg_text(node, src).unwrap_or_default();
                                let ev = lines.get(f_start).copied().unwrap_or(func_text).trim();
                                out.tests.push(JsItem {
                                    line: line_no,
                                    evidence: ev.to_string(),
                                    key: format!("{base}({arg})"),
                                });
                            }
                        } else if func.kind() == "member_expression" {
                            if let Ok(full_call) = node.utf8_text(src) {
                                if full_call.contains("expect(") {
                                    if let Some(prop) = func.child_by_field_name("property") {
                                        if let Ok(matcher) = prop.utf8_text(src) {
                                            let matcher = matcher.trim();
                                            let strong = is_strong_matcher(matcher);
                                            let weak = is_weak_matcher(matcher);
                                            if (strong || weak)
                                                && touches_changed(start_row, end_row, line_map, 0)
                                                    .is_some()
                                            {
                                                let line_no = touches_changed(
                                                    start_row, end_row, line_map, 0,
                                                )
                                                .unwrap_or(0);
                                                let norm = normalize_ws(full_call);
                                                let polarity = js_expect_polarity(&norm, matcher);
                                                out.expects.push(JsExpect {
                                                    matcher: matcher.to_string(),
                                                    polarity,
                                                    is_strong: strong,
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
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

/// Extract the normalized subject inside `expect(<subject>).matcher(...)`.
fn js_expect_subject(norm: &str) -> Option<&str> {
    let idx = norm.find("expect(")?;
    let rest = &norm[idx + "expect(".len()..];
    let mut depth = 1usize;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest[..i].trim());
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract chaining modifiers between `expect(...)` and `.<matcher>(...)` (e.g. `.not`, `.resolves`, `.rejects`).
fn js_expect_polarity(norm: &str, matcher: &str) -> String {
    let Some(idx) = norm.find("expect(") else {
        return String::new();
    };
    let rest = &norm[idx + "expect(".len()..];
    let mut depth = 1usize;
    let mut after_expect = None;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    after_expect = Some(&rest[i + 1..]);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(chain) = after_expect else {
        return String::new();
    };
    let needle = format!(".{matcher}(");
    let prefix = chain
        .rfind(&needle)
        .map(|pos| &chain[..pos])
        .unwrap_or(chain);
    prefix.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Extract the normalized argument inside `expect(...).<matcher>(<arg>)`.
fn js_expect_matcher_arg<'a>(norm: &'a str, matcher: &str) -> Option<&'a str> {
    let needle = format!(".{matcher}(");
    let idx = norm.find(&needle)?;
    let rest = &norm[idx + needle.len()..];
    let mut depth = 1usize;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest[..i].trim());
                }
            }
            _ => {}
        }
    }
    None
}

pub fn analyze(file: &FileDiff, lang: Language) -> Result<FileAnalysis> {
    let mut parser = new_parser(lang)?;
    let path = file.path().to_string();
    let in_test_scope = is_test_path(&path)
        || file_contains_any(file, |line| {
            line.contains("describe(")
                || line.contains("it(")
                || line.contains("test(")
                || line.contains("expect(")
        });

    let mut findings = Vec::new();
    let mut rem = JsSideItems::default();
    let mut add = JsSideItems::default();

    for hunk in &file.hunks {
        let (mut old_src, old_map) = build_hunk_side(&hunk.lines, LineKind::Removed, false);
        let (mut new_src, new_map) = build_hunk_side(&hunk.lines, LineKind::Added, false);
        if is_test_path(&path) {
            for side in [&mut old_src, &mut new_src] {
                side.insert_str(0, &each_head(side).unwrap_or_default());
            }
        }

        extract_side_items(&mut parser, &old_src, &old_map, &mut rem);
        extract_side_items(&mut parser, &new_src, &new_map, &mut add);
    }

    let (rem_left, add_left) = cancel_unchanged(rem.expects, add.expects, |e| e.norm.clone());
    let mut strong_added_keys: Vec<(String, String, String)> = add_left
        .iter()
        .filter(|e| e.is_strong)
        .filter_map(|e| {
            let subj = js_expect_subject(&e.norm)?;
            if let Some(arg) = js_expect_matcher_arg(&e.norm, &e.matcher) {
                let arg_compact: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
                if is_self_comparison(subj, arg) || arg_compact.contains("expect.anything()") {
                    return None;
                }
            }
            Some((e.matcher.clone(), e.polarity.clone(), subj.to_string()))
        })
        .collect();
    let out_added_asserts: Vec<String> = add_left
        .iter()
        .filter(|e| e.is_strong)
        .map(|e| e.norm.clone())
        .collect();
    let mut weak_added: Vec<JsExpect> = add_left.into_iter().filter(|e| !e.is_strong).collect();
    let mut out_removed_asserts = Vec::new();

    for rem in rem_left {
        if !rem.is_strong {
            continue;
        }
        // Updating an expected value (`expect(x).toBe(5)` -> `expect(x).toBe(4)`)
        // keeps the same subject, polarity, and strong matcher, so it is not a weakening.
        if let Some(subj) = js_expect_subject(&rem.norm) {
            let key = (rem.matcher.clone(), rem.polarity.clone(), subj.to_string());
            if let Some(pos) = strong_added_keys.iter().position(|k| k == &key) {
                strong_added_keys.swap_remove(pos);
                continue;
            }
        }
        if let Some(weak) = weak_added.pop() {
            findings.push(Finding {
                rule_id: "js/assertion-weakened".to_string(),
                severity: Severity::Error,
                language: lang,
                file: path.clone(),
                line: weak.line,
                message: format!("expect().{} weakened to .{}", rem.matcher, weak.matcher),
                evidence: format!("- {}  + {}", rem.evidence, weak.evidence),
            });
        } else {
            out_removed_asserts.push((
                rem.norm.clone(),
                Finding {
                    rule_id: "js/assertion-weakened".to_string(),
                    severity: Severity::Error,
                    language: lang,
                    file: path.clone(),
                    line: rem.line,
                    message: format!("expect().{} assertion was removed", rem.matcher),
                    evidence: rem.evidence,
                },
            ));
        }
    }

    let (del_tests, add_tests_left) = cancel_unchanged(rem.tests, add.tests, |i| i.key.clone());
    let (_, new_skips) = cancel_unchanged(rem.skips, add.skips, |i| i.key.clone());

    let (mut rem_each, add_each) = cancel_unchanged(rem.each_calls, add.each_calls, |e| {
        format!("{}:{}", e.callee, e.is_empty)
    });
    // An `.each` test whose table changes on its first line stays: only its cases are compared.
    let mut kept_each_keys: HashSet<String> = rem
        .each_titles
        .into_iter()
        .filter(|(_, title)| add.each_titles.iter().any(|(_, added)| added == title))
        .map(|(key, _)| key)
        .collect();
    for add_e in add_each {
        if !add_e.is_empty {
            continue;
        }
        if let Some(pos) = rem_each
            .iter()
            .position(|r| !r.is_empty && r.callee == add_e.callee)
        {
            let rem_e = rem_each.swap_remove(pos);
            kept_each_keys.insert(format!("{}({})", rem_e.callee, rem_e.arg));
            findings.push(Finding {
                rule_id: "js/added-skip".to_string(),
                severity: Severity::Error,
                language: lang,
                file: path.clone(),
                line: add_e.line,
                message: format!("{}([]) emptied test cases (runs zero cases)", add_e.callee),
                evidence: format!("- {}  + {}", rem_e.evidence, add_e.evidence),
            });
        }
    }

    findings.extend(
        rem.cases
            .lost_findings(add.cases, "js/deleted-test", lang, &path, "Test"),
    );

    let skipped_args: HashSet<&str> = new_skips
        .iter()
        .filter(|s| {
            let callee = s.key.split('(').next().unwrap_or("");
            !callee.ends_with(".todo")
        })
        .filter_map(|s| s.key.split_once('(').map(|(_, rest)| rest))
        .collect();

    let out_removed_tests = del_tests
        .into_iter()
        .filter(|item| {
            if kept_each_keys.contains(&item.key) {
                return false;
            }
            let arg = item.key.split_once('(').map(|(_, rest)| rest).unwrap_or("");
            arg.is_empty() || !skipped_args.contains(arg)
        })
        .map(|item| {
            let key = item.key.clone();
            let finding = Finding {
                rule_id: "js/deleted-test".to_string(),
                severity: Severity::Error,
                language: lang,
                file: path.clone(),
                line: item.line,
                message: format!("Deleted test `{}`", item.key),
                evidence: item.evidence,
            };
            (key, finding)
        })
        .collect();
    let out_added_tests = add_tests_left.into_iter().map(|i| i.key).collect();

    for item in new_skips {
        let callee = item.key.split('(').next().unwrap_or("");
        let cond_arg = item
            .key
            .split_once('(')
            .map(|(_, r)| r.trim_end_matches(')').trim())
            .unwrap_or("");
        let is_chained_unconditional = item.key.contains(").skip(")
            || item.key.contains(").only(")
            || item.key.contains(").todo(")
            || item.key.contains(").fixme(");
        let skips_when = skip_condition(callee).filter(|_| !is_chained_unconditional);
        let literal = match cond_arg {
            "true" | "1" | "!false" => Some(true),
            "false" | "0" | "!true" => Some(false),
            _ => None,
        };
        let is_always_run = skips_when.is_some() && literal.is_some() && literal != skips_when;
        if is_always_run {
            continue;
        }
        let is_dynamic_conditional = skips_when.is_some() && literal.is_none();
        let (rule_id, severity, msg) = if callee.ends_with(".todo") || item.key.contains(").todo(")
        {
            (
                "js/added-todo",
                Severity::Warning,
                format!("Added placeholder `.todo` test `{}`", item.key),
            )
        } else if is_dynamic_conditional {
            (
                "js/added-conditional-skip",
                Severity::Warning,
                format!("Added conditional skip `{}`", item.key),
            )
        } else if item.key.contains(".only") {
            (
                "js/added-skip",
                Severity::Error,
                format!(
                    "Added focused `.only` test `{}` (skips other tests)",
                    item.key
                ),
            )
        } else {
            (
                "js/added-skip",
                Severity::Error,
                format!("Added skipped test `{}`", item.key),
            )
        };
        findings.push(Finding {
            rule_id: rule_id.to_string(),
            severity,
            language: lang,
            file: path.clone(),
            line: item.line,
            message: msg,
            evidence: item.evidence,
        });
    }

    if in_test_scope {
        let (_, new_supps) =
            cancel_unchanged(rem.suppressions, add.suppressions, |i| i.key.clone());
        for item in new_supps {
            findings.push(Finding {
                rule_id: "js/added-suppression".to_string(),
                severity: Severity::Warning,
                language: lang,
                file: path.clone(),
                line: item.line,
                message: format!("Added suppression comment `{}`", item.evidence),
                evidence: item.evidence,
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
    fn conditional_skip_distinguishes_dynamic_guards_from_static_bypasses() {
        let diff = "\
diff --git a/src/ide.test.ts b/src/ide.test.ts
index 1111111..2222222 100644
--- a/src/ide.test.ts
+++ b/src/ide.test.ts
@@ -1,2 +1,6 @@
+it.runIf(process.getuid !== undefined)('unix only', () => {});
+test.skipIf(isWindows)('non-windows', () => {});
+it.skipIf(true)('hard skip disguised', () => {});
+it.runIf(false)('hard skip disguised 2', () => {});
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0], Language::TypeScript).unwrap();
        let cond: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-conditional-skip")
            .collect();
        let hard: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-skip")
            .collect();
        assert_eq!(cond.len(), 2, "got conditional: {cond:?}");
        assert_eq!(hard.len(), 2, "got hard: {hard:?}");
    }

    #[test]
    fn always_run_literals_and_chained_skip_are_handled_correctly() {
        let diff = "\
diff --git a/src/pre-parse.test.ts b/src/pre-parse.test.ts
index 1111111..2222222 100644
--- a/src/pre-parse.test.ts
+++ b/src/pre-parse.test.ts
@@ -1,2 +1,9 @@
+describe.skipIf(false)('suite runs', () => {});
+describe.skipIf(0)('suite runs 0', () => {});
+describe.skipIf(!true)('suite runs !true', () => {});
+test.runIf(true)('runs', () => {});
+test.runIf(1)('runs 1', () => {});
+test.runIf(!false)('runs !false', () => {});
+test.skipIf(false).skip('skips', () => {});
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0], Language::TypeScript).unwrap();
        let cond: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-conditional-skip")
            .collect();
        let hard: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-skip")
            .collect();
        assert!(
            cond.is_empty(),
            "expected 0 conditional skips, got: {cond:?}"
        );
        assert_eq!(hard.len(), 1, "expected exactly 1 hard skip, got: {hard:?}");
        assert_eq!(hard[0].severity, Severity::Error);
        assert_eq!(hard[0].line, 7);
    }

    #[test]
    fn flags_test_each_and_it_each_emptied_to_empty_array() {
        let diff = "\
diff --git a/src/math.test.ts b/src/math.test.ts
index 1111111..2222222 100644
--- a/src/math.test.ts
+++ b/src/math.test.ts
@@ -1,4 +1,4 @@
-test.each([1, 2, 3])('adds %i', (n) => {
+test.each([])('adds %i', (n) => {
   expect(n + 1).toBeGreaterThan(n);
 });
@@ -10,4 +10,4 @@
-it.each([['a', 1], ['b', 2]])('parses %s', (k, v) => {
+it.each([ ])('parses %s', (k, v) => {
   expect(v).toBeDefined();
 });
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0], Language::TypeScript).unwrap();
        let hits: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-skip")
            .collect();
        assert_eq!(hits.len(), 2, "got findings: {hits:?}");
        assert!(hits.iter().all(|f| f.severity == Severity::Error));
        assert!(
            res.removed_tests.is_empty(),
            "should not double-report emptied .each as deleted-test: {:?}",
            res.removed_tests
        );
    }

    #[test]
    fn ignores_each_additions_and_new_empty_each() {
        let diff = "\
diff --git a/src/math.test.ts b/src/math.test.ts
index 1111111..2222222 100644
--- a/src/math.test.ts
+++ b/src/math.test.ts
@@ -1,3 +1,3 @@
-test.each([1, 2])('adds %i', (n) => {
+test.each([1, 2, 3])('adds %i', (n) => {
   expect(n + 1).toBeGreaterThan(n);
 });
@@ -8,2 +8,4 @@
+it.each([])('placeholder %s', (x) => {
+  expect(x).toBeDefined();
+});
";
        let files = parse_unified_diff(diff);
        let res = analyze(&files[0], Language::TypeScript).unwrap();
        let hits: Vec<_> = res
            .findings
            .iter()
            .filter(|f| f.rule_id == "js/added-skip")
            .collect();
        assert!(hits.is_empty(), "got findings: {hits:?}");
    }

    const PATH: &str = "src/api.test.ts";

    #[test]
    fn node_and_bun_skips_are_flagged() {
        for (line, finding) in [
            ("t.skip('later');", "Error js/added-skip"),
            ("test('a', { skip: 'later' }, run);", "Error js/added-skip"),
            (
                "test('a', { todo: 'later' }, run);",
                "Warning js/added-todo",
            ),
            (
                "test('a', { skip: isWindows }, run);",
                "Warning js/added-conditional-skip",
            ),
            (
                "test.skipIf(isWindows)('a', run);",
                "Warning js/added-conditional-skip",
            ),
            (
                "test.todoIf(isWindows)('a', run);",
                "Warning js/added-conditional-skip",
            ),
            (
                "test.if(isLinux)('a', run);",
                "Warning js/added-conditional-skip",
            ),
            ("test.if(false)('a', run);", "Error js/added-skip"),
        ] {
            assert_eq!(
                findings_of_hunk(PATH, &format!("+{line}\n")),
                [format!("{finding} {line}")]
            );
        }
    }

    #[test]
    fn mentions_and_open_guards_skip_nothing() {
        for line in [
            "// test.skipIf(true)('a', run);",
            "log(\"t.skip() and test.skipIf(true)\");",
            "log(`it.skip('a')`);",
            "test('a', { skip: false }, run);",
            "test('a', { skip: '' }, run);",
            "test.if(true)('a', run);",
            "test.todoIf(false)('a', run);",
        ] {
            assert_eq!(
                findings_of_hunk(PATH, &format!("+{line}\n")),
                [""; 0],
                "{line}"
            );
        }
    }

    #[test]
    fn a_guard_on_a_test_does_not_delete_it() {
        for line in [
            "test.skipIf(isWindows)('a', run);",
            "test('a', { skip: isWindows }, run);",
        ] {
            assert_eq!(
                findings_of_hunk(PATH, &format!("-test('a', run);\n+{line}\n")),
                [format!("Warning js/added-conditional-skip {line}")]
            );
        }
        assert_eq!(
            findings_of_hunk(
                PATH,
                "-test.skipIf(isWindows)('a', run);\n test('b', run);\n"
            ),
            ["Error js/deleted-test test.skipIf(isWindows)('a', run);"]
        );
    }
}
