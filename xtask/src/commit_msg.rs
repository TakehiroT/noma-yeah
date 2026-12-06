use std::fs;
use std::path::Path;

// Reproduces commitlint 21 with config-conventional and this repo's former overrides. Checked
// against the real CLI. Deviations: a missing blank line after the header is an error here
// (commitlint only warns), a trailing whitespace-only line is dropped (git strips it), and
// shortcut: commitlint's default ignores for semver-only, `Merged ...`, `Automatic merge` and
// `Auto-merged` headers are not copied, because git and GitHub never write them in this repo.
const TYPES: [&str; 11] = [
    "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore", "revert",
];
const MAX_LINE_LENGTH: usize = 100;
const SCISSORS: &str = "# ------------------------ >8 ------------------------";

pub fn check_file(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("commit-msg: cannot read {}: {error}", path.display()))?;
    // Lossy like commitlint: a stray non-UTF-8 byte must not hide the real violations.
    let violations = validate(&String::from_utf8_lossy(&bytes));
    if violations.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = violations
        .iter()
        .map(|violation| format!("commit-msg: {violation}"))
        .collect();
    Err(lines.join("\n"))
}

/// One entry per violation; an empty list means the message is acceptable.
pub fn validate(message: &str) -> Vec<String> {
    let lines = content_lines(message);
    let Some((header, body)) = lines.split_first() else {
        return Vec::new();
    };
    if is_ignored(header) {
        return Vec::new();
    }

    let mut violations = Vec::new();
    match parse_header(header) {
        None => violations.push(format!(
            "header must look like `type(scope)!: subject` with type one of [{}]",
            TYPES.join(", ")
        )),
        Some((kind, subject)) => {
            if kind.is_empty() {
                violations.push("type may not be empty".to_owned());
            } else {
                if kind != kind.to_lowercase() {
                    violations.push("type must be lower-case".to_owned());
                }
                if !TYPES.contains(&kind) {
                    violations.push(format!("type must be one of [{}]", TYPES.join(", ")));
                }
            }
            if subject.is_empty() {
                violations.push("subject may not be empty".to_owned());
            }
        }
    }
    let header_length = js_length(header);
    if header_length > MAX_LINE_LENGTH {
        violations.push(format!(
            "header must not be longer than {MAX_LINE_LENGTH} characters, current length is {header_length}"
        ));
    }
    if header.trim() != *header {
        violations.push("header must not start or end with whitespace".to_owned());
    }
    if header.ends_with('.') && !header.ends_with("...") {
        violations.push("subject may not end with a full stop".to_owned());
    }

    // commitlint only warns about this; the repo wants it enforced.
    if body.first().is_some_and(|line| !line.trim().is_empty()) {
        violations.push("body must be separated from the header by a blank line".to_owned());
    }
    for (index, line) in body.iter().enumerate() {
        let length = js_length(line);
        if length > MAX_LINE_LENGTH && !has_url(line) {
            violations.push(format!(
                "line {} must not be longer than {MAX_LINE_LENGTH} characters, current length is {length}",
                index + 2
            ));
        }
    }
    violations
}

// commitlint measures with JavaScript's `.length`, which counts UTF-16 code units, not characters.
fn js_length(line: &str) -> usize {
    line.encode_utf16().count()
}

/// What git keeps of the message: no `#` comments, nothing below the `commit -v` scissors line.
fn content_lines(message: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = message
        .lines()
        .take_while(|line| *line != SCISSORS)
        .filter(|line| !line.starts_with('#'))
        .collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let first = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    lines.split_off(first)
}

/// Messages git generates itself; commitlint skips these by default.
fn is_ignored(header: &str) -> bool {
    const PREFIXES: [&str; 11] = [
        "Merge pull request",
        "Merge branch ",
        "Merge tag ",
        "Merge remote-tracking branch",
        "Revert ",
        "revert ",
        "Reapply ",
        "reapply ",
        "amend!",
        "fixup!",
        "squash!",
    ];
    PREFIXES.iter().any(|prefix| header.starts_with(prefix))
        || header
            .strip_prefix("Merge ")
            .is_some_and(|rest| rest.contains(" into "))
}

/// Returns (type, subject) for commitlint's `^(\w*)(?:\((.*)\))?!?: (.*)$`.
fn parse_header(header: &str) -> Option<(&str, &str)> {
    fn subject_after_separator(tail: &str) -> Option<&str> {
        tail.strip_prefix("!: ").or_else(|| tail.strip_prefix(": "))
    }

    let type_length = header
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(header.len());
    let (kind, rest) = header.split_at(type_length);
    let subject = match rest.strip_prefix('(') {
        // The regex scope is greedy: it ends at the last `)` that is followed by the separator.
        Some(inner) => inner
            .rmatch_indices(')')
            .find_map(|(at, _)| subject_after_separator(&inner[at + 1..]))?,
        None => subject_after_separator(rest)?,
    };
    Some((kind, subject))
}

