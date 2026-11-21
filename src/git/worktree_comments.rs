// Copyright © 2026 ComfyHome™
// All rights reserved.
//
// Licensed under the ComfyGit SA-PS License
//
// For details, see the LICENSE file in the repository root.

//! Toggle comment markers on specific lines while a worktree exists.
//!
//! Worktree comment rules (configured per project in *Project Settings → Git →
//! Worktrees*) let a worktree activate sections that must stay commented on
//! the main branch — e.g. a `[workspace]` block in `Cargo.toml` that only the
//! standalone worktree needs.  `cg wt new` applies each rule's configured
//! action; `cg wt end` / `cg wt end local` applies the inverse on the worktree
//! branch before merging, so the merged result matches the main state.
//!
//! Rules are positional: `lines` refers to 1-based line numbers in the file as
//! committed on the main worktree.  The inverse pass uses the same line
//! numbers, so edits that shift offsets on the worktree branch may toggle
//! different lines — such lines are skipped when their content does not match
//! the expected toggle state.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{WorktreeCommentRule, WorktreeRuleAction};

/// Which direction the rules are applied in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorktreeCommentMode {
    /// `cg wt new`: apply the rule's configured action.
    Create,
    /// `cg wt end` / `cg wt end local`: apply the inverse so the merged
    /// content matches the main worktree state.
    End,
}

/// Parses a 1-based line spec like `24`, `24-26`, `24,25,26` or `24, 26-28`
/// into a sorted set of line numbers.
pub(crate) fn parse_line_spec(spec: &str) -> Result<BTreeSet<usize>> {
    let mut lines = BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start
                .trim()
                .parse()
                .with_context(|| format!("invalid line range '{part}'"))?;
            let end: usize = end
                .trim()
                .parse()
                .with_context(|| format!("invalid line range '{part}'"))?;
            if start == 0 || start > end {
                bail!("invalid line range '{part}'");
            }
            lines.extend(start..=end);
        } else {
            let line: usize = part
                .parse()
                .with_context(|| format!("invalid line number '{part}'"))?;
            if line == 0 {
                bail!("invalid line number '0'");
            }
            lines.insert(line);
        }
    }
    if lines.is_empty() {
        bail!("line spec is empty");
    }
    Ok(lines)
}

/// Returns the line-comment marker for `path` based on its extension or
/// well-known file name.  `None` means the file type has no supported
/// line-comment syntax (rules on it are skipped with a warning).
fn comment_marker_for(path: &Path) -> Option<&'static str> {
    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
        match name {
            ".gitignore" | ".gitattributes" | ".dockerignore" | ".editorconfig" | "Dockerfile"
            | "Makefile" | "makefile" | "CMakeLists.txt" | "Containerfile" | "Rakefile"
            | "Gemfile" => {
                return Some("#");
            }
            _ => {}
        }
        if name.starts_with('.') && name.ends_with("rc") {
            return Some("#");
        }
    }
    match path.extension().and_then(|ext| ext.to_str())? {
        "toml" | "yaml" | "yml" | "py" | "pyi" | "sh" | "bash" | "zsh" | "fish" | "rb" | "pl"
        | "pm" | "r" | "R" | "jl" | "nim" | "ex" | "exs" | "erl" | "hrl" | "clj" | "cljs"
        | "edn" | "conf" | "cfg" | "ini" | "env" | "tf" | "hcl" | "nix" | "ps1" | "psm1" | "mk"
        | "cmake" | "dockerfile" | "containerfile" | "csv" | "properties" | "gitconfig" => {
            Some("#")
        }
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "json" | "jsonc"
        | "json5" | "css" | "scss" | "less" | "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh"
        | "go" | "java" | "kt" | "kts" | "swift" | "cs" | "fs" | "fsx" | "dart" | "scala"
        | "sc" | "groovy" | "gradle" | "php" | "svelte" | "vue" => Some("//"),
        "lua" | "sql" | "hs" | "lhs" | "elm" | "ada" | "adb" | "ads" | "vhdl" | "applescript" => {
            Some("--")
        }
        _ => None,
    }
}

