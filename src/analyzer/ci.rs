use crate::diff::{DiffLine, FileDiff, LineKind};
use crate::model::{Finding, Language, Severity};

#[derive(Clone, Copy)]
enum Provider {
    GitHubActions,
    GitLab,
    CircleCi,
    Buildkite,
    AzurePipelines,
    Bitbucket,
    Drone,
    Travis,
    Woodpecker,
    AppVeyor,
    Semaphore,
}

impl Provider {
    fn from_path(path: &str) -> Option<Self> {
        let norm = format!("/{}", path.replace('\\', "/").to_ascii_lowercase());
        let is_yaml = norm.ends_with(".yml") || norm.ends_with(".yaml");
        if is_yaml && norm.contains("/.github/workflows/") {
            Some(Self::GitHubActions)
        } else if norm.ends_with(".gitlab-ci.yml") {
            // GitLab templates are named `<name>.gitlab-ci.yml`.
            Some(Self::GitLab)
        } else if norm.ends_with("/.circleci/config.yml") {
            Some(Self::CircleCi)
        } else if is_yaml && norm.contains("/.buildkite/") {
            Some(Self::Buildkite)
        } else if norm.ends_with("/azure-pipelines.yml") || norm.ends_with("/azure-pipelines.yaml")
        {
            Some(Self::AzurePipelines)
        } else if norm.ends_with("/bitbucket-pipelines.yml") {
            Some(Self::Bitbucket)
        } else if norm.ends_with("/.drone.yml") || norm.ends_with("/.drone.yaml") {
            Some(Self::Drone)
        } else if norm.ends_with("/.travis.yml") {
            Some(Self::Travis)
        } else if is_yaml && (norm.contains("/.woodpecker/") || norm.contains("/.woodpecker.y")) {
            Some(Self::Woodpecker)
        } else if norm.ends_with("/appveyor.yml") || norm.ends_with("/.appveyor.yml") {
            Some(Self::AppVeyor)
        } else if is_yaml && norm.contains("/.semaphore/") {
            Some(Self::Semaphore)
        } else {
            None
        }
    }

    fn config_name(self) -> &'static str {
        match self {
            Self::GitHubActions => "GitHub Actions workflow",
            Self::GitLab => "GitLab CI pipeline",
            Self::CircleCi => "CircleCI config",
            Self::Buildkite => "Buildkite pipeline",
            Self::AzurePipelines => "Azure Pipelines config",
            Self::Bitbucket => "Bitbucket Pipelines config",
            Self::Drone => "Drone CI pipeline",
            Self::Travis => "Travis CI config",
            Self::Woodpecker => "Woodpecker CI workflow",
            Self::AppVeyor => "AppVeyor config",
            Self::Semaphore => "Semaphore pipeline",
        }
    }
}

pub(crate) fn is_ci_config_path(path: &str) -> bool {
    Provider::from_path(path).is_some()
}

/// Strip a trailing YAML `# comment` only when `#` occurs outside quotes.
fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' && q == b'"' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'#' => return line[..i].trim(),
            _ => {}
        }
    }
    line.trim()
}

fn is_weakening_ci_line(provider: Provider, line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let code = strip_yaml_comment(trimmed);
    let lower = code.to_ascii_lowercase();
    if let Some((key, val)) = lower.split_once(':') {
        let key_t = key.trim().trim_start_matches("- ").trim_start();
        let v = val.trim().trim_matches('"').trim_matches('\'');
        if key_t == "continue-on-error"
            && (v == "true" || v == "yes" || (v.contains("true") && v.starts_with("${{")))
        {
            return Some("continue-on-error: true");
        }
        match (provider, key_t) {
            (Provider::GitLab, "allow_failure") if v == "true" || v == "yes" => {
                return Some("allow_failure: true");
            }
            (Provider::GitLab, "when") if v == "never" => return Some("when: never"),
            (Provider::Buildkite, "soft_fail")
                if v == "true"
                    || v == "yes"
                    || (v.starts_with('[') && v.contains("exit_status")) =>
            {
                return Some("soft_fail: true");
            }
            (Provider::AzurePipelines, "continueonerror") if v == "true" || v == "yes" => {
                return Some("continueOnError: true");
            }
            (Provider::AzurePipelines, "enabled") if v == "false" || v == "no" => {
                return Some("enabled: false");
            }
            (Provider::Bitbucket, "strategy") if v == "ignore" => return Some("strategy: ignore"),
            (Provider::Bitbucket, "on-fail") if v.contains("strategy") && v.contains("ignore") => {
                return Some("strategy: ignore");
            }
            (Provider::Drone | Provider::Woodpecker, "failure") if v == "ignore" => {
                return Some("failure: ignore");
            }
            // The value is a list of jobs, mostly on the lines below.
            (Provider::Travis | Provider::AppVeyor, "allow_failures") if v != "[]" => {
                return Some("allow_failures");
            }
            (Provider::AppVeyor, "test") if matches!(v, "off" | "false" | "no") => {
                return Some("test: off");
            }
            _ => {}
        }
        if key_t == "if"
            && (v == "false"
                || v == "0"
                || v == "${{ false }}"
                || v == "${{false}}"
                || v == "${{ !true }}"
                || v == "${{!true}}")
        {
            return Some("if: false");
        }
    }
    weakening_command(&lower)
}

/// Semaphore: a block that every run skips, `skip: { when: "true" }` or `run: { when: "false" }`,
/// also with `when` on its own line.
fn is_skipped_block(lines: &[DiffLine], at: usize) -> Option<&'static str> {
    let compact = |line: &str| {
        let code = strip_yaml_comment(line).to_ascii_lowercase();
        code.replace([' ', '"', '\'', '{', '}'], "")
    };
    let column = |line: &str| line.len() - line.trim_start().len();
    let line = &lines[at].content;
    let mut entry = compact(line);
    if entry.starts_with("when:") {
        let parent = lines[..at]
            .iter()
            .rev()
            .filter(|dl| dl.kind != LineKind::Removed)
            .find(|dl| !compact(&dl.content).is_empty() && column(&dl.content) < column(line))?;
        entry.insert_str(0, &compact(&parent.content));
    }
    match entry.trim_start_matches('-') {
        "skip:when:true" => Some("skip: { when: \"true\" }"),
        "run:when:false" => Some("run: { when: \"false\" }"),
        _ => None,
    }
}

/// A shell command, in lower case, that hides a failure or leaves tests out.
fn weakening_command(lower: &str) -> Option<&'static str> {
    if lower.contains("|| true") || lower.contains("||true") {
        Some("|| true")
    } else if lower.contains("|| exit 0") || lower.contains("||exit 0") {
        Some("|| exit 0")
    } else if lower.contains("|| return 0") || lower.contains("||return 0") {
        Some("|| return 0")
    } else if lower.contains("; true") || lower.contains(";true") {
        Some("; true")
    } else if lower.contains("; exit 0") || lower.contains(";exit 0") {
        Some("; exit 0")
    } else if lower.contains("; :") || lower.contains(";:") {
        Some("; :")
    } else if lower.contains("|| :") || lower.contains("||:") {
        Some("|| :")
    } else if lower.contains("set +e") || lower.contains("set +o errexit") {
        Some("set +e")
    } else if lower.contains("--passwithnotests") {
        Some("--passWithNoTests")
    } else if lower.contains("--collect-only") {
        Some("--collect-only")
    } else if lower.contains("--no-run") {
        Some("--no-run")
    } else if lower.contains("-dskiptests") || lower.contains("-dmaven.test.skip=true") {
        Some("-DskipTests")
    } else if lower.contains("go test") && lower.contains("-run ^$") {
        Some("go test -run ^$")
    } else if lower.contains("cargo test") && lower.contains("--skip") {
        Some("cargo test --skip")
    } else if lower.contains("cargo test")
        && (lower.contains(" --exclude ") || lower.contains(" --exclude="))
    {
        Some("cargo test --exclude")
    } else if lower.contains("pytest")
        && (lower.contains("-k \"not ") || lower.contains("-k 'not "))
    {
        Some("pytest -k \"not ...\"")
    } else if lower.contains("pytest")
        && (lower.contains("--ignore-glob")
            || lower.contains("--ignore=")
            || lower.contains("--ignore "))
    {
        Some("pytest --ignore")
    } else {
        None
    }
}

fn is_test_glob_pattern(raw: &str) -> bool {
    let p = raw
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    p == "tests"
        || p == "test"
        || p == "__tests__"
        || p.starts_with("tests/")
        || p.starts_with("test/")
        || p.starts_with("__tests__/")
        || p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("/__tests__/")
        || p.contains("*_test.")
        || p.contains("*.test.")
        || p.contains("*.spec.")
        || p.contains("test_*")
        || p.ends_with("_test.py")
        || p.ends_with("_test.go")
        || p.ends_with("_test.rs")
}

/// GitHub Actions: newly added `paths-ignore` patterns that hide test directories or test files
/// from triggering CI checks (inline array or YAML list item under `paths-ignore:`).
fn is_paths_ignore_hiding_tests(lines: &[DiffLine], at: usize) -> Option<&'static str> {
    let line = &lines[at].content;
    let code = strip_yaml_comment(line);
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("paths-ignore:")
        .map(str::trim)
        .filter(|s| s.starts_with('['))
    {
        let inner = rest.trim_start_matches('[').trim_end_matches(']');
        if inner.split(',').any(is_test_glob_pattern) {
            return Some("paths-ignore hiding tests");
        }
        return None;
    }
    if let Some(item) = trimmed.strip_prefix("- ") {
        if !is_test_glob_pattern(item) {
            return None;
        }
        let item_col = line.len() - line.trim_start().len();
        let parent = lines[..at]
            .iter()
            .rev()
            .filter(|dl| dl.kind != LineKind::Removed)
            .find(|dl| {
                let c = strip_yaml_comment(&dl.content);
                !c.is_empty() && (dl.content.len() - dl.content.trim_start().len()) < item_col
            })?;
        let parent_key = strip_yaml_comment(&parent.content).to_ascii_lowercase();
        if parent_key == "paths-ignore:" {
            return Some("paths-ignore hiding tests");
        }
    }
    None
}

pub fn analyze(file: &FileDiff) -> Vec<Finding> {
    let path = file.path();
    let Some(provider) = Provider::from_path(path) else {
        return Vec::new();
    };

    let mut findings = Vec::new();
    for hunk in &file.hunks {
        for (at, dl) in hunk.lines.iter().enumerate() {
            if dl.kind != LineKind::Added {
                continue;
            }
            let skipped = matches!(provider, Provider::Semaphore)
                .then(|| is_skipped_block(&hunk.lines, at))
                .flatten();
            let paths_ignored = matches!(provider, Provider::GitHubActions)
                .then(|| is_paths_ignore_hiding_tests(&hunk.lines, at))
                .flatten();
            if let Some(pattern) = skipped
                .or(paths_ignored)
                .or_else(|| is_weakening_ci_line(provider, &dl.content))
            {
                findings.push(Finding {
                    rule_id: "ci/workflow-weakened".to_string(),
                    severity: Severity::Warning,
                    language: Language::Yaml,
                    file: path.to_string(),
                    line: dl.new_line.unwrap_or(1),
                    message: format!("{} weakened with `{pattern}`", provider.config_name()),
                    evidence: dl.content.trim().to_string(),
                });
            }
        }
    }
    findings
}