/// commitlint exempts lines with a URL from the length limit (`\bhttps?:\/\/\S+`).
fn has_url(line: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        line.match_indices(scheme).any(|(at, _)| {
            let after_word_char = line[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let url_continues = line[at + scheme.len()..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace());
            !after_word_char && url_continues
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_accepted(message: &str) {
        let violations = validate(message);
        assert!(
            violations.is_empty(),
            "expected {message:?} to pass, got {violations:?}"
        );
    }

    fn assert_rejected(message: &str, expected: &[&str]) {
        let violations = validate(message);
        assert_eq!(
            violations.len(),
            expected.len(),
            "violations for {message:?}: {violations:?}"
        );
        for (violation, fragment) in violations.iter().zip(expected) {
            assert!(
                violation.contains(fragment),
                "expected {violation:?} to contain {fragment:?}"
            );
        }
    }

    #[test]
    fn accepts_conventional_headers() {
        for message in [
            "fix: correct gate order",
            "feat(audio): strip C2PA from exported WAV and MP3 by default (#137)",
            "feat(audio)!: drop the legacy converter",
            "feat!: new settings format",
            "chore(release): prepare v1.4.1",
            "fix(a)(b): scope containing parentheses",
            "fix: Capitalized subject is allowed",
            "docs: 日本語の件名も通る",
            "fix: trailing ellipsis is allowed...",
        ] {
            assert_accepted(message);
        }
    }

    #[test]
    fn accepts_header_of_exactly_the_maximum_length() {
        assert_accepted(&format!("fix: {}", "a".repeat(MAX_LINE_LENGTH - 5)));
    }

    #[test]
    fn accepts_body_and_footer_after_a_blank_line() {
        assert_accepted("fix: x\n\nbody line\n\nCloses #1");
        assert_accepted("fix: x\r\n\r\nbody line\r\n");
    }

    #[test]
    fn accepts_long_body_lines_that_contain_a_url() {
        let long_url = format!("see https://example.com/{}", "a".repeat(150));
        assert_accepted(&format!("fix: x\n\n{long_url}"));
    }

    #[test]
    fn ignores_comment_lines_and_text_below_the_scissors_line() {
        assert_accepted("fix: x\n\n# Please enter the commit message\n#   long comment");
        let verbose = format!(
            "fix: x\n\n{SCISSORS}\ndiff --git a/f b/f\n+{}",
            "a".repeat(200)
        );
        assert_accepted(&verbose);
    }

    #[test]
    fn skips_messages_git_generates() {
        for message in [
            "Merge branch 'main' into feature",
            "Merge branch 'main' of github.com:nayuengin/noma-yeah",
            "Merge pull request #12 from nayuengin/feature",
            "Merge remote-tracking branch 'origin/main'",
            "Merge tag 'v1.0.0'",
            "Merge main into feature",
            "Revert \"feat: add thing\"",
            "Reapply \"feat: add thing\"",
            "fixup! feat: add thing",
            "squash! fix: other",
            "amend! fix: other",
        ] {
            assert_accepted(message);
        }
    }

    #[test]
    fn accepts_empty_and_comment_only_messages() {
        for message in ["", "\n\n", "# only a comment\n"] {
            assert_accepted(message);
        }
    }

    #[test]
    fn rejects_a_header_without_type_and_separator() {
        for message in [
            "update stuff",
            "fix:x",
            "feat : x",
            "feat:",
            "feat(scope: x",
        ] {
            assert_rejected(message, &["header must look like"]);
        }
    }

    #[test]
    fn rejects_unknown_and_mixed_case_types() {
        assert_rejected("wip: x", &["type must be one of"]);
        assert_rejected("Feat: x", &["lower-case", "type must be one of"]);
    }

    #[test]
    fn rejects_empty_type_and_empty_subject() {
        assert_rejected("(scope): x", &["type may not be empty"]);
        assert_rejected("feat: ", &["subject may not be empty", "whitespace"]);
    }

    #[test]
    fn rejects_trailing_full_stop() {
        assert_rejected("fix: done.", &["full stop"]);
    }

    #[test]
    fn rejects_header_over_the_maximum_length() {
        let header = format!("fix: {}", "a".repeat(MAX_LINE_LENGTH - 4));
        assert_rejected(&header, &["header must not be longer than 100"]);
    }

    #[test]
    fn rejects_header_with_surrounding_whitespace() {
        assert_rejected(" fix: x", &["header must look like", "whitespace"]);
        assert_rejected("fix: x ", &["whitespace"]);
    }

    #[test]
    fn rejects_body_directly_after_the_header() {
        assert_rejected("fix: x\nbody", &["blank line"]);
    }

    #[test]
    fn rejects_long_body_lines_without_a_url() {
        let long_line = "a".repeat(MAX_LINE_LENGTH + 1);
        assert_rejected(
            &format!("fix: x\n\n{long_line}"),
            &["line 3 must not be longer"],
        );
    }

    #[test]
    fn reports_every_violation_on_its_own_entry() {
        assert_rejected(
            "Feat: x.",
            &["lower-case", "type must be one of", "full stop"],
        );
    }

    #[test]
    fn check_file_tolerates_non_utf8_bytes() {
        let path =
            std::env::temp_dir().join(format!("xtask-commit-msg-{}.txt", std::process::id()));
        fs::write(&path, b"fix: x\n\nstray \xE3 byte\n").unwrap();
        let result = check_file(&path);
        fs::remove_file(&path).unwrap();
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn counts_header_length_in_characters_not_bytes() {
        assert_accepted(&format!("fix: {}", "あ".repeat(MAX_LINE_LENGTH - 5)));
    }

    #[test]
    fn counts_utf16_code_units_like_javascript() {
        // U+20BB7 is one character but two code units, so 47 fit and 48 do not.
        let astral = "\u{20BB7}";
        assert_accepted(&format!("fix: {}", astral.repeat(47)));
        assert_rejected(
            &format!("fix: {}", astral.repeat(48)),
            &["header must not be longer than 100"],
        );
        assert_accepted(&format!("fix: x\n\n{}", astral.repeat(50)));
        assert_rejected(
            &format!("fix: x\n\n{}", astral.repeat(51)),
            &["line 3 must not be longer"],
        );
    }
}
