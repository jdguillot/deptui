//! Mouse drag-to-copy: which panes can be copied from, the in-flight
//! selection, and the terminal-style text extraction over the frame's
//! captured cell grid.

use ratatui::layout::Rect;

/// Panes whose rendered cells can be drag-selected and copied. The
/// selection works on the frame's actual cell grid (captured by
/// `ui::draw`), so what you see highlighted is byte-for-byte what
/// lands on the clipboard — wrap, badges, and all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyPane {
    JobLog,
    AgentWatches,
    AgentTail,
}

/// An in-progress mouse drag selection, in absolute screen coords.
#[derive(Debug, Clone)]
pub struct CopySel {
    pub pane: CopyPane,
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
    /// Becomes true on the first drag movement; a plain click never
    /// copies (it keeps its focus/select meaning).
    pub dragged: bool,
}

/// Terminal-style linear extraction from a captured cell grid:
/// first row from the anchor column, last row to the cursor column,
/// full rows between, trailing whitespace trimmed per row.
pub fn extract_copy_text(rect: Rect, rows: &[Vec<String>], a: (u16, u16), b: (u16, u16)) -> String {
    let clamp = |(x, y): (u16, u16)| {
        (
            x.clamp(rect.x, rect.x + rect.width.saturating_sub(1)),
            y.clamp(rect.y, rect.y + rect.height.saturating_sub(1)),
        )
    };
    let (a, b) = (clamp(a), clamp(b));
    let (start, end) = if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    };
    let mut out = Vec::new();
    for y in start.1..=end.1 {
        let Some(row) = rows.get((y - rect.y) as usize) else {
            continue;
        };
        let from = if y == start.1 {
            (start.0 - rect.x) as usize
        } else {
            0
        };
        let to = if y == end.1 {
            (end.0 - rect.x) as usize + 1
        } else {
            row.len()
        };
        let line: String = row
            .get(from..to.min(row.len()))
            .unwrap_or_default()
            .concat();
        out.push(line.trim_end().to_string());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_copy_text_is_terminal_style() {
        let rect = Rect {
            x: 2,
            y: 1,
            width: 6,
            height: 3,
        };
        let cell = |s: &str| s.chars().map(|c| c.to_string()).collect::<Vec<_>>();
        let rows = vec![cell("abcde "), cell("fghij "), cell("klmno ")];
        // Mid-first-row through mid-last-row: tail of row 1, all of
        // row 2, head of row 3; trailing whitespace trimmed.
        let text = extract_copy_text(rect, &rows, (4, 1), (3, 3));
        assert_eq!(text, "cde\nfghij\nkl");
        // Reversed drag direction gives the same text.
        assert_eq!(extract_copy_text(rect, &rows, (3, 3), (4, 1)), text);
        // Single-row slice, cursor clamped into the rect.
        assert_eq!(extract_copy_text(rect, &rows, (2, 2), (99, 2)), "fghij");
    }
}
