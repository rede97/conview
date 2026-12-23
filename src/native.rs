// SPDX-License-Identifier: GPL-3.0-or-later
//! A single in-process console. The producer calls scroll/row/present under
//! the console lock; rendering and console input happen outside both locks.
use crate::{activity::Activity, pages, scrollback::LIMIT};
use cpui::Waker;
use std::collections::VecDeque;
use std::io;
use std::sync::{Mutex, OnceLock};
use winc_pty::Line;
pub use winc_pty::protocol::{Cursor, CursorShape, Modes};

pub trait Console: Sync {
    fn input(&self, bytes: &[u8]) -> io::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
}

#[derive(Default)]
pub struct Surface {
    queue: Mutex<Queue>,
    wake: OnceLock<Waker>,
}

#[derive(Default)]
struct Queue {
    drawing: Vec<Line>,
    pending: VecDeque<Line>,
    clear_pending: bool,
    ready: Vec<Line>,
    history: VecDeque<Line>,
    frame: Option<Frame>,
    next: u64,
}

pub(crate) struct Frame {
    pub cols: u16,
    pub cursor: Cursor,
    pub modes: Modes,
    pub activity: Activity,
    pub next: u64,
    pub cleared: bool,
    pub alert: bool,
}

/// Byte offset, attribute bits, foreground, background and underline color.
pub type StyleRun = (u32, u32, i32, i32, i32);

impl Surface {
    pub(crate) fn bind(&self, wake: Waker) {
        let _ = self.wake.set(wake);
    }

    pub fn clear_scrollback(&self) {
        let mut q = self.queue.lock().unwrap();
        // A completed frame may still be waiting for the UI. Its history
        // remains intact until the frame containing the clear is presented.
        q.pending.clear();
        q.next = 0;
        q.clear_pending = true;
    }

    pub fn scroll(&self, text: &str, wrapped: bool, runs: impl ExactSizeIterator<Item = StyleRun>) {
        let mut q = self.queue.lock().unwrap();
        let mut line = if q.pending.len() == LIMIT {
            q.pending.pop_front().unwrap()
        } else {
            Line::default()
        };
        pages::native_line(&mut line, text, wrapped, runs);
        q.pending.push_back(line);
        q.next += 1;
    }

    pub fn row(
        &self,
        index: u16,
        text: &str,
        wrapped: bool,
        runs: impl ExactSizeIterator<Item = StyleRun>,
    ) {
        let mut q = self.queue.lock().unwrap();
        let index = usize::from(index);
        if q.drawing.len() <= index {
            q.drawing.resize_with(index + 1, Line::default);
        }
        pages::native_line(&mut q.drawing[index], text, wrapped, runs);
    }

    /// Replace any unpainted grid, but retain the scrolls of every completed
    /// frame. Never expose the next batch of rows before its commit.
    pub fn present(
        &self,
        cols: u16,
        rows: u16,
        cursor: Cursor,
        modes: Modes,
        kind: u8,
        percent: u8,
    ) {
        let Ok((activity, _)) = Activity::decode([kind, percent, 0, 0]) else {
            return;
        };
        let mut q = self.queue.lock().unwrap();
        let Queue {
            drawing,
            ready,
            pending,
            clear_pending,
            history,
            frame,
            next,
        } = &mut *q;
        drawing.resize_with(rows.into(), Line::default);
        std::mem::swap(drawing, ready);
        let clear = std::mem::take(clear_pending);
        if clear {
            history.clear();
        }
        let cleared = clear || frame.as_ref().is_some_and(|old| old.cleared);
        let excess = (history.len() + pending.len()).saturating_sub(LIMIT);
        history.drain(..excess);
        history.append(pending);
        let alert = frame
            .as_ref()
            .is_some_and(|old| old.alert || activity.alert(old.activity, false));
        let wake = frame
            .replace(Frame {
                cols,
                cursor,
                modes,
                activity,
                next: *next,
                cleared,
                alert,
            })
            .is_none();
        drop(q);
        if wake && let Some(waker) = self.wake.get() {
            waker.wake();
        }
    }

    pub(crate) fn take(
        &self,
        lines: &mut Vec<Line>,
        history: &mut VecDeque<Line>,
    ) -> Option<Frame> {
        let mut q = self.queue.lock().unwrap();
        let frame = q.frame.take()?;
        std::mem::swap(lines, &mut q.ready);
        std::mem::swap(history, &mut q.history);
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clear_is_atomic_and_survives_coalesced_frames() {
        let surface = Surface::default();
        let mut grid = Vec::new();
        let mut history = VecDeque::new();
        let present = || surface.present(8, 1, Cursor::default(), Modes::default(), 0, 0);
        surface.scroll("old", false, std::iter::empty());
        present();
        surface.clear_scrollback();
        assert!(!surface.take(&mut grid, &mut history).unwrap().cleared);
        assert_eq!(history.pop_front().unwrap().text, "old");
        surface.scroll("discard", false, std::iter::empty());
        present();
        surface.clear_scrollback();
        surface.scroll("new", false, std::iter::empty());
        present();
        present();
        let frame = surface.take(&mut grid, &mut history).unwrap();
        assert!(frame.cleared);
        assert_eq!(frame.next, 1);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, "new");
    }

    #[test]
    fn a_partial_frame_cannot_move_the_history_seam() {
        let surface = Surface::default();
        let mut grid = Vec::new();
        let mut history = VecDeque::new();
        for text in ["one", "two"] {
            surface.scroll(text, false, std::iter::empty());
            surface.row(0, text, false, std::iter::empty());
            surface.present(8, 1, Cursor::default(), Modes::default(), 1, 42);
        }
        surface.scroll("late", false, std::iter::empty());
        surface.row(0, "incomplete", false, std::iter::empty());
        let frame = surface.take(&mut grid, &mut history).unwrap();
        assert_eq!(frame.next, 2);
        assert_eq!(grid[0].text, "two");
        assert_eq!(
            history.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert!(surface.take(&mut grid, &mut history).is_none());
    }
}