/// Removes `marker` and at most one following space from `line`, preserving
/// leading whitespace.  Returns `None` when the line is not commented.
fn uncomment_line(line: &str, marker: &str) -> Option<String> {
    let indent_len = line.len() - line.trim_start().len();
    let (indent, rest) = line.split_at(indent_len);
    let rest = rest.strip_prefix(marker)?;
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    Some(format!("{indent}{rest}"))
}

/// Prepends `marker` after `line`'s leading whitespace (no added space, so an
/// `uncomment → re-comment` cycle reproduces `#[workspace]` byte-for-byte).
/// Returns `None` for blank or already-commented lines.
fn comment_line(line: &str, marker: &str) -> Option<String> {
    if line.trim().is_empty() {
        return None;
    }
    let indent_len = line.len() - line.trim_start().len();
    let (indent, rest) = line.split_at(indent_len);
    if rest.starts_with(marker) {
        return None;
    }
    Some(format!("{indent}{marker}{rest}"))
}

/// Toggles `marker` on the given 1-based line numbers of `content`.
/// Lines already in the target state, blank lines (comment-out only), and
/// out-of-range line numbers are skipped — the operation is idempotent.
fn toggle_lines(
    content: &str,
    line_numbers: &BTreeSet<usize>,
    marker: &str,
    comment_out: bool,
) -> (String, usize) {
    // `split('\n')` keeps `\r` on CRLF files and round-trips exactly on join.
    let mut lines: Vec<String> = content.split('\n').map(str::to_string).collect();
    // A trailing newline produces a phantom empty line at the end — line
    // numbers never refer to it, so it stays untouched automatically.
    let mut count = 0usize;
    for &number in line_numbers {
        let Some(line) = lines.get_mut(number.saturating_sub(1)) else {
            continue;
        };
        let toggled = if comment_out {
            comment_line(line, marker)
        } else {
            uncomment_line(line, marker)
        };
        if let Some(new_line) = toggled {
            *line = new_line;
            count += 1;
        }
    }
    (lines.join("\n"), count)
}

/// Applies `rules` to files inside `worktree_root` and returns the number of
/// toggled lines.  Individual rule failures (missing file, unknown comment
/// syntax, invalid line spec) warn and skip without failing the operation.
pub(crate) fn apply_worktree_comment_rules(
    worktree_root: &Path,
    rules: &[WorktreeCommentRule],
    mode: WorktreeCommentMode,
) -> Result<usize> {
    let mut total = 0usize;
    for rule in rules {
        let file_path = rule.file_path.trim();
        if file_path.is_empty() {
            continue;
        }
        let comment_out = match (mode, rule.action) {
            (WorktreeCommentMode::Create, WorktreeRuleAction::CommentOutOnCreate)
            | (WorktreeCommentMode::End, WorktreeRuleAction::UncommentOnCreate) => true,
            (WorktreeCommentMode::Create, WorktreeRuleAction::UncommentOnCreate)
            | (WorktreeCommentMode::End, WorktreeRuleAction::CommentOutOnCreate) => false,
        };
        match apply_rule(worktree_root, file_path, &rule.lines, comment_out) {
            Ok(count) => total += count,
            Err(error) => {
                eprintln!(
                    "\x1b[33mwarning: worktree comment rule for {file_path} skipped: {error}\x1b[0m"
                );
            }
        }
    }
    Ok(total)
}

