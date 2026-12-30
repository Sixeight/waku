use console::{truncate_str, Style, Term};

use super::table::{
    candidate_title, display_name, highlight_cursor_row, paint, table_header_with_color,
    table_layout, worktree_row_styled,
};
use super::WorktreeAnnotations;

#[derive(Default)]
pub(super) struct Search {
    pub(super) query: String,
    pub(super) editing: bool,
}

pub(super) fn matching_indices(items: &[(String, Option<String>)], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    let query = query.to_lowercase();
    items
        .iter()
        .enumerate()
        .filter_map(|(index, (path, branch))| {
            display_name(path, branch.as_deref())
                .to_lowercase()
                .contains(&query)
                .then_some(index)
        })
        .collect()
}

pub(super) struct SelectorDisplay {
    terminal_size: (u16, u16),
    start: usize,
    capacity: usize,
    color: bool,
    title: String,
    header: String,
    /// Pre-rendered rows per item: [unchecked_normal, checked_normal, unchecked_cursor, checked_cursor]
    rows: Vec<[String; 4]>,
    last_frame: Vec<String>,
}

pub(super) struct SelectorUpdate<'a> {
    pub(super) visible: &'a [usize],
    pub(super) checked: &'a [bool],
    pub(super) cursor: usize,
    pub(super) selected_count: usize,
    pub(super) search: &'a Search,
}

impl SelectorDisplay {
    pub(super) fn new(
        term: &Term,
        items: &[(String, Option<String>)],
        ann: &WorktreeAnnotations,
        visible_len: usize,
        cursor: usize,
    ) -> Self {
        let color = console::colors_enabled_stderr();
        Self::build(term.size(), items, ann, visible_len, cursor, 0, color)
    }

    fn build(
        terminal_size: (u16, u16),
        items: &[(String, Option<String>)],
        ann: &WorktreeAnnotations,
        visible_len: usize,
        cursor: usize,
        previous_start: usize,
        color: bool,
    ) -> Self {
        let row_width = usize::from(terminal_size.1).saturating_sub(4);
        let layout = table_layout(items, ann, row_width);
        let capacity = viewport_capacity(usize::from(terminal_size.0));
        let start = viewport_start(visible_len, cursor, capacity, previous_start);
        let rows = items
            .iter()
            .map(|(path, branch)| {
                let b = branch.as_deref();
                [
                    worktree_row_styled(path, b, ann, &layout, false, false, color),
                    worktree_row_styled(path, b, ann, &layout, true, false, color),
                    worktree_row_styled(path, b, ann, &layout, false, true, color),
                    worktree_row_styled(path, b, ann, &layout, true, true, color),
                ]
            })
            .collect();
        Self {
            terminal_size,
            start,
            capacity,
            color,
            title: paint(
                &candidate_title(layout.row_width),
                &Style::new().bold(),
                color,
            ),
            header: table_header_with_color(&layout, color),
            rows,
            last_frame: Vec::new(),
        }
    }

    fn visible_end(&self, visible_len: usize) -> usize {
        (self.start + self.capacity).min(visible_len)
    }

    pub(super) fn line_count(&self) -> usize {
        self.last_frame.len()
    }

    fn candidate_line(&self, item_index: usize, checked: bool, is_cursor: bool) -> String {
        let slot = usize::from(checked) + if is_cursor { 2 } else { 0 };
        let row = &self.rows[item_index][slot];
        if is_cursor {
            let marker = paint("▸", &Style::new().cyan().bold(), self.color);
            let line = format!("  {marker} {row}");
            if self.color {
                highlight_cursor_row(
                    &line,
                    usize::from(self.terminal_size.1).saturating_sub(1).max(1),
                )
            } else {
                line
            }
        } else {
            format!("    {row}")
        }
    }

    fn footer(
        &self,
        visible_len: usize,
        total_len: usize,
        selected_count: usize,
        cursor: usize,
        search: &Search,
    ) -> String {
        let position = if visible_len == 0 {
            "no matches".to_string()
        } else if cursor == visible_len {
            "run".to_string()
        } else {
            format!("{}/{}", cursor + 1, visible_len)
        };
        let shown = if visible_len != total_len || !search.query.is_empty() {
            format!(" · {visible_len}/{total_len} shown")
        } else {
            String::new()
        };
        let summary = format!(
            "{position}{shown} · {selected_count} selected · / search · G run · d/l/s inspect"
        );
        let footer = if cursor == visible_len && visible_len > 0 {
            format!(
                "  {} {}",
                paint("▸", &Style::new().cyan().bold(), self.color),
                paint(&summary, &Style::new().bold(), self.color)
            )
        } else {
            format!("    {}", paint(&summary, &Style::new().dim(), self.color))
        };
        truncate_str(&footer, usize::from(self.terminal_size.1).max(1), "…").into_owned()
    }