fn is_weakening_package_json_line(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (key, val) = lower.split_once(':')?;
    let key_clean = key.trim().trim_matches('"').trim_matches('\'');
    if key_clean != "test" && !key_clean.starts_with("test:") {
        return None;
    }
    let v = val
        .trim()
        .trim_end_matches(',')
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if v.is_empty() {
        return Some("empty test script");
    }
    if v == "true" || v == ":" || v == "exit 0" || v.starts_with("echo ") || v == "echo" {
        return Some("no-op test script");
    }
    if v.contains("|| true")
        || v.contains("||true")
        || v.contains("|| exit 0")
        || v.contains("; true")
        || v.contains("--passwithnotests")
    {
        return Some("test script swallows failures");
    }
    None
}

fn is_weakening_js_runner_config_line(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('*') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("passwithnotests") && lower.contains("true") {
        return Some("passWithNoTests: true");
    }
    for key in ["exclude", "testpathignorepatterns"] {
        if let Some(pos) = lower.find(key) {
            let before_ok = pos == 0
                || !lower.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && lower.as_bytes()[pos - 1] != b'_';
            let after = &lower[pos + key.len()..];
            let after_t = after.trim_start();
            if before_ok && (after_t.starts_with(':') || after_t.starts_with('=')) {
                let rhs = after_t[1..].trim();
                if rhs != "[]" && !rhs.is_empty() && !rhs.starts_with("[]") {
                    return Some(if key == "exclude" {
                        "exclude"
                    } else {
                        "testPathIgnorePatterns"
                    });
                }
            }
        }
    }
    None
}

fn is_weakening_pytest_config_line(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("--ignore-glob") {
        Some("--ignore-glob")
    } else if lower.contains("--ignore=") || lower.contains("--ignore ") {
        Some("--ignore")
    } else if lower.contains("--deselect") {
        Some("--deselect")
    } else if let Some(rest) = lower.strip_prefix("norecursedirs") {
        let rest = rest.trim_start();
        if let Some(val) = rest.strip_prefix('=') {
            let v = val.trim();
            if !v.is_empty() && v != "[]" {
                Some("norecursedirs")
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    }
}

/// What the lines above say about a line of a build file. It is fed every line of the new side
/// of a hunk, in order.
#[derive(Default)]
struct BuildScope {
    in_comment: bool,
    /// Gradle: the open blocks.
    blocks: Vec<GradleBlock>,
    /// Gradle: whether the last expression selects test tasks. A `.` goes on from it.
    selects_tests: bool,
    /// Make, just and Task: whether a recipe line here belongs to a test target.
    in_test_target: bool,
    /// Make and just: a recipe line that ended with `\`, and whether it was weakened by then.
    open_recipe: Option<(String, bool)>,
    /// Task: the keys around this line, each with its column.
    keys: Vec<(usize, String)>,
    /// Task: the column that a text of several lines stands behind, and whether it is a command.
    open_text: Option<(usize, bool)>,
    /// Task: whether the last command runs tests.
    ran_tests: bool,
    /// Jenkins: the open blocks.
    pipeline: Vec<PipelineBlock>,
    /// Jenkins: the statement so far. One with an open `(` goes on in the next line.
    statement: String,
    open_parens: i32,
    /// Jenkins: the quote that ends the open string, and whether a shell step runs it.
    script: Option<(&'static str, bool)>,
}

#[derive(Clone, Copy)]
struct GradleBlock {
    /// Whether it configures test tasks or, for a filter, lets them through.
    is_test: bool,
    /// `matching { ... }`, which only selects tasks.
    is_filter: bool,
}

#[derive(Clone, Copy, Default)]
struct PipelineBlock {
    /// Whether the stage around it tests. None when no stage was seen, as in a hunk inside one.
    in_test_stage: Option<bool>,
    /// `when`, or `allOf` in it: one false condition skips the stage.
    is_when: bool,
    /// `expression` in such a block, until its first statement was read.
    at_start_of_condition: bool,
}

impl BuildScope {
    fn maven(&mut self, line: &str) -> Option<&'static str> {
        let mut code = String::new();
        let mut rest = line;
        loop {
            let marker = if self.in_comment { "-->" } else { "<!--" };
            let (text, after) = match rest.split_once(marker) {
                Some((text, after)) => (text, Some(after)),
                None => (rest, None),
            };
            if !self.in_comment {
                code.extend(text.chars().filter(|c| !c.is_whitespace()));
            }
            let Some(after) = after else { break };
            self.in_comment = !self.in_comment;
            rest = after;
        }
        [
            "<skipTests>true</skipTests>",
            "<skipITs>true</skipITs>",
            "<maven.test.skip>true</maven.test.skip>",
        ]
        .into_iter()
        .find(|element| code.contains(element))
    }

    fn gradle(&mut self, line: &str) -> Option<&'static str> {
        let mut found = None;
        let mut statement = String::new();
        let mut quote = None;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if self.in_comment {
                if c == '*' && chars.next_if_eq(&'/').is_some() {
                    self.in_comment = false;
                }
                continue;
            }
            if let Some(q) = quote {
                statement.push(c);
                if c == '\\' {
                    statement.extend(chars.next());
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '/' if chars.peek() == Some(&'/') => break,
                '/' if chars.next_if_eq(&'*').is_some() => self.in_comment = true,
                '{' => {
                    self.blocks.push(GradleBlock {
                        is_test: self.selects_gradle_tests(&statement),
                        is_filter: statement.trim_end().ends_with(".matching"),
                    });
                    self.selects_tests = false;
                    statement.clear();
                }
                '}' | ';' => {
                    found = found.or(self.gradle_statement(&statement));
                    statement.clear();
                    if c == '}' {
                        let block = self.blocks.pop();
                        self.selects_tests = block.is_some_and(|b| b.is_filter && b.is_test);
                    }
                }
                _ => {
                    if c == '"' || c == '\'' {
                        quote = Some(c);
                    }
                    statement.push(c);
                }
            }
        }
        found.or(self.gradle_statement(&statement))
    }

    fn selects_gradle_tests(&self, expression: &str) -> bool {
        is_gradle_test_task(expression)
            || (self.selects_tests && expression.trim_start().starts_with('.'))
    }

    fn gradle_statement(&mut self, statement: &str) -> Option<&'static str> {
        if statement.trim().is_empty() {
            return None;
        }
        self.selects_tests = self.selects_gradle_tests(statement);
        if let Some(filter) = self.blocks.last_mut().filter(|block| block.is_filter) {
            filter.is_test |= is_gradle_test_predicate(statement);
            return None;
        }
        let words: Vec<&str> = statement
            .split(|c: char| c.is_whitespace() || "'\",()[]".contains(c))
            .filter(|word| !word.is_empty())
            .collect();
        if words.windows(2).any(|pair| {
            pair[0] == "-x" && is_test_task_name(pair[1].rsplit(':').next().unwrap_or(""))
        }) {
            return Some("-x test");
        }
        let in_test_task = self.blocks.last().is_some_and(|block| block.is_test);
        let statement = statement.trim();
        // `enabled = false`, `enabled false` and `setEnabled(false)`, here or on a named task.
        if let Some(target) = statement.trim_end_matches(')').strip_suffix("false") {
            let target = target.trim_end_matches([' ', '=', '(']);
            let (task, property) = target.rsplit_once('.').unwrap_or(("it", target));
            if matches!(property, "enabled" | "isEnabled" | "setEnabled")
                && (is_gradle_test_task(task) || (in_test_task && matches!(task, "it" | "this")))
            {
                return Some("enabled = false");
            }
        }
        (in_test_task && words.first() == Some(&"exclude")).then_some("exclude")
    }

    fn make(&mut self, line: &str) -> Option<&'static str> {
        let recipe = if self.open_recipe.is_some() {
            line
        } else if let Some(recipe) = line.strip_prefix('\t') {
            recipe
        } else if line.starts_with([' ', '#']) {
            return None;
        } else {
            let (targets, rest) = line.split_once(':')?;
            if targets.contains('=') || rest.trim_start_matches(':').starts_with('=') {
                return None;
            }
            self.in_test_target = targets.split_whitespace().any(is_make_test_target);
            rest.split_once(';')?.1
        };
        self.recipe_line(recipe)
    }

    fn just(&mut self, line: &str) -> Option<&'static str> {
        if self.open_recipe.is_some() || line.starts_with([' ', '\t']) {
            return self.recipe_line(line.trim_start());
        }
        // `test-unit *args: build`. A `[` opens an attribute, `:=` assigns.
        let (header, rest) = line.split_once(':')?;
        if !line.starts_with(['#', '[']) && !rest.starts_with('=') {
            let name = header.trim_start_matches('@').split_whitespace().next();
            self.in_test_target = name.is_some_and(is_make_test_target);
        }
        None
    }

    fn recipe_line(&mut self, line: &str) -> Option<&'static str> {
        let (recipe, was_weakened) = match self.open_recipe.take() {
            Some((start, weakened)) => (format!("{start} {}", line.trim_start()), weakened),
            None => (line.to_string(), false),
        };
        let found = weakening_recipe(&recipe);
        if let Some(start) = recipe.strip_suffix('\\') {
            self.open_recipe = Some((start.trim_end().to_string(), found.is_some()));
        }
        found.filter(|_| self.in_test_target && !was_weakened)
    }

    /// A Taskfile. Only what a task runs is read: `cmd`, `cmds` and the short forms
    /// `test: <command>` and `test: [<command>]`.
    fn taskfile(&mut self, line: &str) -> Option<&'static str> {
        let code = strip_yaml_comment(line);
        if code.is_empty() {
            return None;
        }
        let mut column = line.len() - line.trim_start().len();
        if let Some((above, is_command)) = self.open_text {
            if column > above {
                return if is_command {
                    self.task_command(code)
                } else {
                    None
                };
            }
            self.open_text = None;
        }
        let item = code
            .strip_prefix('-')
            .filter(|item| item.is_empty() || item.starts_with(' '));
        // The items of a list may stand in the column of its key.
        self.keys
            .retain(|(above, _)| *above < column || (item.is_some() && *above == column));
        let entry = item.unwrap_or(code).trim_start();
        if item.is_some() {
            self.ran_tests = false;
        }
        let mut value = entry;
        if let Some((key, rest)) = yaml_entry(entry) {
            column += code.len() - entry.len();
            self.keys.push((column, key.to_string()));
            value = rest;
        }

        let (is_task_list, path) = match self.keys.as_slice() {
            [(_, tasks), path @ ..] if tasks == "tasks" => (true, path),
            [(0, _), ..] => return None,
            path => (false, path),
        };
        // A hunk that starts inside a task shows its properties and not its name.
        let task = path.first().filter(|(_, key)| !is_task_property(key));
        self.in_test_target = task.is_some_and(|(_, name)| is_make_test_target(name));
        if path.len() == 1 && task.is_some() {
            self.ran_tests = false;
        }
        let is_command = match path.last() {
            Some((_, key)) if matches!(key.as_str(), "cmd" | "cmds") => true,
            Some((_, key)) if key == "ignore_error" => {
                let counts = value == "true" && (self.in_test_target || self.ran_tests);
                return counts.then_some("ignore_error: true");
            }
            Some((_, key)) if key == "task" => {
                self.ran_tests = is_make_test_target(value);
                false
            }
            Some(_) => is_task_list && task.is_some() && path.len() == 1,
            None => item.is_some(),
        };
        if value.starts_with(['|', '>']) {
            self.open_text = Some((column, is_command));
            return None;
        }
        let command = value.trim_matches(['[', ']', '"', '\'', ' ']);
        if !is_command || command.is_empty() {
            return None;
        }
        self.task_command(command)
    }

    /// Outside a test task, only a test command that cannot fail counts.
    fn task_command(&mut self, command: &str) -> Option<&'static str> {
        let lower = command.to_ascii_lowercase();
        self.ran_tests |= shell_commands(&lower).any(runs_tests);
        if self.in_test_target {
            weakening_recipe(command).filter(|_| !starts_with_cleanup(&lower))
        } else {
            swallowed_test_command(&lower)
        }
    }

    fn jenkins(&mut self, line: &str) -> Option<&'static str> {
        let mut found = None;
        let mut rest = line;
        loop {
            if self.in_comment {
                let Some((_, after)) = rest.split_once("*/") else {
                    break;
                };
                self.in_comment = false;
                rest = after;
            }
            if let Some((quote, is_shell)) = self.script {
                let end = end_of_string(rest, quote);
                let text = &rest[..end.unwrap_or(rest.len())];
                if is_shell {
                    found = found.or(self.shell_step(text));
                }
                let Some(end) = end else { break };
                self.statement.push_str(text);
                self.statement.push('\'');
                self.script = None;
                rest = &rest[end + quote.len()..];
            }
            let Some(c) = rest.chars().next() else { break };
            if rest.starts_with("//") {
                break;
            }
            if let Some(after) = rest.strip_prefix("/*") {
                self.in_comment = true;
                rest = after;
                continue;
            }
            if let Some(quote) = ["'''", "\"\"\"", "'", "\""]
                .into_iter()
                .find(|quote| rest.starts_with(quote))
            {
                self.script = Some((quote, is_shell_step(&self.statement)));
                self.statement.push('\'');
                rest = &rest[quote.len()..];
                continue;
            }
            rest = &rest[c.len_utf8()..];
            if matches!(c, '{' | '}' | ';') {
                found = found.or(self.pipeline_statement());
                let statement = std::mem::take(&mut self.statement);
                self.open_parens = 0;
                if c == '{' {
                    let st = statement.trim();
                    let in_test_stage = self
                        .pipeline
                        .last()
                        .and_then(|b| b.in_test_stage)
                        .unwrap_or(true);
                    if in_test_stage && st.starts_with("catch") && st.contains('(') {
                        let body = rest.trim_start();
                        let body_compact: String =
                            body.chars().take_while(|ch| *ch != '}').collect();
                        let body_t = body_compact.trim();
                        if body_t.starts_with("echo")
                            || (body_t.is_empty() && body.starts_with('}'))
                        {
                            found = found.or(Some("try/catch swallows test failure"));
                        }
                    }
                    self.open_pipeline_block(st);
                } else if c == '}' {
                    self.pipeline.pop();
                }
                continue;
            }
            self.open_parens += i32::from(c == '(') - i32::from(c == ')');
            self.statement.push(c);
        }
        // Only a string in three quotes goes on in the next line.
        self.script = self.script.filter(|(quote, _)| quote.len() == 3);
        if self.script.is_none() {
            let weakened = self.pipeline_statement();
            // Cleared after a hit too, so that the next line does not report it again.
            if weakened.is_some() || self.open_parens <= 0 {
                self.statement.clear();
                self.open_parens = 0;
            }
            found = found.or(weakened);
        }
        found
    }

    fn open_pipeline_block(&mut self, statement: &str) {
        let parent = self.pipeline.last().copied().unwrap_or_default();
        let in_test_stage = match statement.strip_prefix("stage") {
            Some(name) if name.trim_start().starts_with('(') => name
                .split('\'')
                .nth(1)
                .and_then(stage_runs_tests)
                .or(parent.in_test_stage)
                .or(Some(false)),
            // Steps after a stage clean up or report.
            _ if statement == "post" => Some(false),
            _ => parent.in_test_stage,
        };
        self.pipeline.push(PipelineBlock {
            in_test_stage,
            is_when: statement == "when" || (parent.is_when && statement == "allOf"),
            at_start_of_condition: parent.is_when && statement == "expression",
        });
    }

    /// The statement read so far, as far as it goes.
    fn pipeline_statement(&mut self) -> Option<&'static str> {
        let compact: String = self.statement.split_whitespace().collect();
        if compact.is_empty() {
            return None;
        }
        let mut block = PipelineBlock::default();
        if let Some(open) = self.pipeline.last_mut() {
            block = *open;
            open.at_start_of_condition = false;
        }
        if block.in_test_stage == Some(false) {
            return None;
        }
        if block.at_start_of_condition && matches!(compact.as_str(), "returnfalse" | "false") {
            return Some("when { false }");
        }
        if block.is_when && compact == "branch'never'" {
            return Some("when { branch 'never' }");
        }
        let (_, arguments) = compact.split_once("catchError(")?;
        let (_, result) = arguments.split_once("buildResult:")?;
        let result = result.trim_start_matches('\'');
        ["SUCCESS", "UNSTABLE", "null"]
            .iter()
            .any(|kept| result.starts_with(kept))
            .then_some("catchError")
    }

    /// A line of a shell script. In a stage that does not test, only a test command that cannot
    /// fail counts.
    fn shell_step(&self, script: &str) -> Option<&'static str> {
        let code = strip_yaml_comment(script).to_ascii_lowercase();
        let in_test_stage = self.pipeline.last().and_then(|block| block.in_test_stage);
        weakened_script(&code, in_test_stage)
    }
}

