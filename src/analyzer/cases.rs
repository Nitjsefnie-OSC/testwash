//! Cases of parameterized tests: `[InlineData(1)]`, `@ValueSource(ints = {1, 2})`, `#[case(1)]`,
//! and the lists of `@pytest.mark.parametrize`, `test.each` and Go's table tests.

use std::collections::{BTreeMap, HashSet};

use tree_sitter::Node;

use crate::analyzer::{cancel_unchanged, normalize_ws, touches_changed};
use crate::model::{Finding, Language, Severity};

/// Name of a test that its hunk does not show.
pub const UNSEEN: &str = "__tw_dummy__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseKind {
    /// One case, written out in the attribute.
    Case,
    /// A test without parameters, which takes the place of one case when it is added.
    PlainTest,
    /// Cases kept elsewhere (`[MemberData]`, `@MethodSource`), any number of them.
    Source,
}

#[derive(Debug, Clone)]
pub struct Case {
    pub kind: CaseKind,
    pub method: String,
    pub text: String,
    pub line: usize,
}

/// Cases as `(first row, last row, text)`.
pub type CaseRows = Vec<(usize, usize, String)>;

/// The whole of `node` as one case.
pub fn case_row(node: Node<'_>, src: &[u8]) -> (usize, usize, String) {
    let text = normalize_ws(node.utf8_text(src).unwrap_or_default());
    (node.start_position().row, node.end_position().row, text)
}

/// The items of a list as one case each.
pub fn list_rows(list: Node<'_>, src: &[u8]) -> CaseRows {
    let mut cursor = list.walk();
    list.named_children(&mut cursor)
        .filter(|item| !item.kind().ends_with("comment"))
        .map(|item| case_row(item, src))
        .collect()
}

/// A list of cases, or a source when it is not written out. An empty list counts as a source,
/// since `added-skip` flags it.
pub fn list_cases(list: Node<'_>, is_written_out: bool, src: &[u8]) -> (CaseKind, CaseRows) {
    let rows = list_rows(list, src);
    if is_written_out && !rows.is_empty() {
        (CaseKind::Case, rows)
    } else {
        (CaseKind::Source, vec![case_row(list, src)])
    }
}

/// Brackets with their offsets in a text.
pub type Brackets = Vec<(usize, char)>;

fn partner(bracket: char) -> char {
    match bracket {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        ')' => '(',
        ']' => '[',
        _ => '{',
    }
}

/// Closing brackets that nothing in `text` opens and opening ones that nothing closes, as a hunk
/// from the middle of a list has them. Strings and comments, which start with `comment`, are skipped.
pub fn unmatched(text: &str, comment: &str) -> (Brackets, Brackets) {
    let (mut closing, mut opening) = (Brackets::new(), Brackets::new());
    let (mut in_comment, mut is_escaped) = (false, false);
    let mut quote = None;
    for (at, ch) in text.char_indices() {
        if ch == '\n' {
            (in_comment, is_escaped) = (false, false);
            quote = quote.filter(|q| *q == '`');
        } else if in_comment || is_escaped {
            is_escaped = false;
        } else if let Some(end) = quote {
            is_escaped = ch == '\\';
            quote = quote.filter(|_| ch != end);
        } else if text[at..].starts_with(comment) {
            in_comment = true;
        } else if matches!(ch, '\'' | '"') || (ch == '`' && comment != "#") {
            quote = Some(ch);
        } else if matches!(ch, '(' | '[' | '{') {
            opening.push((at, ch));
        } else if matches!(ch, ')' | ']' | '}') {
            if opening.last().is_some_and(|(_, open)| partner(*open) == ch) {
                opening.pop();
            } else {
                closing.push((at, ch));
            }
        }
    }
    (closing, opening)
}

/// `head`, then what opens the brackets in `closing`.
pub fn reopened(head: &str, closing: &[(usize, char)]) -> String {
    let brackets = closing.iter().rev().map(|(_, ch)| partner(*ch));
    head.chars().chain(brackets).collect()
}

/// What closes the brackets in `opening`.
pub fn closed(opening: &[(usize, char)]) -> String {
    reopened("", opening)
}

/// Changed cases of one side of a file, and the methods that its hunks show.
#[derive(Default)]
pub struct Cases {
    pub changed: Vec<Case>,
    pub methods: HashSet<String>,
}

impl Cases {
    /// Take in the changed cases of a list of `method`.
    pub fn add(
        &mut self,
        method: &str,
        (kind, rows): (CaseKind, CaseRows),
        line_map: &[(usize, bool)],
        row_offset: usize,
    ) {
        self.methods.insert(method.to_string());
        for (first, last, text) in rows {
            if let Some(line) = touches_changed(first, last, line_map, row_offset) {
                // `*CASES` and `...cases` stand for any number of cases.
                let is_spread = text.starts_with('*') || text.starts_with("...");
                self.changed.push(Case {
                    kind: if is_spread { CaseKind::Source } else { kind },
                    method: method.to_string(),
                    text,
                    line,
                });
            }
        }
    }

    /// A finding for each test that stays with fewer cases. `what` says what the test is.
    pub fn lost_findings(
        self,
        added: Cases,
        rule_id: &str,
        language: Language,
        path: &str,
        what: &str,
    ) -> Vec<Finding> {
        self.lost(added)
            .into_iter()
            .map(|(case, count)| Finding {
                rule_id: rule_id.to_string(),
                severity: Severity::Error,
                language,
                file: path.to_string(),
                line: case.line,
                message: if case.method == UNSEEN {
                    format!("{what} lost {count} of its cases")
                } else {
                    format!("{what} `{}` lost {count} of its cases", case.method)
                },
                evidence: case.text,
            })
            .collect()
    }

    /// First lost case and number of lost cases of each method that stays with fewer cases.
    /// An edited case and a list that moves to a data source lose nothing.
    pub fn lost(self, added: Cases) -> Vec<(Case, usize)> {
        let methods = added.methods;
        let (removed, added) = cancel_unchanged(self.changed, added.changed, |c| {
            (c.method.clone(), c.text.clone())
        });
        let mut lost: BTreeMap<String, Vec<Case>> = BTreeMap::new();
        for case in removed {
            if case.kind == CaseKind::Case && methods.contains(&case.method) {
                lost.entry(case.method.clone()).or_default().push(case);
            }
        }
        for case in added {
            if let Some(cases) = lost.get_mut(&case.method) {
                if case.kind == CaseKind::Source {
                    cases.clear();
                } else {
                    cases.pop();
                }
            }
        }
        lost.into_values()
            .filter_map(|cases| {
                let count = cases.len();
                cases.into_iter().next().map(|first| (first, count))
            })
            .collect()
    }
}