    fn search_line(&self, search: &Search) -> Option<String> {
        if search.editing {
            let text = format!("  /{}█  Enter done · Esc clear", search.query);
            Some(truncate_str(&text, usize::from(self.terminal_size.1).max(1), "…").into_owned())
        } else if !search.query.is_empty() {
            let text = format!("  /{}  / edit · Esc clear", search.query);
            Some(paint(
                &truncate_str(&text, usize::from(self.terminal_size.1).max(1), "…"),
                &Style::new().dim(),
                self.color,
            ))
        } else {
            None
        }
    }

    fn render_frame(&self, update: &SelectorUpdate<'_>) -> Vec<String> {
        let visible_len = update.visible.len();
        let total_len = self.rows.len();
        if self.capacity == 0 {
            return vec![self.footer(
                visible_len,
                total_len,
                update.selected_count,
                update.cursor,
                update.search,
            )];
        }
        let mut lines = Vec::with_capacity(self.visible_end(visible_len) - self.start + 4);
        lines.push(self.title.clone());
        lines.push(format!("    {}", self.header));
        for (pos, &item_index) in update
            .visible
            .iter()
            .enumerate()
            .take(self.visible_end(visible_len))
            .skip(self.start)
        {
            lines.push(self.candidate_line(
                item_index,
                update.checked[item_index],
                update.cursor == pos,
            ));
        }
        lines.push(self.footer(
            visible_len,
            total_len,
            update.selected_count,
            update.cursor,
            update.search,
        ));
        if let Some(search_line) = self.search_line(update.search) {
            lines.push(search_line);
        }
        lines
    }

    pub(super) fn draw(&mut self, term: &Term, update: &SelectorUpdate<'_>) -> std::io::Result<()> {
        let frame = self.render_frame(update);
        for line in &frame {
            term.write_line(line)?;
        }
        self.last_frame = frame;
        Ok(())
    }

    pub(super) fn update(
        &mut self,
        term: &Term,
        items: &[(String, Option<String>)],
        ann: &WorktreeAnnotations,
        update: &SelectorUpdate<'_>,
    ) -> std::io::Result<()> {
        let terminal_size = term.size();
        let search_rows = usize::from(update.search.editing || !update.search.query.is_empty());
        let capacity = viewport_capacity(usize::from(terminal_size.0).saturating_sub(search_rows));
        let start = viewport_start(update.visible.len(), update.cursor, capacity, self.start);

        if terminal_size != self.terminal_size {
            term.clear_last_lines(self.line_count())?;
            *self = Self::build(
                terminal_size,
                items,
                ann,
                update.visible.len(),
                update.cursor,
                start,
                self.color,
            );
            self.capacity = capacity;
            self.start = start;
            return self.draw(term, update);
        }

        self.capacity = capacity;
        self.start = start;
        let next_frame = self.render_frame(update);

        if next_frame.len() != self.last_frame.len() {
            term.clear_last_lines(self.line_count())?;
            for line in &next_frame {
                term.write_line(line)?;
            }
            self.last_frame = next_frame;
            return Ok(());
        }

        // Flicker-free differential redraw of changed rows only.
        let diff = redraw_changed_lines(&self.last_frame, &next_frame);
        if !diff.is_empty() {
            term.write_str(&diff)?;
        }
        self.last_frame = next_frame;
        Ok(())
    }
}

fn redraw_changed_lines(previous: &[String], next: &[String]) -> String {
    if previous == next || previous.is_empty() {
        return String::new();
    }
    let mut output = format!("\x1b[{}A", previous.len());
    for (before, after) in previous.iter().zip(next) {
        if before == after {
            output.push_str("\x1b[1B");
        } else {
            output.push('\r');
            output.push_str(after);
            output.push_str("\x1b[0K\r\n");
        }
    }
    output
}

fn viewport_capacity(terminal_rows: usize) -> usize {
    terminal_rows.saturating_sub(4)
}