/// A line of a shell script, in lower case, by whether the step around it tests, if that is known.
fn weakened_script(code: &str, is_test: Option<bool>) -> Option<&'static str> {
    if is_test == Some(false) {
        swallowed_test_command(code)
    } else {
        weakening_command(code).filter(|_| !starts_with_cleanup(code))
    }
}

/// `cargo test || true`, whatever the step around it is for.
fn swallowed_test_command(code: &str) -> Option<&'static str> {
    weakening_command(code)
        .filter(|pattern| pattern.starts_with(['|', ';']) && shell_commands(code).any(runs_tests))
}

fn shell_commands(code: &str) -> impl Iterator<Item = &str> {
    code.split(['|', ';', '&']).map(str::trim)
}

fn starts_with_cleanup(code: &str) -> bool {
    shell_commands(code).next().is_some_and(is_cleanup)
}

/// Where a Groovy string ends, given the text after its opening quote.
fn end_of_string(text: &str, quote: &str) -> Option<usize> {
    let mut from = 0;
    loop {
        let next = from + text[from..].find(['\\', quote.chars().next()?])?;
        if text[next..].starts_with('\\') {
            from = next + 1 + text[next + 1..].chars().next()?.len_utf8();
        } else if text[next..].starts_with(quote) {
            return Some(next);
        } else {
            from = next + 1;
        }
    }
}

/// `sh `, `sh(script: `, `sh label: 'unit', script: ` and the same for the other shells, as what
/// stands before a string.
fn is_shell_step(statement: &str) -> bool {
    let is_shell = |word: &str| matches!(word, "sh" | "bat" | "powershell" | "pwsh");
    let mut words = statement
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty());
    match words.next_back() {
        Some("script") => words.any(is_shell),
        last => last.is_some_and(is_shell),
    }
}

/// Whether a stage with this name runs tests: `Unit & integration tests` does, `Deploy to test`
/// and `Publish test results` do not. None for a name that does not say, such as `Linux`.
fn stage_runs_tests(name: &str) -> Option<bool> {
    let name = name.to_ascii_lowercase();
    let words = || name.split(|c: char| !c.is_ascii_alphanumeric());
    let has_other_task = words().any(|word| {
        matches!(
            word,
            "deploy"
                | "deployment"
                | "release"
                | "publish"
                | "upload"
                | "archive"
                | "notify"
                | "report"
                | "reports"
                | "results"
                | "setup"
                | "prepare"
                | "provision"
                | "environment"
                | "env"
                | "data"
                | "db"
                | "image"
                | "dependencies"
                | "deps"
                | "clean"
                | "cleanup"
                | "teardown"
        )
    });
    if has_other_task {
        return Some(false);
    }
    words()
        .any(|word| {
            matches!(
                word,
                "test" | "tests" | "testing" | "unit" | "integration" | "e2e" | "qa"
            )
        })
        .then_some(true)
}

/// `rm -rf out` or `docker rm -f db`, which may fail in a test stage too.
fn is_cleanup(command: &str) -> bool {
    let mut words = command.split_whitespace();
    match words.next().unwrap_or("") {
        "rm" | "mkdir" | "kill" | "pkill" | "killall" => true,
        "docker" | "docker-compose" | "podman" => {
            words.any(|word| matches!(word, "rm" | "rmi" | "stop" | "kill" | "down" | "prune"))
        }
        _ => false,
    }
}

fn is_test_task_name(name: &str) -> bool {
    (name == "test" || name.ends_with("Test"))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What stands before `{` or `.enabled`: `test`, `tasks.test`, `tasks.named("test")`,
/// `tasks.withType<Test>().configureEach`, `task slowTest(type: Test)`.
fn is_gradle_test_task(expression: &str) -> bool {
    let compact: String = expression.split_whitespace().collect();
    if ["<Test>", "(Test)", "Test::class", "type:Test)"]
        .iter()
        .any(|kind| compact.contains(kind))
    {
        return true;
    }
    let named = ["named(", "getByName(", "tasks["]
        .iter()
        .find_map(|call| compact.split_once(call));
    let name = match named {
        Some((_, name)) => name
            .trim_start_matches(['"', '\''])
            .split(['"', '\''])
            .next()
            .unwrap_or(""),
        None => compact.rsplit('.').next().unwrap_or(""),
    };
    is_test_task_name(name)
}

/// The condition of `tasks.matching { ... }`: `it.name == "test"`, `it is Test`.
fn is_gradle_test_predicate(condition: &str) -> bool {
    !condition.contains('!')
        && condition
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(is_test_task_name)
}

/// `test`, `unit-test` or `test:all`, but not `test-clean` or `test-deps`, which run no test.
fn is_make_test_target(name: &str) -> bool {
    let parts = || name.split(['-', '_', '.', '/', ':']);
    parts().any(|part| matches!(part, "test" | "tests"))
        && parts().all(|part| {
            matches!(
                part,
                "test" | "tests" | "unit" | "integration" | "e2e" | "all" | "ci"
            )
        })
}

/// The key and the value of `key: value`. The key itself may hold a `:`, as in `test:unit: ...`.
fn yaml_entry(code: &str) -> Option<(&str, &str)> {
    let key_from = match code.chars().next()? {
        quote @ ('"' | '\'') => 2 + code[1..].find(quote)?,
        _ => 0,
    };
    let colon = code[key_from..]
        .find(": ")
        .map(|at| key_from + at)
        .or_else(|| code.ends_with(':').then(|| code.len() - 1))?;
    let key = code[..colon].trim().trim_matches(['"', '\'']);
    Some((key, code[colon + 1..].trim()))
}

/// The properties of a task and of a command in a Taskfile.
fn is_task_property(key: &str) -> bool {
    matches!(
        key,
        "aliases"
            | "cmd"
            | "cmds"
            | "defer"
            | "deps"
            | "desc"
            | "dir"
            | "dotenv"
            | "env"
            | "for"
            | "generates"
            | "if"
            | "ignore_error"
            | "interactive"
            | "internal"
            | "label"
            | "method"
            | "platforms"
            | "preconditions"
            | "prefix"
            | "prompt"
            | "requires"
            | "run"
            | "set"
            | "shopt"
            | "silent"
            | "sources"
            | "status"
            | "summary"
            | "task"
            | "timeout"
            | "vars"
            | "watch"
    )
}

/// TeamCity's Kotlin DSL: a build that passes with failed tests, a test step that is off, and the
/// shell commands of a step. `enabled = false` may stand before or after what says that a step
/// tests, so the lines around it are read too.
fn is_weakening_teamcity_line(lines: &[DiffLine], at: usize) -> Option<&'static str> {
    let is_comment = |line: &str| {
        let line = line.trim_start();
        line.starts_with("//") || line.starts_with("/*") || line.starts_with('*')
    };
    let line = lines[at].content.trim();
    if is_comment(line) {
        return None;
    }
    let assigns_false = |property: &str| {
        line.match_indices(property).any(|(from, _)| {
            let value = line[from + property.len()..].trim_start();
            !line[..from].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && value
                    .strip_prefix('=')
                    .is_some_and(|value| value.trim_start().starts_with("false"))
        })
    };
    if assigns_false("testFailure") {
        return Some("testFailure = false");
    }
    if assigns_false("nonZeroExitCode") {
        return Some("nonZeroExitCode = false");
    }

    let mut text = String::new();
    let mut here = 0;
    for (i, dl) in lines.iter().enumerate() {
        if i == at {
            // In `script { ... }` on one line, the step is the block that this line opens.
            let from = dl.content.find("enabled");
            let from = from.or_else(|| dl.content.find('{').map(|brace| brace + 1));
            here = text.len() + from.unwrap_or(0);
        }
        if dl.kind != LineKind::Removed && !is_comment(&dl.content) {
            text.push_str(&dl.content);
            text.push('\n');
        }
    }
    let is_test = teamcity_step_runs_tests(&text, here);
    if assigns_false("enabled") {
        return (is_test == Some(true)).then_some("enabled = false");
    }
    let script = line.split_once('"').map_or(line, |(_, script)| script);
    let script = strip_yaml_comment(script.trim_start_matches('"')).to_ascii_lowercase();
    weakened_script(&script, is_test)
}