fn apply_rule(
    worktree_root: &Path,
    file_path: &str,
    line_spec: &str,
    comment_out: bool,
) -> Result<usize> {
    // The stored path is repo-relative; reject anything escaping the worktree.
    let relative = Path::new(file_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("rule path '{file_path}' is not relative to the repo root");
    }
    let path: PathBuf = worktree_root.join(relative);
    if !path.is_file() {
        bail!("file not found in worktree");
    }
    let marker = comment_marker_for(&path)
        .ok_or_else(|| anyhow::anyhow!("no known line-comment syntax for this file type"))?;
    let line_numbers = parse_line_spec(line_spec)?;
    let content =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let (updated, count) = toggle_lines(&content, &line_numbers, marker, comment_out);
    if count > 0 {
        fs::write(&path, updated).with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_line_spec_single() {
        let lines = parse_line_spec("24").unwrap();
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![24]);
    }

    #[test]
    fn test_parse_line_spec_range() {
        let lines = parse_line_spec("24-26").unwrap();
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![24, 25, 26]);
    }

    #[test]
    fn test_parse_line_spec_list_and_mixed() {
        let lines = parse_line_spec("24,25,26").unwrap();
        assert_eq!(lines.iter().copied().collect::<Vec<_>>(), vec![24, 25, 26]);
        let lines = parse_line_spec("3, 10-12, 8").unwrap();
        assert_eq!(
            lines.iter().copied().collect::<Vec<_>>(),
            vec![3, 8, 10, 11, 12]
        );
    }

    #[test]
    fn test_parse_line_spec_rejects_bad_input() {
        assert!(parse_line_spec("").is_err());
        assert!(parse_line_spec("0").is_err());
        assert!(parse_line_spec("5-3").is_err());
        assert!(parse_line_spec("a-b").is_err());
        assert!(parse_line_spec(",").is_err());
    }

    #[test]
    fn test_comment_marker_detection() {
        assert_eq!(comment_marker_for(Path::new("Cargo.toml")), Some("#"));
        assert_eq!(comment_marker_for(Path::new("src/main.rs")), Some("//"));
        assert_eq!(comment_marker_for(Path::new("db/schema.sql")), Some("--"));
        assert_eq!(comment_marker_for(Path::new("x/.gitignore")), Some("#"));
        assert_eq!(comment_marker_for(Path::new("x/Makefile")), Some("#"));
        assert_eq!(comment_marker_for(Path::new("x/notes.md")), None);
    }

    #[test]
    fn test_uncomment_preserves_indent_and_strips_one_space() {
        assert_eq!(
            uncomment_line("#[workspace]", "#"),
            Some("[workspace]".into())
        );
        assert_eq!(uncomment_line("# hello", "#"), Some("hello".into()));
        assert_eq!(uncomment_line("  # x = 1", "#"), Some("  x = 1".into()));
        assert_eq!(
            uncomment_line("    // foo()", "//"),
            Some("    foo()".into())
        );
        assert_eq!(uncomment_line("y = 2", "#"), None);
    }

    #[test]
    fn test_comment_line_inserts_bare_marker_after_indent() {
        assert_eq!(
            comment_line("[workspace]", "#"),
            Some("#[workspace]".into())
        );
        assert_eq!(comment_line("  y = 2", "#"), Some("  #y = 2".into()));
        assert_eq!(comment_line("foo()", "//"), Some("//foo()".into()));
        assert_eq!(comment_line("   ", "#"), None);
        assert_eq!(comment_line("# already", "#"), None);
    }

    #[test]
    fn test_toggle_lines_round_trip() {
        let content = "[package]\nname = \"x\"\n# for worktree work\n#[workspace]\n#members = [\".\"]\n#resolver = \"2\"\n";
        let numbers = parse_line_spec("4-6").unwrap();
        let (uncommented, count) = toggle_lines(content, &numbers, "#", false);
        assert_eq!(count, 3);
        assert_eq!(
            uncommented,
            "[package]\nname = \"x\"\n# for worktree work\n[workspace]\nmembers = [\".\"]\nresolver = \"2\"\n"
        );
        let (restored, count) = toggle_lines(&uncommented, &numbers, "#", true);
        assert_eq!(count, 3);
        assert_eq!(restored, content);
    }

    #[test]
    fn test_toggle_lines_idempotent_and_out_of_range() {
        let content = "a\n#b\nc\n";
        let numbers = parse_line_spec("2,9").unwrap();
        // Line 2 already commented, line 9 out of range -> no changes.
        let (out, count) = toggle_lines(content, &numbers, "#", true);
        assert_eq!(count, 0);
        assert_eq!(out, content);
        // Uncomment skips non-commented line 1.
        let numbers = parse_line_spec("1-2").unwrap();
        let (out, count) = toggle_lines(content, &numbers, "#", false);
        assert_eq!(count, 1);
        assert_eq!(out, "a\nb\nc\n");
    }
}