fn viewport_start(
    item_count: usize,
    cursor: usize,
    capacity: usize,
    previous_start: usize,
) -> usize {
    if capacity == 0 {
        return item_count;
    }
    let last_start = item_count.saturating_sub(capacity);
    let previous_start = previous_start.min(last_start);
    if cursor >= item_count {
        last_start
    } else if cursor < previous_start {
        cursor
    } else if cursor >= previous_start + capacity {
        (cursor + 1).saturating_sub(capacity).min(last_start)
    } else {
        previous_start
    }
}

#[cfg(test)]
mod tests {
    use console::strip_ansi_codes;

    use super::super::TestAnnotations;
    use super::*;

    #[test]
    fn viewport_stays_bounded_and_follows_cursor() {
        assert_eq!(viewport_start(100, 100, 10, 0), 90);
        assert_eq!(viewport_start(100, 99, 10, 90), 90);
        assert_eq!(viewport_start(100, 89, 10, 90), 89);
        assert_eq!(viewport_start(100, 90, 10, 89), 89);
        assert_eq!(viewport_start(100, 99, 10, 89), 90);
    }

    #[test]
    fn viewport_uses_available_terminal_rows() {
        assert_eq!(viewport_capacity(24), 20);
        assert_eq!(viewport_capacity(5), 1);
        assert_eq!(viewport_capacity(4), 0);
        assert_eq!(viewport_capacity(2), 0);
    }

    #[test]
    fn search_filters_names_preserving_indices() {
        let items = vec![
            ("/tmp/wt/a".into(), Some("feature/alpha".into())),
            ("/tmp/wt/b".into(), Some("bug/beta".into())),
            ("/tmp/wt/c".into(), Some("feature/gamma".into())),
        ];
        assert_eq!(matching_indices(&items, "FEATURE"), vec![0, 2]);
        assert_eq!(matching_indices(&items, "beta"), vec![1]);
        assert!(matching_indices(&items, "missing").is_empty());
        assert_eq!(matching_indices(&items, ""), vec![0, 1, 2]);
    }

    #[test]
    fn redraws_only_changed_rows() {
        let prev = vec!["a".into(), "b".into(), "c".into()];
        let next = vec!["a".into(), "B".into(), "c".into()];
        assert_eq!(
            redraw_changed_lines(&prev, &next),
            "\x1b[3A\x1b[1B\rB\x1b[0K\r\n\x1b[1B"
        );
        assert_eq!(redraw_changed_lines(&next, &next), "");
    }

    #[test]
    fn display_bounds_rows_and_summarizes_selection() {
        let items: Vec<_> = (0..100)
            .map(|index| {
                (
                    format!("/tmp/worktrees/branch-{index}"),
                    Some(format!("branch-{index}")),
                )
            })
            .collect();
        let test_ann = TestAnnotations::default();
        let annotations = test_ann.as_ref();
        let display = SelectorDisplay::build((12, 80), &items, &annotations, 100, 100, 0, false);

        assert_eq!(display.start, 92);
        assert_eq!(display.visible_end(100), 100);
        let search = Search::default();
        assert!(strip_ansi_codes(&display.footer(100, 100, 2, 99, &search))
            .contains("100/100 · 2 selected"));
        assert!(strip_ansi_codes(&display.footer(100, 100, 2, 100, &search))
            .contains("▸ run · 2 selected"));

        let filtered = Search {
            query: "missing".into(),
            editing: false,
        };
        let footer_raw = display.footer(0, 100, 2, 0, &filtered);
        let footer = strip_ansi_codes(&footer_raw);
        assert!(footer.contains("no matches"), "{footer}");
        assert!(footer.contains("2 selected"), "{footer}");
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Mirrors `WakuFormal.Viewport` theorems across arbitrary dimensions.
            #[test]
            fn viewport_invariants_hold(
                terminal_rows in 0usize..200,
                item_count in 0usize..200,
                cursor_raw in 0usize..220,
                previous_start in 0usize..220,
            ) {
                let cursor = cursor_raw.min(item_count);
                let cap = viewport_capacity(terminal_rows);
                let start = viewport_start(item_count, cursor, cap, previous_start);
                let visible_end = (start + cap).min(item_count);
                let line_count = if cap == 0 { 1 } else { visible_end - start + 3 };

                prop_assert!(start <= item_count);
                prop_assert!(line_count >= 1);
                if cap > 0 {
                    prop_assert!(start <= item_count.saturating_sub(cap));
                    if cursor < item_count {
                        prop_assert!(start <= cursor && cursor < visible_end);
                        let line = cursor - start + 2;
                        prop_assert!(line < line_count);
                    } else {
                        prop_assert_eq!(visible_end, item_count);
                    }
                }
            }
        }
    }
}