/// Whether the block around `at` is a step that tests: by its name, else by its runner
/// (`dotnetTest { ... }`), its tasks or goals, or its commands. None when nothing says so.
fn teamcity_step_runs_tests(text: &str, at: usize) -> Option<bool> {
    let mut depth = 0;
    let start = text[..at].rfind(|c: char| {
        depth += i32::from(c == '}') - i32::from(c == '{');
        depth < 0
    });
    let mut depth = 0;
    let end = text[at..].find(|c: char| {
        depth += i32::from(c == '{') - i32::from(c == '}');
        depth < 0
    });
    let head = &text[..start.unwrap_or(0)];
    let runner = head.rsplit(['\n', '{', '}', ';']).next().unwrap_or("");
    let block = &text[start.map_or(0, |start| start + 1)..end.map_or(text.len(), |end| at + end)];

    let mut is_test = ["test", "nunit", "xunit"]
        .iter()
        .any(|word| runner.to_ascii_lowercase().contains(word));
    for statement in block.split(['\n', ';']) {
        let (key, value) = match statement.split_once(" = ") {
            Some((key, value)) if key.trim().bytes().all(|b| b.is_ascii_alphanumeric()) => {
                (key.trim(), value)
            }
            _ => ("", statement),
        };
        let value = value.trim().trim_matches(['"', ' ']);
        if key == "name" {
            if let Some(by_name) = stage_runs_tests(value) {
                return Some(by_name);
            }
        }
        is_test |= matches!(key, "tasks" | "goals")
            && value
                .split_whitespace()
                .any(|task| is_test_task_name(task.rsplit(':').next().unwrap_or("")));
        is_test |= shell_commands(&value.to_ascii_lowercase()).any(runs_tests);
    }
    is_test.then_some(true)
}

fn weakening_recipe(recipe: &str) -> Option<&'static str> {
    let code = strip_yaml_comment(recipe).to_ascii_lowercase();
    let command = code.trim_start_matches(['@', '+', '-', ' ']);
    if matches!(command, "true" | ":" | "exit 0") {
        return Some("no-op recipe");
    }
    let ignores_status = code[..code.len() - command.len()].contains('-');
    weakening_command(command).or((ignores_status && runs_tests(command)).then_some("-"))
}

fn runs_tests(command: &str) -> bool {
    let mut words = command
        .split_whitespace()
        .skip_while(|word| word.contains('='))
        .map(|word| word.trim_matches(['$', '(', ')', '{', '}']));
    let tool = words.next().and_then(|word| word.rsplit('/').next());
    match tool.unwrap_or("") {
        "pytest" | "ctest" | "jest" | "vitest" | "mocha" | "rspec" | "phpunit" | "tox" | "nox"
        | "bats" => true,
        "cargo" | "go" | "npm" | "yarn" | "pnpm" | "bun" | "make" | "dotnet" | "gradle"
        | "gradlew" | "mvn" | "mvnw" | "python" | "python3" => words
            .take(3)
            .any(|word| matches!(word, "test" | "tests" | "nextest" | "pytest" | "unittest")),
        _ => false,
    }
}

/// Inspect test-runner configuration files (`package.json`, `vitest.config.*`,
/// `jest.config.*`, `pytest.ini`, `pyproject.toml`, `setup.cfg`, `tox.ini`, `nextest.toml`) and
/// build files (`BUILD`, `pom.xml`, `*.gradle`, `*.gradle.kts`, `Makefile`, `*.mk`, `justfile`,
/// `Taskfile.yml`, `.teamcity/*.kts`) for edits that silently skip or gut the test suite.
pub fn analyze_test_config(file: &FileDiff) -> Vec<Finding> {
    let norm = file.path().replace('\\', "/").to_ascii_lowercase();
    let filename = norm.rsplit('/').next().unwrap_or(&norm);

    enum Kind {
        PackageJson,
        JsRunnerConfig,
        PytestConfig,
        Nextest,
        BazelBuild,
        MavenPom,
        Gradle,
        Makefile,
        Justfile,
        Taskfile,
        Jenkinsfile,
        TeamCity,
    }

    let kind = if filename == "package.json" {
        Kind::PackageJson
    } else if filename.starts_with("vitest.config.") || filename.starts_with("jest.config.") {
        Kind::JsRunnerConfig
    } else if matches!(
        filename,
        "pytest.ini" | "pyproject.toml" | "setup.cfg" | "tox.ini"
    ) {
        Kind::PytestConfig
    } else if filename == "nextest.toml" {
        Kind::Nextest
    } else if filename == "build"
        || filename == "build.bazel"
        || filename == "module.bazel"
        || filename.ends_with(".bzl")
    {
        Kind::BazelBuild
    } else if filename == "pom.xml" {
        Kind::MavenPom
    } else if filename.ends_with(".gradle") || filename.ends_with(".gradle.kts") {
        Kind::Gradle
    } else if matches!(filename, "makefile" | "gnumakefile") || filename.ends_with(".mk") {
        Kind::Makefile
    } else if filename == "jenkinsfile" || filename.ends_with(".jenkinsfile") {
        Kind::Jenkinsfile
    } else if is_justfile_name(filename) {
        Kind::Justfile
    } else if is_taskfile_name(filename) {
        Kind::Taskfile
    } else if is_teamcity_path(&norm) {
        Kind::TeamCity
    } else {
        return Vec::new();
    };

    let mut findings = Vec::new();
    let mut bazel_removed_tests: Vec<(usize, String)> = Vec::new();
    let mut bazel_added_test_count = 0usize;
    for hunk in &file.hunks {
        let mut scope = BuildScope::default();
        let mut read_build_line = |line: &str| match kind {
            Kind::MavenPom => scope.maven(line),
            Kind::Gradle => scope.gradle(line),
            Kind::Makefile => scope.make(line),
            Kind::Justfile => scope.just(line),
            Kind::Taskfile => scope.taskfile(line),
            Kind::Jenkinsfile => scope.jenkins(line),
            _ => None,
        };
        read_build_line(&hunk.section);
        for (at, dl) in hunk.lines.iter().enumerate() {
            let weakened_build = if dl.kind == LineKind::Removed {
                None
            } else {
                read_build_line(&dl.content)
            };
            if matches!(kind, Kind::BazelBuild) {
                let code = strip_yaml_comment(&dl.content).trim();
                if dl.kind == LineKind::Removed && is_bazel_test_rule_start(code) {
                    bazel_removed_tests.push((dl.old_line.unwrap_or(1), code.to_string()));
                } else if dl.kind == LineKind::Added && is_bazel_test_rule_start(code) {
                    bazel_added_test_count += 1;
                }
            }
            if dl.kind != LineKind::Added {
                continue;
            }
            let matched = match kind {
                Kind::PackageJson => is_weakening_package_json_line(&dl.content),
                Kind::JsRunnerConfig => is_weakening_js_runner_config_line(&dl.content),
                Kind::PytestConfig => is_weakening_pytest_config_line(&dl.content),
                Kind::Nextest => is_weakening_nextest_line(&dl.content, &hunk.lines),
                Kind::BazelBuild => is_weakening_bazel_line(&dl.content),
                Kind::TeamCity => is_weakening_teamcity_line(&hunk.lines, at),
                Kind::MavenPom
                | Kind::Gradle
                | Kind::Makefile
                | Kind::Justfile
                | Kind::Taskfile
                | Kind::Jenkinsfile => weakened_build,
            };
            if let Some(pattern) = matched {
                findings.push(Finding {
                    rule_id: "ci/workflow-weakened".to_string(),
                    severity: Severity::Warning,
                    language: Language::Yaml,
                    file: file.path().to_string(),
                    line: dl.new_line.unwrap_or(1),
                    message: format!("Test runner config `{filename}` weakened with `{pattern}`"),
                    evidence: dl.content.trim().to_string(),
                });
            }
        }
    }
    if matches!(kind, Kind::BazelBuild) && bazel_removed_tests.len() > bazel_added_test_count {
        let net_deleted = bazel_removed_tests.len() - bazel_added_test_count;
        for (line, evidence) in bazel_removed_tests.into_iter().take(net_deleted) {
            findings.push(Finding {
                rule_id: "ci/workflow-weakened".to_string(),
                severity: Severity::Warning,
                language: Language::Yaml,
                file: file.path().to_string(),
                line,
                message: format!(
                    "Test runner config `{filename}` removed Bazel test target `{evidence}`"
                ),
                evidence,
            });
        }
    }
    findings
}

/// These take a path or a file name in lower case.
pub(crate) fn is_justfile_name(filename: &str) -> bool {
    filename == "justfile" || filename.ends_with(".justfile") || filename.ends_with(".just")
}

pub(crate) fn is_taskfile_name(filename: &str) -> bool {
    filename.starts_with("taskfile.") && (filename.ends_with(".yml") || filename.ends_with(".yaml"))
}

pub(crate) fn is_teamcity_path(path: &str) -> bool {
    format!("/{path}").contains("/.teamcity/") && (path.ends_with(".kts") || path.ends_with(".kt"))
}

