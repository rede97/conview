use cpui::Rect;
use std::ops::Range;
use winc_pty::width::cells;

#[derive(Default)]
pub struct Composition {
    pub text: String,
    /// Conversion segment in terminal cells, or an empty range at the caret.
    pub selected: Range<usize>,
    origin: (f32, f32),
    cursor_bytes: Range<usize>,
    columns: usize,
    bounds: Rect,
    caret: Rect,
}

impl Composition {
    pub fn update(
        &mut self,
        text: &str,
        cursor: Option<Range<usize>>,
        anchor: Rect,
        grid: Rect,
        cell_width: f32,
    ) -> bool {
        if text.is_empty() {
            let active = !self.text.is_empty();
            if active {
                self.clear();
            }
            return active;
        }
        if self.text.is_empty() {
            // Pin the original grid cell, not the live PTY cursor or the position
            // temporarily clamped by a smaller window. The cursor may be wide.
            self.origin = (
                ((anchor.x - grid.x) / cell_width).round(),
                ((anchor.y - grid.y) / anchor.h).round(),
            );
        }

        let mut changed = self.text != text;
        if changed {
            text.clone_into(&mut self.text);
        }
        let cursor = cursor.unwrap_or(text.len()..text.len());
        if changed || self.cursor_bytes != cursor {
            // Measure the entire string together: a variation selector can
            // change the cell width of the character before a byte boundary.
            let (mut byte, mut col) = (0, 0);
            let mut selected = 0..0;
            for (ch, width) in cells(text) {
                byte += ch.len_utf8();
                col += width;
                if byte <= cursor.start {
                    selected.start = col;
                }
                if byte <= cursor.end {
                    selected.end = col;
                }
            }
            changed |= self.selected != selected;
            self.selected = selected;
            self.cursor_bytes = cursor;
            self.columns = col;
        }

        let width = self.columns.max(1) as f32 * cell_width;
        let before = self.selected.start as f32 * cell_width;
        let x = if width <= grid.w {
            (grid.x + self.origin.0 * cell_width).min(grid.right() - width)
        } else {
            // Scroll a long preedit just enough to show the conversion segment,
            // prioritizing its start (the IME caret) if it too is wider than the grid.
            let end = self.selected.end as f32 * cell_width;
            grid.x - (end - grid.w).max(0.).min(before)
        };
        let y = (grid.y + self.origin.1 * anchor.h)
            .min(grid.bottom() - anchor.h)
            .max(grid.y);
        let bounds = Rect::new(x, y, width, anchor.h);
        let caret = Rect::new(
            (x + before).min(grid.right() - 1.).max(grid.x),
            y,
            grid.w.min(1.),
            grid.h.min(anchor.h),
        );
        changed |= self.bounds != bounds || self.caret != caret;
        self.bounds = bounds;
        self.caret = caret;
        changed
    }

    pub fn caret(&self) -> Rect {
        self.caret
    }

    /// Full text extent, before clipping to the grid. Selection offsets are
    /// relative to this origin even when the start of the text is offscreen.
    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.selected = 0..0;
        self.bounds = Rect::default();
        self.caret = Rect::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_follow_wide_and_combining_cells() {
        let mut ime = Composition::default();
        let grid = Rect::new(10., 10., 100., 60.);
        let at = Rect::new(20., 30., 20., 20.);
        let text = "e\u{301}界a";
        assert!(ime.update(text, Some(3..6), at, grid, 10.));
        assert_eq!(ime.selected, 1..3);
        assert_eq!(ime.bounds(), Rect::new(20., 30., 40., 20.));
        assert_eq!(ime.caret(), Rect::new(30., 30., 1., 20.));
        assert!(ime.update(text, Some(3..3), at, grid, 10.));
        assert_eq!(ime.selected, 1..1);
        assert!(ime.update(text, None, at, grid, 10.));
        assert_eq!(ime.selected, 4..4);
        assert_eq!(ime.caret().x, 60.);
    }

    #[test]
    fn redraws_and_temporary_resize_do_not_move_the_anchor() {
        let mut ime = Composition::default();
        let grid = Rect::new(10., 10., 100., 60.);
        let at = Rect::new(80., 50., 10., 20.);
        let moved = Rect::new(10., 10., 10., 20.);
        assert!(ime.update("ab", None, at, grid, 10.));
        assert!(!ime.update("ab", None, moved, grid, 10.));
        let small = Rect::new(10., 10., 40., 20.);
        assert!(ime.update("ab", None, moved, small, 10.));
        assert_eq!(ime.bounds(), Rect::new(30., 10., 20., 20.));
        assert_eq!(ime.caret().right(), small.right());
        assert!(ime.update("ab", None, moved, grid, 10.));
        assert_eq!(ime.bounds(), Rect::new(80., 50., 20., 20.));
        assert!(ime.update("", None, moved, grid, 10.));
        assert!(!ime.update("", None, moved, grid, 10.));
        assert!(ime.update("ab", None, moved, grid, 10.));
        assert_eq!(ime.bounds().x, moved.x);
        assert_eq!(ime.bounds().y, moved.y);
    }

    #[test]
    fn long_preedit_scrolls_with_the_conversion_segment() {
        let mut ime = Composition::default();
        let grid = Rect::new(10., 10., 30., 20.);
        let at = Rect::new(30., 10., 10., 20.);
        let text = "abcd界ef";
        ime.update(text, Some(4..7), at, grid, 10.);
        assert_eq!(ime.selected, 4..6);
        assert_eq!(ime.bounds(), Rect::new(-20., 10., 80., 20.));
        assert_eq!(ime.caret().x, 20.);
        ime.update(text, Some(1..8), at, grid, 10.);
        assert_eq!(ime.caret().x, grid.x);
        ime.update(text, None, at, grid, 10.);
        assert_eq!(ime.bounds().right(), grid.right());
        assert_eq!(ime.caret().right(), grid.right());
    }
}
