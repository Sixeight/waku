use console::{measure_text_width, truncate_str, Style};

use super::pr::PrState;
use super::{CandidateReason, WorktreeAnnotations};

pub(super) struct TableLayout {
    branch: usize,
    reason: usize,
    files: usize,
    commits: usize,
    unpushed: Option<usize>,
    idle: Option<usize>,
    pr: Option<usize>,
    updated: usize,
    pub(super) row_width: usize,
    show_details: bool,
}

pub(super) fn paint(text: &str, style: &Style, color: bool) -> String {
    if color && !text.is_empty() {
        style.clone().force_styling(true).apply_to(text).to_string()
    } else {
        text.to_string()
    }
}

pub(super) fn sanitize_display(text: &str) -> String {
    text.chars()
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

pub(super) fn display_name(path: &str, branch: Option<&str>) -> String {
    let raw = branch.map(|b| b.to_string()).unwrap_or_else(|| {
        std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string())
    });
    sanitize_display(&raw)
}

pub(super) fn worktree_reason(
    path: &str,
    branch: Option<&str>,
    ann: &WorktreeAnnotations,
) -> CandidateReason {
    if let Some(&reason) = ann.reasons.get(path) {
        return reason;
    }
    if ann.gone.contains(path) {
        CandidateReason::Closed
    } else if ann.unchanged.contains(path) {
        CandidateReason::Unchanged
    } else if branch.is_none() {
        CandidateReason::Detached
    } else {
        CandidateReason::Merged
    }
}

fn commit_status(path: &str, branch: Option<&str>, ann: &WorktreeAnnotations) -> String {
    if worktree_reason(path, branch, ann) == CandidateReason::Merged {
        "merged".to_string()
    } else {
        ann.unique_commits
            .get(path)
            .map(|count| format!("{count} unique"))
            .unwrap_or_else(|| "unknown".to_string())
    }
}

fn unpushed_status(path: &str, ann: &WorktreeAnnotations) -> String {
    ann.local_only_commits
        .get(path)
        .map(|count| count.to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn idle_status(path: &str, ann: &WorktreeAnnotations) -> String {
    crate::git::format_age(ann.ref_ages.get(path).copied()).unwrap_or_else(|| "-".to_string())
}

fn pr_status(path: &str, ann: &WorktreeAnnotations) -> String {
    let Some(pr) = ann.prs.get(path) else {
        return "-".to_string();
    };
    let moved = ann
        .heads
        .get(path)
        .zip(pr.head_sha.as_ref())
        .is_some_and(|(local, remote)| local != remote);
    let prefix = if moved { "~" } else { "" };
    format!("{prefix}{}", pr.state_label())
}

fn file_status<'a>(path: &str, ann: &WorktreeAnnotations<'a>) -> &'a str {
    ann.protected.get(path).copied().unwrap_or_else(|| {
        if ann.dirty.contains(path) {
            "dirty"
        } else {
            "clean"
        }
    })
}

pub(super) fn table_layout(
    items: &[(String, Option<String>)],
    ann: &WorktreeAnnotations,
    row_width: usize,
) -> TableLayout {
    let show_unpushed = items
        .iter()
        .any(|(path, _)| ann.local_only_commits.get(path).is_some_and(|&n| n > 0));
    let show_idle = items.iter().any(|(path, branch)| {
        worktree_reason(path, branch.as_deref(), ann) == CandidateReason::Stale
    });
    let show_pr = items.iter().any(|(path, _)| ann.prs.contains_key(path));

    let mut layout = TableLayout {
        branch: measure_text_width("BRANCH"),
        reason: measure_text_width("REASON"),
        files: measure_text_width("FILES"),
        commits: measure_text_width("COMMITS"),
        unpushed: show_unpushed.then(|| measure_text_width("UNPUSHED")),
        idle: show_idle.then(|| measure_text_width("IDLE")),
        pr: show_pr.then(|| measure_text_width("PR")),
        updated: measure_text_width("UPDATED"),
        row_width: row_width.max(1),
        show_details: row_width >= 72,
    };
    for (path, branch) in items {
        let branch = branch.as_deref();
        layout.branch = layout
            .branch
            .max(measure_text_width(&display_name(path, branch)));
        layout.reason = layout.reason.max(measure_text_width(
            worktree_reason(path, branch, ann).label(),
        ));
        layout.files = layout.files.max(measure_text_width(file_status(path, ann)));
        layout.commits = layout
            .commits
            .max(measure_text_width(&commit_status(path, branch, ann)));
        if let Some(w) = layout.unpushed.as_mut() {
            *w = (*w).max(measure_text_width(&unpushed_status(path, ann)));
        }
        if let Some(w) = layout.idle.as_mut() {
            *w = (*w).max(measure_text_width(&idle_status(path, ann)));
        }
        if let Some(w) = layout.pr.as_mut() {
            *w = (*w).max(measure_text_width(&pr_status(path, ann)));
        }
        if let Some(commit) = ann.commits.get(path) {
            layout.updated = layout
                .updated
                .max(measure_text_width(&sanitize_display(&commit.updated)));
        }
    }
    let extra_cols = layout.unpushed.map(|w| w + 2).unwrap_or(0)
        + layout.idle.map(|w| w + 2).unwrap_or(0)
        + layout.pr.map(|w| w + 2).unwrap_or(0);
    let (fixed_width, subject_reserve) = if layout.show_details {
        let subject = ann
            .commits
            .values()
            .map(|commit| measure_text_width(&sanitize_display(&commit.subject)))
            .max()
            .unwrap_or(1)
            .min(12)
            .max(measure_text_width("SUBJECT"));
        (
            15 + layout.reason + layout.files + layout.commits + extra_cols + layout.updated,
            subject,
        )
    } else {
        (
            11 + layout.reason + layout.files + layout.commits + extra_cols,
            0,
        )
    };
    let branch_budget = layout
        .row_width
        .saturating_sub(fixed_width + subject_reserve)
        .max(1);
    layout.branch = layout.branch.min(branch_budget);
    layout
}