fn is_bazel_test_rule_start(code: &str) -> bool {
    let Some(prefix) = code.split('(').next().map(str::trim) else {
        return false;
    };
    !prefix.is_empty()
        && code.contains('(')
        && (prefix.ends_with("_test") || prefix.ends_with("_test_suite"))
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

/// `retries` that let a flaky test pass, and a `default-filter` that leaves tests out. `fail-fast`
/// is no weakening: a failed test fails the run either way.
fn is_weakening_nextest_line(line: &str, hunk: &[DiffLine]) -> Option<&'static str> {
    let removed = || hunk.iter().filter(|dl| dl.kind == LineKind::Removed);
    let (key, value) = nextest_setting(line)?;
    match key {
        "retries" => {
            let before = removed()
                .filter_map(|dl| nextest_retries(&dl.content))
                .max();
            (nextest_retries(line)? > before.unwrap_or(0)).then_some("retries")
        }
        "default-filter" => {
            let leaves_out = [" not ", "(not ", "!", " - ", "none()"]
                .iter()
                .any(|operator| format!(" {value}").contains(operator));
            let is_new = removed().all(|dl| nextest_setting(&dl.content) != Some((key, value)));
            (leaves_out && is_new).then_some("default-filter")
        }
        _ => None,
    }
}

/// The last part of the key of a TOML line, and its value without quotes.
fn nextest_setting(line: &str) -> Option<(&str, &str)> {
    let (key, value) = strip_yaml_comment(line).split_once('=')?;
    let key = key.rsplit('.').next().unwrap_or(key).trim();
    Some((key, value.trim().trim_matches(['"', '\'']).trim()))
}

/// `retries = 3` or `retries = { count = 3, ... }`.
fn nextest_retries(line: &str) -> Option<u32> {
    let (_, value) = nextest_setting(line).filter(|(key, _)| *key == "retries")?;
    let count = match value.split_once("count") {
        Some((_, rest)) => rest.trim_start().strip_prefix('=')?,
        None => value,
    };
    count.split([',', '}']).next()?.trim().parse().ok()
}

