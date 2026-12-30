use std::path::Path;

use anyhow::{Context, Result};
use console::{measure_text_width, truncate_str, Key, Style, Term};

use super::table::paint;
use crate::git;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    Diff,
    Log,
    Status,
}

fn load(path: &Path, refs: &[String], view: View) -> Result<String> {
    match view {
        View::Diff => git::git_output_in(
            path,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--stat",
                "--patch",
                refs.first().context("diff base unavailable")?,
                "--",
            ],
        ),
        View::Log => {
            let mut args = vec![
                "log",
                "--no-color",
                "--no-decorate",
                "--oneline",
                "HEAD",
                "--not",
            ];
            args.extend(refs.iter().map(String::as_str));
            args.push("--");
            git::git_output_in(path, &args)
        }
        View::Status => git::git_output_in(
            path,
            &[
                "status",
                "--short",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        ),
    }
}

fn display_line(line: &str) -> String {
    console::strip_ansi_codes(line)
        .chars()
        .map(|ch| {
            if ch == '\t' {
                ' '
            } else if ch.is_control() {
                '\u{FFFD}'
            } else {
                ch
            }
        })
        .collect()
}

fn wrap_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut cols = 0usize;
    for ch in display_line(line).chars() {
        let mut buf = [0u8; 4];
        let size = measure_text_width(ch.encode_utf8(&mut buf));
        if cols + size > width && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            cols = 0;
        }
        current.push(ch);
        cols += size;
    }
    out.push(current);
    out
}

fn empty_message(view: View, refs: &[String]) -> String {
    match view {
        View::Diff => format!(
            "(no difference from {})",
            refs.first().map(String::as_str).unwrap_or("base")
        ),
        View::Log => "(no commits of its own)".to_string(),
        View::Status => "(worktree is clean)".to_string(),
    }
}

fn style_detail_line(line: &str, view: View, color: bool) -> String {
    if !color {
        return line.to_string();
    }
    let style = match view {
        View::Diff => match line.chars().next() {
            Some('+') => Style::new().green(),
            Some('-') => Style::new().red(),
            Some('@') if line.starts_with("@@") => Style::new().cyan(),
            _ => Style::new(),
        },
        View::Log => Style::new(),
        View::Status => match line.chars().next() {
            Some('?') => Style::new().yellow(),
            Some('D') => Style::new().red(),
            Some('A' | 'M') => Style::new().green(),
            _ => Style::new(),
        },
    };
    paint(line, &style, color)
}

pub(super) fn show(term: &Term, path: &Path, refs: &[String], view: View) -> Result<()> {
    let color = console::colors_enabled_stderr();
    let label = match view {
        View::Diff => format!(
            "diff vs {} (working tree)",
            refs.first().map(String::as_str).unwrap_or("?")
        ),
        View::Log => "commits absent from base refs".to_string(),
        View::Status => "status".to_string(),
    };
    let raw = load(path, refs, view).unwrap_or_else(|error| format!("{error:#}"));
    let title = display_line(&format!("{label} · {}", path.display()));
    let mut offset = 0usize;
    let mut wrapped_width = 0usize;
    let mut lines: Vec<String> = Vec::new();
    loop {
        let (rows, cols) = term.size();
        let width = usize::from(cols).saturating_sub(1).max(1);
        let capacity = usize::from(rows).saturating_sub(3).max(1);
        if wrapped_width != width {
            lines = if raw.trim().is_empty() {
                vec![empty_message(view, refs)]
            } else {
                raw.lines()
                    .flat_map(|line| wrap_line(line, width))
                    .collect()
            };
            wrapped_width = width;
        }
        let last = lines.len().saturating_sub(capacity);
        offset = offset.min(last);
        let end = (offset + capacity).min(lines.len());
        term.write_line(&paint(
            &truncate_str(&title, width, "…"),
            &Style::new().bold(),
            color,
        ))?;
        for line in &lines[offset..end] {
            term.write_line(&style_detail_line(line, view, color))?;
        }
        let footer = format!(
            "lines {}–{end}/{} · ↑↓/PgUp/PgDn/Space scroll · Enter/Esc/q back",
            offset + 1,
            lines.len()
        );
        term.write_line(&paint(
            &truncate_str(&footer, width, "…"),
            &Style::new().dim(),
            color,
        ))?;
        let key = term.read_key_raw();
        term.clear_last_lines(end - offset + 2)?;
        match key? {
            Key::Escape | Key::Enter | Key::Char('q') => return Ok(()),
            Key::CtrlC | Key::Char('\u{4}') => {
                anyhow::bail!("cancelled; no selected deletions were applied")
            }
            Key::ArrowUp | Key::Char('k') => offset = offset.saturating_sub(1),
            Key::ArrowDown | Key::Char('j') => offset = (offset + 1).min(last),
            Key::PageUp => offset = offset.saturating_sub(capacity),
            Key::PageDown | Key::Char(' ') => offset = (offset + capacity).min(last),
            Key::Home => offset = 0,
            Key::End => offset = last,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git;
    use std::fs;

    #[test]
    fn detail_views_show_commits_edits_and_untracked_files_without_changing_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            git::git_in(path, &args).unwrap();
        }
        fs::write(path.join("tracked.txt"), "base\n").unwrap();
        git::git_in(path, &["add", "."]).unwrap();
        git::git_in(path, &["commit", "-m", "initial"]).unwrap();
        git::git_in(path, &["switch", "-c", "topic"]).unwrap();
        fs::write(path.join("tracked.txt"), "committed\n").unwrap();
        git::git_in(path, &["commit", "-am", "topic work"]).unwrap();
        fs::write(path.join("tracked.txt"), "edited\n").unwrap();
        fs::write(path.join("untracked.txt"), "untracked\n").unwrap();
        let before = git::git_output_in(path, &["status", "--porcelain"]).unwrap();
        let refs = vec!["main".into()];
        let diff = load(path, &refs, View::Diff).unwrap();
        assert!(diff.contains("-base") && diff.contains("+edited"), "{diff}");
        let log = load(path, &refs, View::Log).unwrap();
        assert!(
            log.contains("topic work") && !log.contains("initial"),
            "{log}"
        );
        assert!(load(path, &refs, View::Status)
            .unwrap()
            .contains("untracked.txt"));
        assert_eq!(
            before,
            git::git_output_in(path, &["status", "--porcelain"]).unwrap()
        );
    }

    #[test]
    fn file_content_cannot_emit_terminal_control_sequences() {
        let rendered = display_line("\x1b]52;c;payload\x07\ttext\r");
        assert!(!rendered.chars().any(char::is_control), "{rendered:?}");
    }

    #[test]
    fn long_unicode_details_wrap_without_losing_content() {
        let raw = "日本語の変更 abcdef";
        let lines = wrap_line(raw, 8);
        assert_eq!(lines.concat(), raw);
        assert!(lines.iter().all(|line| measure_text_width(line) <= 8));
        assert_eq!(wrap_line("", 8), [""]);
    }
}