fn padded_styled(value: &str, width: usize, style: &Style, color: bool) -> String {
    let clipped = truncate_str(value, width.max(1), "…");
    let padding = " ".repeat(width.saturating_sub(measure_text_width(&clipped)));
    format!("{}{padding}", paint(&clipped, style, color))
}

fn padded_right_styled(value: &str, width: usize, style: &Style, color: bool) -> String {
    let clipped = truncate_str(value, width.max(1), "…");
    let padding = " ".repeat(width.saturating_sub(measure_text_width(&clipped)));
    format!("{padding}{}", paint(&clipped, style, color))
}

pub(super) fn candidate_title(width: usize) -> String {
    truncate_str(
        "Clean candidates ([✔] selected by default):",
        width.max(1),
        "…",
    )
    .into_owned()
}

#[cfg(test)]
pub(super) fn table_header(layout: &TableLayout) -> String {
    table_header_with_color(layout, false)
}

pub(super) fn table_header_with_color(layout: &TableLayout, color: bool) -> String {
    let head = Style::new().dim().bold();
    let mut parts = vec![
        paint("DEL", &head, color),
        padded_styled("BRANCH", layout.branch, &head, color),
        padded_styled("REASON", layout.reason, &head, color),
        padded_styled("FILES", layout.files, &head, color),
        padded_styled("COMMITS", layout.commits, &head, color),
    ];
    if let Some(w) = layout.unpushed {
        parts.push(padded_right_styled("UNPUSHED", w, &head, color));
    }
    if let Some(w) = layout.idle {
        parts.push(padded_right_styled("IDLE", w, &head, color));
    }
    if let Some(w) = layout.pr {
        parts.push(padded_styled("PR", w, &head, color));
    }
    if layout.show_details {
        parts.push(padded_styled("UPDATED", layout.updated, &head, color));
        parts.push(paint("SUBJECT", &head, color));
    }
    let header = parts.join("  ");
    truncate_str(&header, layout.row_width, "…").into_owned()
}

#[cfg(test)]
pub(super) fn worktree_row(
    path: &str,
    branch: Option<&str>,
    ann: &WorktreeAnnotations,
    layout: &TableLayout,
    checked: bool,
) -> String {
    worktree_row_styled(path, branch, ann, layout, checked, false, false)
}