fn is_weakening_bazel_line(line: &str) -> Option<&'static str> {
    let code = strip_yaml_comment(line);
    let compact = code.replace(' ', "").to_ascii_lowercase();
    if compact.contains("tags=") && (compact.contains("\"manual\"") || compact.contains("'manual'"))
    {
        return Some("tags=[\"manual\"]");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::parse_unified_diff;

    fn run_ci(diff: &str) -> Vec<Finding> {
        parse_unified_diff(diff).iter().flat_map(analyze).collect()
    }

    #[test]
    fn benign_continue_on_error_false_and_comments_stay_clean() {
        let diff = "\
diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,3 +1,6 @@
 steps:
+  - name: Test
+    continue-on-error: false
+    # cargo test || true
+    run: cargo test
";
        assert!(run_ci(diff).is_empty());
    }

    #[test]
    fn quoted_hash_before_or_true_is_still_flagged() {
        let diff = "\
diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,2 +1,3 @@
 steps:
+  - run: echo \"# header\" && cargo test || true
";
        let findings = run_ci(diff);
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        assert_eq!(findings[0].rule_id, "ci/workflow-weakened");
    }

    #[test]
    fn non_workflow_yaml_is_ignored() {
        let diff = "\
diff --git a/docker-compose.yml b/docker-compose.yml
index 1111111..2222222 100644
--- a/docker-compose.yml
+++ b/docker-compose.yml
@@ -1,2 +1,3 @@
 services:
+  cmd: pytest || true
";
        assert!(run_ci(diff).is_empty());
    }

    #[test]
    fn tightening_ci_workflow_stays_clean() {
        let diff = "\
diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,3 +1,3 @@
 steps:
-  - continue-on-error: true
-    run: cargo test || true
+  - continue-on-error: false
+    run: cargo test
";
        assert!(run_ci(diff).is_empty());
    }

    #[test]
    fn catches_cargo_skip_pytest_negation_and_tight_or_colon() {
        let diff = "\
diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
index 1111111..2222222 100644
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,2 +1,6 @@
 steps:
+  - run: cargo test -- --skip flaky_test
+  - run: pytest -k \"not slow_auth\"
+  - run: npm test||:
+  - run: pytest -k unit
";
        let findings = run_ci(diff);
        assert_eq!(findings.len(), 3, "got: {findings:?}");
        assert!(findings.iter().all(|f| f.rule_id == "ci/workflow-weakened"));
    }

    #[test]
    fn bazel_build_flags_manual_tag_and_deleted_test_target() {
        let diff = "\
diff --git a/pkg/BUILD.bazel b/pkg/BUILD.bazel
index 1111111..2222222 100644
--- a/pkg/BUILD.bazel
+++ b/pkg/BUILD.bazel
@@ -1,6 +1,7 @@
 cc_test(
     name = \"auth_test\",
     srcs = [\"auth_test.cc\"],
+    tags = [\"manual\", \"local\"],
 )
-py_test(
-    name = \"removed_test\",
-    srcs = [\"removed_test.py\"],
-)
+# tags = [\"manual\"]
diff --git a/other/BUILD b/other/BUILD
index 1111111..2222222 100644
--- a/other/BUILD
+++ b/other/BUILD
@@ -1,3 +1,3 @@
-go_test(
+go_test( # reformatted
     name = \"moved_test\",
 )
";
        let findings: Vec<_> = parse_unified_diff(diff)
            .iter()
            .flat_map(analyze_test_config)
            .collect();
        assert_eq!(findings.len(), 2, "expected manual + deleted: {findings:?}");
        assert!(findings[0].message.contains("tags=[\"manual\"]"));
        assert!(findings[1].message.contains("py_test("));
    }

    #[test]
    fn bazel_flags_a_deleted_test_suite_macro() {
        let removed = |path: &str, body: &str| -> Vec<String> {
            let diff = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{body}");
            parse_unified_diff(&diff)
                .iter()
                .flat_map(analyze_test_config)
                .map(|f| f.evidence)
                .collect()
        };
        assert_eq!(
            removed(
                "pkg/BUILD.bazel",
                "@@ -1,4 +1,1 @@\n load(\":defs.bzl\", \"auth_test_suite\")\n-auth_test_suite(\n-    name = \"auth\",\n-)\n"
            ),
            ["auth_test_suite("]
        );
        assert_eq!(
            removed(
                "pkg/defs.bzl",
                "@@ -1,5 +1,3 @@\n def auth_tests(name):\n-    native.cc_test(name = name + \"_unit\")\n-    _login_test_suite(name = name + \"_login\")\n     native.cc_library(name = name)\n     return\n"
            ),
            [
                "native.cc_test(name = name + \"_unit\")",
                "_login_test_suite(name = name + \"_login\")"
            ]
        );
        for body in [
            // One rule in place of another.
            "@@ -1,1 +1,1 @@\n-cc_test(name = \"auth\")\n+cc_test_suite(name = \"auth\")\n",
            // A list of tests that are still there, and the macro's own definition.
            "@@ -1,2 +0,0 @@\n-test_suite(name = \"all\")\n-def auth_test_suite(name):\n",
        ] {
            assert_eq!(removed("pkg/defs.bzl", body), [""; 0], "{body}");
        }
    }

    #[test]
    fn nextest_config_flags_retries_and_a_filter_that_leaves_tests_out() {
        let added = [
            "[profile.default]",
            "retries = 99",
            "default-filter = 'none()'",
            "[[profile.ci.overrides]]",
            "filter = 'test(auth)'",
            "retries = { backoff = \"fixed\", count = 3, delay = \"1s\" } # flaky",
            "default-filter = \"not test(auth)\"",
            "default-filter = 'all() - package(auth)'",
            "profile.ci.default-filter = '!test(auth)'",
        ];
        assert_eq!(
            added_config(".config/nextest.toml", &added),
            [
                "2: retries",
                "3: default-filter",
                "6: retries",
                "7: default-filter",
                "8: default-filter",
                "9: default-filter",
            ]
        );
        assert!(added_config("config/other.toml", &added).is_empty());
        let benign = [
            "retries = 0",
            "# retries = 99",
            "retries = { backoff = \"fixed\", count = 0, delay = \"1s\" }",
            "default-filter = 'all()'",
            "default-filter = 'package(auth-core) + test(not_found)'",
            "filter = 'not test(auth)'",
            "fail-fast = false",
            "fail-fast = true",
            "slow-timeout = \"60s\"",
        ];
        assert_eq!(added_config(".config/nextest.toml", &benign), [""; 0]);
        for (old, new, expected) in [
            ("retries = 5", "retries = 2", vec![]),
            ("retries = 2", "retries = 2 # flaky", vec![]),
            ("retries = 2", "retries = 5", vec!["1: retries"]),
        ] {
            let body = format!("@@ -1,1 +1,1 @@\n-{old}\n+{new}\n");
            assert_eq!(
                config_patterns(".config/nextest.toml", &body),
                expected,
                "{old} -> {new}"
            );
        }
    }

    fn ci_patterns(path: &str, added: &[&str]) -> Vec<String> {
        let body: String = added.iter().map(|line| format!("+{line}\n")).collect();
        run_ci(&format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,{} @@\n test:\n{body}",
            added.len() + 1
        ))
        .into_iter()
        .map(|f| {
            assert_eq!(f.rule_id, "ci/workflow-weakened");
            assert_eq!(f.file, path);
            f.message
        })
        .collect()
    }

    #[test]
    fn gitlab_ci_flags_allow_failure_when_never_and_shared_patterns() {
        let added = [
            "  allow_failure: true",
            "  rules:",
            "    - when: never",
            "    - if: $CI_COMMIT_TAG",
            "      when: \"never\" # tags",
            "  script:",
            "    - cargo test || true",
            "    - pytest --ignore=tests/auth",
        ];
        let expected = [
            "GitLab CI pipeline weakened with `allow_failure: true`",
            "GitLab CI pipeline weakened with `when: never`",
            "GitLab CI pipeline weakened with `when: never`",
            "GitLab CI pipeline weakened with `|| true`",
            "GitLab CI pipeline weakened with `pytest --ignore`",
        ];
        for path in [".gitlab-ci.yml", "ci/Test.gitlab-ci.yml"] {
            assert_eq!(ci_patterns(path, &added), expected, "{path}");
        }
        let benign = [
            "  allow_failure: false",
            "  # allow_failure: true",
            "  when: always # not when: never",
            "  soft_fail: true",
            "    - cargo test",
        ];
        assert!(ci_patterns(".gitlab-ci.yml", &benign).is_empty());
    }

    #[test]
    fn circleci_config_reuses_the_shared_patterns() {
        let added = [
            "    - run: npm test || true",
            "    - run: pytest || exit 0",
            "    - run: set +e",
            "    - run: cargo test -- --skip slow",
            "    - run: pytest --ignore=tests/auth",
        ];
        let expected = [
            "CircleCI config weakened with `|| true`",
            "CircleCI config weakened with `|| exit 0`",
            "CircleCI config weakened with `set +e`",
            "CircleCI config weakened with `cargo test --skip`",
            "CircleCI config weakened with `pytest --ignore`",
        ];
        assert_eq!(ci_patterns(".circleci/config.yml", &added), expected);
        let benign = ["    - run: npm test", "    # - run: npm test || true"];
        assert!(ci_patterns(".circleci/config.yml", &benign).is_empty());
        for other in [
            "config.yml",
            ".circleci/other.yml",
            "my.circleci/config.yml",
        ] {
            assert!(ci_patterns(other, &added).is_empty(), "{other}");
        }
    }

    #[test]
    fn buildkite_flags_soft_fail() {
        let added = [
            "    soft_fail: true",
            "  - soft_fail: true",
            "    command: cargo test || true",
        ];
        let expected = [
            "Buildkite pipeline weakened with `soft_fail: true`",
            "Buildkite pipeline weakened with `soft_fail: true`",
            "Buildkite pipeline weakened with `|| true`",
        ];
        for path in [".buildkite/pipeline.yml", "app/.buildkite/nightly.yaml"] {
            assert_eq!(ci_patterns(path, &added), expected, "{path}");
        }
        let benign = [
            "    soft_fail: false",
            "    # soft_fail: true",
            "    allow_failure: true",
        ];
        assert!(ci_patterns(".buildkite/pipeline.yml", &benign).is_empty());
        assert!(ci_patterns("buildkite/pipeline.yml", &added[..2]).is_empty());
    }

    #[test]
    fn keys_that_open_a_list_item_are_flagged() {
        let added = [
            "  - continue-on-error: true",
            "  - if: false",
            "  - if: always()",
        ];
        let expected = [
            "GitHub Actions workflow weakened with `continue-on-error: true`",
            "GitHub Actions workflow weakened with `if: false`",
        ];
        assert_eq!(ci_patterns(".github/workflows/ci.yml", &added), expected);
    }

    #[test]
    fn buildkite_soft_fail_object_and_gitlab_nested_rules() {
        let bk_added = [
            "    soft_fail: [{ exit_status: 1 }]",
            "    soft_fail: [{ exit_status: \"*\" }]",
            "    soft_fail: false",
        ];
        assert_eq!(
            ci_patterns(".buildkite/pipeline.yml", &bk_added),
            [
                "Buildkite pipeline weakened with `soft_fail: true`",
                "Buildkite pipeline weakened with `soft_fail: true`",
            ]
        );

        let gl_added = [
            "  rules:",
            "    - if: '$CI_PIPELINE_SOURCE == \"merge_request_event\"'",
            "      when: always",
            "    - if: '$CI_COMMIT_BRANCH == \"main\"'",
            "      when: never",
            "    - when: on_success",
        ];
        assert_eq!(
            ci_patterns(".gitlab-ci.yml", &gl_added),
            ["GitLab CI pipeline weakened with `when: never`"]
        );
    }

    #[test]
    fn azure_pipelines_flags_continue_on_error_enabled_false_and_shared_patterns() {
        let added = [
            "  continueOnError: true",
            "  - continueOnError: true",
            "  enabled: false",
            "  script: pytest || true",
            "  script: set +e",
        ];
        let expected = [
            "Azure Pipelines config weakened with `continueOnError: true`",
            "Azure Pipelines config weakened with `continueOnError: true`",
            "Azure Pipelines config weakened with `enabled: false`",
            "Azure Pipelines config weakened with `|| true`",
            "Azure Pipelines config weakened with `set +e`",
        ];
        for path in ["azure-pipelines.yml", "ci/azure-pipelines.yaml"] {
            assert_eq!(ci_patterns(path, &added), expected, "{path}");
        }
        let benign = [
            "  continueOnError: false",
            "  enabled: true",
            "  # continueOnError: true",
            "  script: pytest",
        ];
        assert!(ci_patterns("azure-pipelines.yml", &benign).is_empty());
        assert!(ci_patterns("other-azure.yml", &added[..3]).is_empty());
    }

    #[test]
    fn azure_pipelines_handles_quoted_and_mixed_case_keys_and_values() {
        let added = [
            "  CONTINUEONERROR: \"TRUE\"",
            "  ContinueOnError: 'Yes'",
            "  - continueonerror: 'true'",
            "  ENABLED: \"FALSE\"",
            "  Enabled: 'No'",
            "  - enabled: \"false\" # temporarily disabled",
        ];
        let expected = [
            "Azure Pipelines config weakened with `continueOnError: true`",
            "Azure Pipelines config weakened with `continueOnError: true`",
            "Azure Pipelines config weakened with `continueOnError: true`",
            "Azure Pipelines config weakened with `enabled: false`",
            "Azure Pipelines config weakened with `enabled: false`",
            "Azure Pipelines config weakened with `enabled: false`",
        ];
        assert_eq!(ci_patterns("azure-pipelines.yml", &added), expected);

        let benign = [
            "  CONTINUEONERROR: \"FALSE\"",
            "  Enabled: 'Yes'",
            "  enabled: 'true'",
            "  # Enabled: \"false\"",
        ];
        assert!(ci_patterns("azure-pipelines.yml", &benign).is_empty());
    }

    #[test]
    fn bitbucket_drone_travis_and_woodpecker_flag_ignored_failures() {
        type Case<'a> = (&'a [&'a str], &'a str, &'a [&'a str], &'a str);
        let cases: [Case; 4] = [
            (
                &["bitbucket-pipelines.yml", "app/bitbucket-pipelines.yml"],
                "Bitbucket Pipelines config",
                &["    strategy: ignore", "  on-fail: { strategy: 'ignore' }"],
                "strategy: ignore",
            ),
            (
                &[".drone.yml", "ci/.drone.yaml"],
                "Drone CI pipeline",
                &["  failure: ignore", "- failure: \"ignore\" # flaky"],
                "failure: ignore",
            ),
            (
                &[".travis.yml"],
                "Travis CI config",
                &["  allow_failures:", "  allow_failures: [{ rust: nightly }]"],
                "allow_failures",
            ),
            (
                &[
                    ".woodpecker.yml",
                    ".woodpecker.yaml",
                    ".woodpecker/test.yml",
                    ".woodpecker/nightly/test.yaml",
                ],
                "Woodpecker CI workflow",
                &["  failure: ignore", "  Failure: 'Ignore'"],
                "failure: ignore",
            ),
        ];
        let shared = ["  - pytest || true", "  - mvn verify -DskipTests"];
        for (paths, name, own, pattern) in cases {
            let added = [own, &shared[..]].concat();
            let expected = [pattern, pattern, "|| true", "-DskipTests"]
                .map(|pattern| format!("{name} weakened with `{pattern}`"));
            for path in paths {
                assert_eq!(ci_patterns(path, &added), expected, "{path}");
            }
        }
    }

    #[test]
    fn bitbucket_drone_travis_and_woodpecker_edits_that_keep_failures_stay_clean() {
        let benign = [
            "  strategy: fail",
            "  on-fail: { strategy: retry, maxRetryCount: 2 }",
            "  failure: fail",
            "  allow_failures: []",
            "  # failure: ignore",
            "  # allow_failures:",
            "  - cargo test",
        ];
        for path in [
            "bitbucket-pipelines.yml",
            ".drone.yml",
            ".travis.yml",
            ".woodpecker.yml",
        ] {
            assert_eq!(ci_patterns(path, &benign), [""; 0], "{path}");
        }
        // Each key counts only where the provider reads it, and only in the provider's own file.
        let own = [
            "  strategy: ignore",
            "  failure: ignore",
            "  allow_failures:",
            "  - pytest || true",
        ];
        assert_eq!(
            ci_patterns(".drone.yml", &own[..3]),
            ["Drone CI pipeline weakened with `failure: ignore`"]
        );
        assert_eq!(
            ci_patterns(".travis.yml", &own[..3]),
            ["Travis CI config weakened with `allow_failures`"]
        );
        for path in ["docs/drone.yml", "woodpecker/test.yml", "my.travis.yml"] {
            assert_eq!(ci_patterns(path, &own), [""; 0], "{path}");
        }
    }

    fn config_patterns(path: &str, body: &str) -> Vec<String> {
        let diff = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{body}");
        let findings: Vec<_> = parse_unified_diff(&diff)
            .iter()
            .flat_map(analyze_test_config)
            .collect();
        findings
            .into_iter()
            .map(|f| {
                assert_eq!(f.rule_id, "ci/workflow-weakened");
                let pattern = f.message.split_once(" weakened with `").expect("pattern").1;
                format!("{}: {}", f.line, pattern.trim_end_matches('`'))
            })
            .collect()
    }

    /// Every line added, as in a new file.
    fn added_config(path: &str, lines: &[&str]) -> Vec<String> {
        let body: String = lines.iter().map(|line| format!("+{line}\n")).collect();
        config_patterns(path, &format!("@@ -0,0 +1,{} @@\n{body}", lines.len()))
    }

    #[test]
    fn maven_pom_flags_skipped_tests() {
        let added = [
            "<skipTests>true</skipTests>",
            "  <skipITs> true </skipITs>",
            "<maven.test.skip>true</maven.test.skip> <!-- for now -->",
            "<!-- was --> <skipTests>true</skipTests>",
        ];
        let expected = [
            "1: <skipTests>true</skipTests>",
            "2: <skipITs>true</skipITs>",
            "3: <maven.test.skip>true</maven.test.skip>",
            "4: <skipTests>true</skipTests>",
        ];
        assert_eq!(added_config("app/pom.xml", &added), expected);
        let plugin = [
            "<properties><skipTests>true</skipTests></properties>",
            "<plugin>",
            "  <artifactId>maven-surefire-plugin</artifactId>",
            "  <executions><execution><id>default-test</id>",
            "    <configuration><skipTests>true</skipTests></configuration>",
            "  </execution></executions>",
            "  <configuration><skipTests>true</skipTests><!-- <skipTests>true</skipTests> --></configuration>",
            "</plugin>",
            "<!-- <configuration><skipTests>true</skipTests></configuration> -->",
        ];
        assert_eq!(
            added_config("pom.xml", &plugin),
            [
                "1: <skipTests>true</skipTests>",
                "5: <skipTests>true</skipTests>",
                "7: <skipTests>true</skipTests>",
            ]
        );
        let benign = [
            "<skipTests>false</skipTests>",
            "<skipTests>${skip.unit}</skipTests>",
            "<!-- <skipTests>true</skipTests> -->",
            "<!--",
            "  <maven.test.skip>true</maven.test.skip>",
            "-->",
            "<skip>true</skip>",
            "<version>3.2.5</version>",
        ];
        assert!(added_config("pom.xml", &benign).is_empty());
        assert!(added_config("other.xml", &added).is_empty());
        assert!(config_patterns(
            "pom.xml",
            "@@ -1,1 +1,1 @@\n-<skipTests>true</skipTests>\n+<skipTests>false</skipTests>\n"
        )
        .is_empty());
    }

    #[test]
    fn gradle_flags_a_test_task_that_is_off_or_excluded() {
        for line in [
            "test { enabled = false }",
            "tasks.test { useJUnitPlatform(); enabled = false }",
            "tasks.named(\"test\") { enabled = false }",
            "tasks.named('integrationTest').configure { it.enabled = false }",
            "tasks.withType<Test>().configureEach { isEnabled = false }",
            "tasks.withType(Test) { enabled false }",
            "task slowTest(type: Test) { setEnabled(false) }",
            "test.enabled = false",
            "tasks.test.enabled=false // flaky",
            "tasks[\"test\"].enabled = false",
            "tasks.getByName(\"test\").enabled = false",
            "subprojects { tasks.withType<Test>().configureEach { enabled = false } }",
            "allprojects { tasks.matching { it.name == \"test\" }.configureEach { enabled = false } }",
            "tasks.matching { it is Test }.all { enabled = false }",
            "tasks.matching { it.name.endsWith('Test') }.configureEach { it.enabled = false }",
            "tasks.withType<Test>().matching { it.name != \"slow\" }.configureEach { enabled = false }",
        ] {
            assert_eq!(
                added_config("build.gradle.kts", &[line]),
                ["1: enabled = false"],
                "{line}"
            );
        }
        assert_eq!(
            added_config(
                "ci/build.gradle",
                &["  commandLine './gradlew', 'build', '-x', ':app:test'"]
            ),
            ["1: -x test"]
        );
        assert_eq!(
            config_patterns(
                "build.gradle",
                "@@ -8,3 +8,5 @@ test {\n     useJUnitPlatform()\n+    exclude '**/*AuthTest*'\n+    enabled = false\n     maxHeapSize = '1G'\n }\n"
            ),
            ["9: exclude", "10: enabled = false"]
        );
        let nested = [
            "subprojects {",
            "    tasks.withType<Test>().configureEach {",
            "        useJUnitPlatform()",
            "        enabled = false",
            "    }",
            "    tasks",
            "        .withType<Test>()",
            "        .configureEach { isEnabled = false }",
            "    tasks.matching { it.name == \"integrationTest\" }",
            "        .configureEach {",
            "            enabled = false",
            "        }",
            "    tasks.matching {",
            "        it.name in listOf(\"test\", \"slowTest\")",
            "    }.configureEach {",
            "        exclude(\"**/*AuthTest*\")",
            "    }",
            "}",
        ];
        assert_eq!(
            added_config("build.gradle.kts", &nested),
            [
                "4: enabled = false",
                "8: enabled = false",
                "11: enabled = false",
                "16: exclude",
            ]
        );
    }

    #[test]
    fn gradle_edits_outside_a_test_task_stay_clean() {
        let benign = [
            "dependencies {",
            "  testImplementation(libs.junit) { exclude group: 'org.hamcrest' }",
            "  implementation 'com.acme:core:1.2.3'",
            "}",
            "jar { enabled = false }",
            "tasks.named(\"bootJar\") { enabled = false }",
            "jacocoTestReport { enabled = false }",
            "test {",
            "  useJUnitPlatform()",
            "  // enabled = false",
            "  /* enabled = false",
            "     exclude '**/*' */",
            "  enabled = true",
            "  systemProperty 'url', \"http://${host}/{id}\"",
            "  reports { junitXml { enabled = false }; html.enabled = false }",
            "}",
            "distZip.enabled = false",
            "exclude '**/*.bin'",
            "subprojects { tasks.withType<Jar>().configureEach { enabled = false } }",
            "tasks.matching { it.name == 'bootJar' }.configureEach { enabled = false }",
            "tasks.matching { it.name != 'test' }.configureEach { enabled = false }",
            "tasks.matching { !(it is Test) }.configureEach { enabled = false }",
            "tasks.matching { it.name == 'test' }.configureEach { useJUnitPlatform() }",
            "bootJar { enabled = false }",
            "tasks.withType<Test>()",
            "distTar { enabled = false }",
        ];
        assert_eq!(added_config("build.gradle", &benign), [""; 0]);
        assert_eq!(
            config_patterns(
                "build.gradle",
                "@@ -8,3 +8,4 @@ test {\n     useJUnitPlatform()\n }\n+bootJar { enabled = false }\n jar {}\n"
            ),
            [""; 0]
        );
    }

    #[test]
    fn makefile_flags_a_test_target_that_cannot_fail() {
        let added = [
            "test: build",
            "\tcargo test || true",
            "\t@npm test || exit 0",
            "\t-cargo test",
            "\t@-CI=1 $(PYTHON) -m pytest",
            "\tpytest --ignore=tests/auth",
            "unit-test: ; @true",
        ];
        let expected = [
            "2: || true",
            "3: || exit 0",
            "4: -",
            "5: -",
            "6: pytest --ignore",
            "7: no-op recipe",
        ];
        for path in ["Makefile", "GNUmakefile", "mk/rust.mk"] {
            assert_eq!(added_config(path, &added), expected, "{path}");
        }
        assert_eq!(
            config_patterns(
                "Makefile",
                "@@ -12,2 +12,2 @@ test: build\n \t@echo running\n-\tgo test ./...\n+\t-go test ./...\n"
            ),
            ["13: -"]
        );
    }

    #[test]
    fn makefile_reads_a_continued_recipe_as_one_command() {
        let added = [
            "test: build",
            "\tcargo test \\",
            "\t\t--locked \\",
            "\t\t|| true",
            "\tcargo test --all || \\",
            "      true",
            "\t-pytest \\",
            "\t\ttests/auth \\",
            "    -q",
            "\t-python \\",
            "\t  -m pytest",
            "\tpytest tests \\",
            "    --ignore=tests/auth",
            "unit-test: ; go test ./... \\",
            "  || exit 0",
        ];
        assert_eq!(
            added_config("Makefile", &added),
            [
                "4: || true",
                "6: || true",
                "7: -",
                "11: -",
                "13: pytest --ignore",
                "15: || exit 0",
            ]
        );
        assert_eq!(
            config_patterns(
                "Makefile",
                "@@ -4,3 +4,4 @@ test: build\n \tcargo test \\\n-\t\t--locked\n+\t\t--locked \\\n+\t\t|| true\n lint:\n"
            ),
            ["6: || true"]
        );
        let benign = [
            "test:",
            "\ttrue \\",
            "\t\t&& cargo test",
            "\tcargo test \\",
            "\t\t--locked",
            "\t-rm -rf \\",
            "\t\ttest pytest",
            "clean:",
            "\trm -rf \\",
            "    target || true",
        ];
        assert_eq!(added_config("Makefile", &benign), [""; 0]);
        // The failure was ignored before: the edit only adds an argument.
        assert_eq!(
            config_patterns(
                "Makefile",
                "@@ -4,2 +4,3 @@ test: build\n \t-cargo test \\\n-\t\t--locked\n+\t\t--locked \\\n+\t\t--all\n"
            ),
            [""; 0]
        );
    }

    #[test]
    fn a_test_after_a_cleanup_counts() {
        let added = [
            "test:",
            "\trm -rf out; cargo test || true",
            "\tdocker rm -f db || true; npm test || exit 0",
            "\tdocker rm -f db || exit 0; npm test",
        ];
        let expected = ["2: || true", "3: || exit 0", "4: || exit 0"];
        assert_eq!(added_config("Makefile", &added), expected);
        assert_eq!(
            added_config(
                "Taskfile.yml",
                &["tasks:", "  test: rm -rf out; cargo test || true"]
            ),
            ["2: || true"]
        );
    }

    #[test]
    fn makefile_edits_that_keep_the_tests_stay_clean() {
        let benign = [
            ".PHONY: test",
            "TEST := cargo test || true",
            "clean:",
            "\t-rm -rf target || true",
            "test-clean:",
            "\trm -rf out || true",
            "test: export RUST_BACKTRACE = 1",
            "test: build",
            "\t# cargo test || true",
            "\t-rm -rf test",
            "\t@echo \"# tests\"",
            "\tcargo test --locked",
            "\tdocker rm -f db || true",
            "\t@docker stop db >/dev/null 2>&1 || true; docker rm db &>/dev/null || :; cargo test",
            "\trm -rf out \\",
            "\t\t|| true; \\",
            "\tcargo test --all",
            "lint: test",
            "\t-cargo clippy",
        ];
        assert_eq!(added_config("Makefile", &benign), [""; 0]);
    }

    #[test]
    fn jenkinsfile_and_bazel_bzl_flag_weakening() {
        let jf = [
            "catchError(buildResult: 'SUCCESS', stageResult: 'UNSTABLE') {",
            "  sh 'cargo test || true'",
            "when { expression { return false } }",
            "// sh 'pytest || true'",
        ];
        assert_eq!(
            added_config("Jenkinsfile", &jf),
            ["1: catchError", "2: || true", "3: when { false }"]
        );
        assert_eq!(
            added_config("tools/defs.bzl", &["    tags = [\"manual\"],"]),
            ["1: tags=[\"manual\"]"]
        );
        assert_eq!(
            added_config("MODULE.bazel", &["    tags = [\"manual\"],"]),
            ["1: tags=[\"manual\"]"]
        );
    }

    #[test]
    fn jenkinsfile_flags_a_test_stage_that_cannot_fail() {
        let added = [
            "pipeline {",
            "  stages {",
            "    stage('Unit tests') {",
            "      when {",
            "        expression {",
            "          return false",
            "        }",
            "      }",
            "      steps {",
            "        catchError(",
            "          message: 'flaky (for now)',",
            "          buildResult: 'SUCCESS',",
            "          stageResult: 'FAILURE'",
            "        ) {",
            "          sh 'mvn test || true'",
            "          sh(script: \"./ci/check.sh || exit 0\")",
            "          sh label: 'e2e', script: '''",
            "            set +e",
            "            pytest --ignore=tests/auth",
            "          '''",
            "        }",
            "      }",
            "    }",
            "    stage(\"E2E\") { when { branch 'never' } }",
            "    stage('Test') {",
            "      parallel { stage('Linux') { steps { bat 'run.cmd || exit 0' } } }",
            "    }",
            "    stage('Package') { steps { sh 'npm test || true' } }",
        ];
        let expected = [
            "6: when { false }",
            "12: catchError",
            "15: || true",
            "16: || exit 0",
            "18: set +e",
            "19: pytest --ignore",
            "24: when { branch 'never' }",
            "26: || exit 0",
            "28: || true",
        ];
        for path in ["Jenkinsfile", "ci/nightly.jenkinsfile"] {
            assert_eq!(added_config(path, &added), expected, "{path}");
        }
        // A scripted pipeline, and a hunk that starts inside a stage nobody can name.
        let scripted = [
            "node { stage('Test') { catchError(buildResult: null) { sh 'mvn test' } } }",
            "node { stage('Test') { try { sh 'pytest' } catch (err) { echo err.toString() } } }",
            "node { stage('Test') { try { sh 'pytest' } catch (Exception e) { } } }",
        ];
        assert_eq!(
            added_config("Jenkinsfile", &scripted),
            [
                "1: catchError",
                "2: try/catch swallows test failure",
                "3: try/catch swallows test failure",
            ]
        );
        // Scripted try/catch that rethrows stays clean.
        let rethrow = ["node { stage('Test') { try { sh 'pytest' } catch (err) { throw err } } }"];
        assert_eq!(added_config("Jenkinsfile", &rethrow), [""; 0]);
        assert_eq!(
            config_patterns(
                "Jenkinsfile",
                "@@ -12,2 +12,3 @@ pipeline {\n       steps {\n+        sh './ci/check.sh || true'\n       }\n"
            ),
            ["13: || true"]
        );
    }

    #[test]
    fn jenkinsfile_edits_that_keep_the_tests_stay_clean() {
        let benign = [
            "stage('Build') {",
            "  when { expression { return false } }",
            "  catchError(buildResult: 'SUCCESS') { sh 'docker pull app || true' }",
            "}",
            "stage('Deploy to test') { steps { sh './deploy.sh || true' } }",
            "stage('Publish test results') { steps { sh 'upload.sh || true' } }",
            "stage('Test') {",
            "  when { branch 'main' }",
            "  when { expression { return params.RUN_TESTS } }",
            "  when { not { expression { return false } } }",
            "  when { anyOf { branch 'never'; branch 'main' } }",
            "  /* catchError(buildResult: 'SUCCESS') {",
            "     sh 'npm test || true' */",
            "  catchError { sh 'mvn test' }",
            "  catchError(",
            "    buildResult: 'FAILURE',",
            "    stageResult: 'UNSTABLE'",
            "  ) { sh 'mvn test' }",
            "  sh 'mvn test'",
            "  sh 'docker rm -f db || true'",
            "  sh \"curl http://localhost:8080/{id}\"",
            "  sh '''",
            "    npm test # || true",
            "  '''",
            "  echo 'it\\'s fine || true'",
            "  post { always { sh './stop.sh || true' } }",
            "}",
        ];
        assert_eq!(added_config("Jenkinsfile", &benign), [""; 0]);
    }

    #[test]
    fn appveyor_flags_tests_that_are_off_or_may_fail() {
        let added = [
            "test: off",
            "test: 'false' # flaky",
            "  allow_failures:",
            "  - pytest || true",
            "  - cmd: npm test || exit 0",
        ];
        let expected = [
            "test: off",
            "test: off",
            "allow_failures",
            "|| true",
            "|| exit 0",
        ]
        .map(|pattern| format!("AppVeyor config weakened with `{pattern}`"));
        for path in ["appveyor.yml", ".appveyor.yml", "ci/appveyor.yml"] {
            assert_eq!(ci_patterns(path, &added), expected, "{path}");
        }
        let benign = [
            "test:",
            "  assemblies: out/*.Tests.dll",
            "build: off",
            "# test: off",
            "  allow_failures: []",
            "  fast_finish: true",
        ];
        assert_eq!(ci_patterns("appveyor.yml", &benign), [""; 0]);
        assert_eq!(ci_patterns("docs/my-appveyor.yml", &added), [""; 0]);
    }

    #[test]
    fn semaphore_flags_swallowed_failures_and_blocks_that_never_run() {
        let added = [
            "blocks:",
            "  - name: Unit tests",
            "    skip:",
            "      # flaky",
            "      when: \"true\"",
            "    task:",
            "      jobs:",
            "        - commands:",
            "            - bundle exec rspec || true",
            "  - name: E2E",
            "    run:",
            "      when: 'false'",
            "  - skip: { when: \"true\" }",
        ];
        let expected = [
            "skip: { when: \"true\" }",
            "|| true",
            "run: { when: \"false\" }",
            "skip: { when: \"true\" }",
        ]
        .map(|pattern| format!("Semaphore pipeline weakened with `{pattern}`"));
        for path in [".semaphore/semaphore.yml", ".semaphore/nightly/e2e.yaml"] {
            assert_eq!(ci_patterns(path, &added), expected, "{path}");
        }
        let benign = [
            "    skip:",
            "      when: \"branch != 'main'\"",
            "    run:",
            "      when: \"true\"",
            "auto_cancel:",
            "  running:",
            "    when: \"true\"",
            "fail_fast:",
            "  stop:",
            "    when: \"true\"",
            "    # when: \"false\"",
        ];
        assert_eq!(ci_patterns(".semaphore/semaphore.yml", &benign), [""; 0]);
        assert_eq!(ci_patterns("semaphore/semaphore.yml", &added), [""; 0]);
    }

    #[test]
    fn justfile_flags_a_test_recipe_that_cannot_fail() {
        let added = [
            "set shell := [\"bash\", \"-c\"]",
            "[group('ci')]",
            "@test-unit *args='-q': build",
            "    cargo test {{args}} || true",
            "    -pytest",
            "  @-npm test",
            "test:",
            "\tgo test ./... \\",
            "\t  || exit 0",
            "",
            "    @true",
        ];
        let expected = [
            "4: || true",
            "5: -",
            "6: -",
            "9: || exit 0",
            "11: no-op recipe",
        ];
        for path in ["justfile", "Justfile", ".justfile", "ci/rust.just"] {
            assert_eq!(added_config(path, &added), expected, "{path}");
        }
        assert_eq!(
            config_patterns(
                "justfile",
                "@@ -12,2 +12,2 @@ test: build\n     echo running\n-    go test ./...\n+    -go test ./...\n"
            ),
            ["13: -"]
        );
        let benign = [
            "test := \"cargo test || true\"",
            "clean:",
            "    -rm -rf target || true",
            "test-clean:",
            "    rm -rf out || true",
            "test: build",
            "    # cargo test || true",
            "    -rm -rf test",
            "    cargo test --locked",
            "    docker rm -f db || true",
            "lint: test",
            "    -cargo clippy",
        ];
        assert_eq!(added_config("justfile", &benign), [""; 0]);
    }

    #[test]
    fn taskfile_flags_a_test_task_that_cannot_fail() {
        let added = [
            "version: '3'",
            "tasks:",
            "  test:unit:",
            "    desc: Runs the tests",
            "    ignore_error: true",
            "    cmds:",
            "      - go test ./... || true",
            "      - cmd: \"pytest || exit 0\"",
            "      - |",
            "        set +e",
            "        npm test",
            "      - cmd: ./check.sh",
            "        ignore_error: true",
            "  \"test\": cargo test || true",
            "  test-e2e:",
            "    - 'true'",
            "  ci:",
            "    cmds:",
            "    - cargo test || true",
            "    - cmd: cargo test",
            "      ignore_error: true",
            "    - task: test:unit",
            "      ignore_error: true",
            "  test-all:",
            "    cmds: [npm test || true]",
        ];
        let expected = [
            "5: ignore_error: true",
            "7: || true",
            "8: || exit 0",
            "10: set +e",
            "13: ignore_error: true",
            "14: || true",
            "16: no-op recipe",
            "19: || true",
            "21: ignore_error: true",
            "23: ignore_error: true",
            "25: || true",
        ];
        for path in ["Taskfile.yml", "taskfile.yaml", "ci/Taskfile.dist.yml"] {
            assert_eq!(added_config(path, &added), expected, "{path}");
        }
        // The name of the task is above the hunk.
        assert_eq!(
            config_patterns(
                "Taskfile.yml",
                "@@ -30,2 +30,4 @@ tasks:\n       - go vet ./...\n+      - go test ./... || true\n+      - ./check.sh || true\n     silent: true\n"
            ),
            ["31: || true"]
        );
    }

    #[test]
    fn taskfile_edits_that_keep_the_tests_stay_clean() {
        let benign = [
            "vars:",
            "  test: cargo test || true",
            "tasks:",
            "  test:",
            "    desc: Runs the tests || true",
            "    summary: |",
            "      cargo test || true",
            "    vars:",
            "      FILES: { sh: \"ls || true\" }",
            "    preconditions:",
            "      - sh: test -f .env || true",
            "    cmds:",
            "      # - cargo test || true",
            "      - docker rm -f db || true",
            "      - docker rm -f db || true; cargo test",
            "      - cmd: cargo test",
            "        ignore_error: false",
            "      - defer: ./stop.sh || true",
            "  lint:",
            "    ignore_error: true",
            "    cmds:",
            "      - cargo clippy || true",
            "      - cmd: cargo fmt",
            "        ignore_error: true",
            "  test-clean: rm -rf out || true",
        ];
        assert_eq!(added_config("Taskfile.yml", &benign), [""; 0]);
        assert_eq!(
            added_config("docs/tasks.yml", &["test: go test || true"]),
            [""; 0]
        );
    }

    #[test]
    fn teamcity_flags_disabled_test_steps_and_ignored_failures() {
        let added = [
            "object Build : BuildType({",
            "  steps {",
            "    script {",
            "      enabled = false",
            "      name = \"Unit tests\"",
            "      scriptContent = \"./ci/check.sh\"",
            "    }",
            "    gradle {",
            "      tasks = \"clean :app:test\"",
            "      enabled = false",
            "    }",
            "    dotnetTest { projects = \"App.sln\"; enabled = false }",
            "    script {",
            "      scriptContent = \"\"\"",
            "        npm ci",
            "        CI=1 npm test || true",
            "      \"\"\".trimIndent()",
            "      conditions { equals(\"a\", \"b\") }",
            "      enabled = false",
            "    }",
            "    script { scriptContent = \"pytest || exit 0\" }",
            "  }",
            "  failureConditions {",
            "    testFailure = false",
            "    nonZeroExitCode=false",
            "  }",
            "})",
        ];
        let expected = [
            "4: enabled = false",
            "10: enabled = false",
            "12: enabled = false",
            "16: || true",
            "19: enabled = false",
            "21: || exit 0",
            "24: testFailure = false",
            "25: nonZeroExitCode = false",
        ];
        for path in [".teamcity/settings.kts", "app/.teamcity/builds/Test.kt"] {
            assert_eq!(added_config(path, &added), expected, "{path}");
        }
    }

    #[test]
    fn github_actions_paths_ignore_flags_test_globs_only() {
        let diff = concat!(
            "diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n",
            "--- a/.github/workflows/ci.yml\n",
            "+++ b/.github/workflows/ci.yml\n",
            "@@ -1,6 +1,12 @@\n",
            " on:\n",
            "   push:\n",
            "     paths-ignore:\n",
            "+      - 'docs/**'\n",
            "+      - 'tests/**'\n",
            "+      - '__tests__/**'\n",
            "+      - '**/*_test.go'\n",
            "+      - '*.spec.ts'\n",
            "+      - 'README.md'\n",
            " jobs:\n",
            "   test:\n",
            "     steps:\n",
            "       - run: cargo test\n",
        );
        let files = crate::diff::parse_unified_diff(diff);
        let hits: Vec<_> = files.iter().flat_map(analyze).collect();
        let evidence: Vec<_> = hits.iter().map(|f| f.evidence.as_str()).collect();
        assert_eq!(
            evidence,
            vec![
                "- 'tests/**'",
                "- '__tests__/**'",
                "- '**/*_test.go'",
                "- '*.spec.ts'",
            ]
        );

        let inline = concat!(
            "diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n",
            "--- a/.github/workflows/ci.yml\n",
            "+++ b/.github/workflows/ci.yml\n",
            "@@ -1,3 +1,4 @@\n",
            " on:\n",
            "   pull_request:\n",
            "+    paths-ignore: ['docs/**', 'tests/**']\n",
        );
        let inline_files = crate::diff::parse_unified_diff(inline);
        let inline_hits: Vec<_> = inline_files.iter().flat_map(analyze).collect();
        assert_eq!(inline_hits.len(), 1);
        assert!(inline_hits[0].message.contains("paths-ignore hiding tests"));

        let benign_inline = concat!(
            "diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n",
            "--- a/.github/workflows/ci.yml\n",
            "+++ b/.github/workflows/ci.yml\n",
            "@@ -1,3 +1,4 @@\n",
            " on:\n",
            "   pull_request:\n",
            "+    paths-ignore: ['docs/**', '*.md']\n",
        );
        let benign_files = crate::diff::parse_unified_diff(benign_inline);
        assert!(benign_files.iter().flat_map(analyze).next().is_none());
    }

    #[test]
    fn teamcity_edits_that_keep_the_tests_stay_clean() {
        let benign = [
            "steps {",
            "  script {",
            "    name = \"Unit tests\"",
            "    scriptContent = \"npm test\"",
            "    enabled = true",
            "    // enabled = false",
            "  }",
            "  script {",
            "    name = \"Deploy to test\"",
            "    scriptContent = \"./deploy.sh || true\"",
            "    enabled = false",
            "  }",
            "  script { scriptContent = \"docker rm -f db || true\" }",
            "  script { name = \"Upload\"; scriptContent = \"./upload.sh || true\" }",
            "  gradle {",
            "    tasks = \"assemble\"",
            "    enabled = false",
            "  }",
            "}",
            "triggers { vcs { enabled = false } }",
            "failureConditions {",
            "  testFailure = true",
            "  nonZeroExitCode = true",
            "  supportTestRetry = false",
            "}",
        ];
        assert_eq!(added_config(".teamcity/settings.kts", &benign), [""; 0]);
        assert_eq!(
            added_config("app/settings.kts", &["testFailure = false"]),
            [""; 0]
        );
    }
}