pub(super) fn worktree_row_styled(
    path: &str,
    branch: Option<&str>,
    ann: &WorktreeAnnotations,
    layout: &TableLayout,
    checked: bool,
    cursor: bool,
    color: bool,
) -> String {
    let reason = worktree_reason(path, branch, ann);
    let kept = reason.is_kept() || ann.protected.contains_key(path);

    let mark_raw = if checked { "[✔]" } else { "[ ]" };
    let mark_style = if checked {
        Style::new().red().bold()
    } else {
        Style::new().dim()
    };
    let mark = paint(mark_raw, &mark_style, color);

    let name = display_name(path, branch);
    let visible_name = truncate_str(&name, layout.branch, "…");
    let name_style = if cursor {
        Style::new().cyan().bold()
    } else if kept {
        Style::new().dim()
    } else if branch.is_some() {
        Style::new().bold()
    } else {
        Style::new()
    };
    let styled_name = if color {
        paint(&visible_name, &name_style, true)
    } else if branch.is_some() {
        console::style(&visible_name).bold().to_string()
    } else {
        visible_name.to_string()
    };
    let name_padding = " ".repeat(
        layout
            .branch
            .saturating_sub(measure_text_width(&visible_name)),
    );

    let reason_style = match reason {
        CandidateReason::Merged
        | CandidateReason::MergedPr
        | CandidateReason::ClosedPr
        | CandidateReason::MergeOnly => {
            if kept {
                Style::new().red().dim()
            } else {
                Style::new().red()
            }
        }
        CandidateReason::Stale
        | CandidateReason::Closed
        | CandidateReason::Detached
        | CandidateReason::Unchanged => {
            if kept {
                Style::new().yellow().dim()
            } else {
                Style::new().yellow()
            }
        }
        CandidateReason::OpenPr | CandidateReason::KeepConfigured | CandidateReason::Kept => {
            Style::new().green().dim()
        }
    };

    let files = file_status(path, ann);
    let files_style = if ann.protected.contains_key(path) {
        Style::new().yellow()
    } else if ann.dirty.contains(path) {
        Style::new().yellow().bold()
    } else {
        Style::new().dim()
    };

    let commits = commit_status(path, branch, ann);
    let commits_style = if ann.unique_commits.get(path).is_some_and(|&n| n > 0) {
        if kept {
            Style::new().cyan().dim()
        } else {
            Style::new().cyan()
        }
    } else {
        Style::new().dim()
    };

    let mut parts = vec![
        mark,
        format!("{styled_name}{name_padding}"),
        padded_styled(reason.label(), layout.reason, &reason_style, color),
        padded_styled(files, layout.files, &files_style, color),
        padded_styled(&commits, layout.commits, &commits_style, color),
    ];

    if let Some(w) = layout.unpushed {
        let text = unpushed_status(path, ann);
        let style = if ann.local_only_commits.get(path).is_some_and(|&n| n > 0) {
            Style::new().red().bold()
        } else {
            Style::new().dim()
        };
        parts.push(padded_right_styled(&text, w, &style, color));
    }

    if let Some(w) = layout.idle {
        let text = idle_status(path, ann);
        parts.push(padded_right_styled(&text, w, &Style::new().dim(), color));
    }

    if let Some(w) = layout.pr {
        let text = pr_status(path, ann);
        let style = match ann.prs.get(path).map(|pr| pr.state) {
            Some(PrState::Open) => Style::new().green(),
            Some(PrState::Merged) => Style::new().magenta(),
            Some(PrState::Closed) => Style::new().red(),
            None => Style::new().dim(),
        };
        parts.push(padded_styled(&text, w, &style, color));
    }

    if layout.show_details {
        let (updated, subject) = ann
            .commits
            .get(path)
            .map(|commit| {
                (
                    sanitize_display(&commit.updated),
                    sanitize_display(&commit.subject),
                )
            })
            .unwrap_or_else(|| ("—".to_string(), "—".to_string()));
        let muted = Style::new().dim();
        parts.push(padded_styled(&updated, layout.updated, &muted, color));
        parts.push(paint(&subject, &muted, color));
    }

    let row = parts.join("  ");
    truncate_str(&row, layout.row_width, "…").into_owned()
}

/// Apply subtle full-row background highlight to the active cursor row in color mode.
pub(super) fn highlight_cursor_row(line: &str, width: usize) -> String {
    let mut line = truncate_str(line, width, "…").into_owned();
    let pad = width.saturating_sub(measure_text_width(&line));
    line.push_str(&" ".repeat(pad));
    let bg = "\x1b[48;5;236m";
    let line = line.replace("\x1b[0m", &format!("\x1b[0m{bg}"));
    format!("{bg}{line}\x1b[0m")
}

#[cfg(test)]
mod tests {
    use super::super::{CommitInfo, TestAnnotations};
    use super::*;
    use console::strip_ansi_codes;

    #[test]
    fn worktree_rows_align_decision_columns_by_display_width() {
        let merged_path = "/tmp/worktrees/short";
        let closed_path = "/tmp/worktrees/日本語";
        let items = vec![
            (merged_path.to_string(), Some("short".to_string())),
            (closed_path.to_string(), Some("日本語".to_string())),
        ];
        let mut test_ann = TestAnnotations::default();
        test_ann.dirty.insert(merged_path.to_string());
        test_ann.gone.insert(closed_path.to_string());
        test_ann.commits.insert(
            merged_path.to_string(),
            CommitInfo {
                updated: "4 seconds ago".to_string(),
                subject: "fix short".to_string(),
            },
        );
        test_ann.commits.insert(
            closed_path.to_string(),
            CommitInfo {
                updated: "2 days ago".to_string(),
                subject: "fix wide".to_string(),
            },
        );
        test_ann.unique_commits.insert(closed_path.to_string(), 2);
        let annotations = test_ann.as_ref();
        let layout = table_layout(&items, &annotations, 200);

        let header = table_header(&layout);
        let merged_row = worktree_row(merged_path, Some("short"), &annotations, &layout, false);
        let closed_row = worktree_row(closed_path, Some("日本語"), &annotations, &layout, false);
        let merged = strip_ansi_codes(&merged_row);
        let closed = strip_ansi_codes(&closed_row);

        assert_eq!(
            header,
            "DEL  BRANCH  REASON  FILES  COMMITS   UPDATED        SUBJECT"
        );
        assert_eq!(
            merged,
            "[ ]  short   merged  dirty  merged    4 seconds ago  fix short"
        );
        assert_eq!(
            closed,
            "[ ]  日本語  closed  clean  2 unique  2 days ago     fix wide"
        );

        let narrow_layout = table_layout(&items, &annotations, 50);
        let narrow_header = table_header(&narrow_layout);
        let narrow_row = worktree_row(
            closed_path,
            Some("日本語"),
            &annotations,
            &narrow_layout,
            false,
        );
        assert!(measure_text_width(&narrow_header) <= 50);
        assert!(measure_text_width(&narrow_row) <= 50);
        assert!(strip_ansi_codes(&narrow_row).contains("2 unique"));
    }

    #[test]
    fn unlimited_width_keeps_a_long_branch_name() {
        let path = "/tmp/worktrees/long";
        let branch = format!("feature-{}", "n".repeat(80));
        let items = vec![(path.to_string(), Some(branch.clone()))];
        let mut test_ann = TestAnnotations::default();
        test_ann.commits.insert(
            path.to_string(),
            CommitInfo {
                updated: "1 second ago".to_string(),
                subject: "add feature".to_string(),
            },
        );
        let annotations = test_ann.as_ref();

        let wide = table_layout(&items, &annotations, usize::MAX);
        let wide_row = worktree_row(path, Some(&branch), &annotations, &wide, true);
        let wide_row = strip_ansi_codes(&wide_row);
        assert!(wide_row.contains(&branch), "{wide_row}");
        assert!(!wide_row.contains('…'), "{wide_row}");

        let narrow = table_layout(&items, &annotations, 40);
        let narrow_row = worktree_row(path, Some(&branch), &annotations, &narrow, true);
        let narrow_row = strip_ansi_codes(&narrow_row);
        assert!(!narrow_row.contains(&branch), "{narrow_row}");
        assert!(narrow_row.contains('…'), "{narrow_row}");
    }

    #[test]
    fn cursor_highlight_fills_row_and_resets_cleanly() {
        let row = highlight_cursor_row("  ▸ \x1b[31m[✔]\x1b[0m  feat/x", 40);
        assert!(row.starts_with("\x1b[48;5;236m"));
        assert!(row.ends_with("\x1b[0m"));
        assert_eq!(measure_text_width(&row), 40);
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Table layout & row rendering must never panic, never emit terminal
            /// control sequences from untrusted branch names or commit subjects,
            /// and always stay within `row_width.max(1)` display columns.
            #[test]
            fn table_rendering_is_width_bounded_and_control_safe(
                branch in prop::option::of("[a-zA-Z0-9/_ \\x00-\\x1f日-]{1,30}"),
                subject in "[a-zA-Z0-9 _\\x00-\\x1f\\x7f日]{0,40}",
                updated in "[a-z0-9 ]{1,16}",
                row_width in prop_oneof![0usize..120, Just(usize::MAX)],
                checked in any::<bool>(),
            ) {
                let path = "/tmp/wt/test-item".to_string();
                let items = vec![(path.clone(), branch.clone())];
                let mut test_ann = TestAnnotations::default();
                test_ann.commits.insert(path.clone(), CommitInfo { updated, subject });
                let annotations = test_ann.as_ref();
                let layout = table_layout(&items, &annotations, row_width);
                let header = table_header(&layout);
                let row = worktree_row(&path, branch.as_deref(), &annotations, &layout, checked);
                let plain_row = strip_ansi_codes(&row);

                prop_assert!(
                    !plain_row.chars().any(char::is_control),
                    "control char leaked into table row: {:?}",
                    plain_row
                );
                prop_assert!(
                    measure_text_width(&header) <= layout.row_width,
                    "header exceeded row_width {}: width={} header={:?}",
                    layout.row_width,
                    measure_text_width(&header),
                    header
                );
                prop_assert!(
                    measure_text_width(&plain_row) <= layout.row_width,
                    "row exceeded row_width {}: width={} row={:?}",
                    layout.row_width,
                    measure_text_width(&plain_row),
                    plain_row
                );
            }
        }
    }
}
