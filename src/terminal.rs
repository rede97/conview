use cpui::Waker;
use openconsole_protocol::pipe;
use std::fs::File;
use std::io;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use winc_pty::protocol::{Cursor, Modes, Size};
use winc_pty::{Event, Line};

use crate::render::THEME;

const SCROLLBACK: usize = 128;
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

pub struct Screen {
    term: winc_pty::Terminal,
    lines: Vec<Line>,
    history: (u64, u64),
    scrolled: Vec<Line>,
    deadline: Option<Instant>,
    pub revision: u64,
    // Output changes invalidate search; only renumbering invalidates absolute selections.
    pub content_revision: u64,
    pub epoch: u64,
    pub closed: bool,
    pub modes: Modes,
    pub keyboard: u8,
    pub cursor: Cursor,
    pub offset: usize,
}

impl Screen {
    fn new(size: Size) -> Self {
        let mut term = winc_pty::Terminal::new(size.cols.into(), size.rows.into(), SCROLLBACK);
        term.set_theme(Some(THEME));
        term.resize(size); // Also supplies the pixel dimensions for window queries.
        let mut screen = Self {
            term,
            lines: Vec::new(),
            history: (0, 0),
            scrolled: Vec::new(),
            deadline: None,
            revision: 0,
            content_revision: 0,
            epoch: 0,
            closed: false,
            modes: Modes::default(),
            keyboard: 0,
            cursor: Cursor::default(),
            offset: 0,
        };
        screen.publish();
        screen
    }

    pub fn resize(&mut self, size: Size) {
        let reflow =
            self.term.cols() != size.cols as usize || self.term.rows() != size.rows as usize;
        self.term.resize(size);
        if reflow {
            // The painter needs the new row count even during synchronized output.
            self.publish();
        } else {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn line(&self, row: usize) -> &Line {
        if row < self.offset {
            &self.scrolled[row]
        } else {
            &self.lines[row - self.offset]
        }
    }

    pub fn top(&self) -> u64 {
        self.history.1 - self.offset as u64
    }

    pub fn range(&self) -> std::ops::Range<u64> {
        let (first, end) = self.history;
        let start = if self.modes.has(Modes::ALT_SCREEN) {
            end
        } else {
            first
        };
        start..end + self.lines.len() as u64
    }

    pub fn visit(&self, rows: std::ops::Range<u64>, mut visit: impl FnMut(u64, &Line)) {
        let available = self.range();
        let start = rows.start.max(available.start);
        let end = rows.end.min(available.end);
        let live = self.history.1;
        if start < end.min(live) && !self.term.renumbered() {
            let (actual, lines) = self.term.history(start, end.min(live));
            for (row, line) in (actual..).zip(&lines) {
                visit(row, line);
            }
        }
        for row in start.max(live)..end {
            visit(row, &self.lines[(row - live) as usize]);
        }
    }

    pub fn scroll(&mut self, delta: i32) {
        let old = self.offset;
        let top = self.top().saturating_add_signed(-i64::from(delta));
        self.viewport(self.history, top, false);
        if self.offset != old {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn bottom(&mut self) {
        self.scroll(-(self.offset as i32));
    }

    // Winc owns scrollback. Only request the visible part, and keep its absolute
    // position while new output scrolls the live screen underneath it.
    fn viewport(&mut self, history: (u64, u64), top: u64, reset: bool) {
        let (first, end) = history;
        let top = if self.modes.has(Modes::ALT_SCREEN) {
            end
        } else {
            top.clamp(first, end)
        };
        let offset = (end - top) as usize;
        let count = offset.min(self.lines.len());
        if count == 0 {
            self.scrolled.clear();
        } else if reset || self.top() != top || self.scrolled.len() != count {
            let (actual, lines) = self.term.history(top, top + count as u64);
            if actual != top {
                // A still-unpublished sync frame evicted the requested line.
                // Leave the last complete view in place until it is published.
                return;
            }
            self.scrolled = lines;
        }
        self.offset = offset;
        self.history = history;
    }

    fn publish(&mut self) {
        self.deadline = None;
        let Some(frame) = self.term.take_frame() else {
            return;
        };
        if frame.full || self.modes.has(Modes::ALT_SCREEN) != frame.modes.has(Modes::ALT_SCREEN) {
            self.epoch = self.epoch.wrapping_add(1);
        }
        if frame.full
            || !frame.lines.is_empty()
            || self.history != frame.history
            || frame.scroll != 0
        {
            self.content_revision = self.content_revision.wrapping_add(1);
        }
        // Even a height-only resize can replace all rows without setting full.
        self.lines.resize_with(frame.rows.into(), Line::default);
        self.lines.rotate_left(frame.scroll.into());
        for (row, line) in frame.lines {
            self.lines[usize::from(row)] = line;
        }
        self.cursor = frame.cursor;
        self.modes = frame.modes;
        self.keyboard = frame.keyboard;
        let top = if self.offset == 0 {
            frame.history.1
        } else {
            self.top()
        };
        self.viewport(frame.history, top, frame.full);
        self.revision = self.revision.wrapping_add(1);
    }

    fn flush(&mut self, now: Instant) -> Option<Duration> {
        if self.term.syncing() && !self.closed {
            let deadline = *self.deadline.get_or_insert(now + SYNC_TIMEOUT);
            if now < deadline {
                return Some(deadline - now);
            }
        }
        self.publish();
        None
    }
}

// Winc's emulator is not Send. Only the blocking read lives on the worker;
// a fixed pool bounds both queued output and the work per UI turn.
const BUFFERS: usize = 4;
const CHUNK: usize = 16 * 1024;
type Buffer = Box<[u8; CHUNK]>;

pub struct Terminal {
    pub screen: Screen,
    pub stream: Arc<File>,
    output: mpsc::Receiver<(Buffer, usize)>,
    recycle: mpsc::SyncSender<Buffer>,
}

impl Terminal {
    pub fn open(file: File, size: Size, waker: Waker) -> io::Result<Self> {
        let stream = Arc::new(file);
        let reader = stream.clone();
        let (recycle, free) = mpsc::sync_channel::<Buffer>(BUFFERS);
        let (send, output) = mpsc::sync_channel(BUFFERS);
        for _ in 0..BUFFERS {
            recycle.send(Box::new([0; CHUNK])).unwrap();
        }
        std::thread::Builder::new()
            .name("vt".into())
            .spawn(move || {
                for mut buf in free {
                    let Ok(n @ 1..) = pipe::read(&reader, &mut buf[..], u32::MAX) else {
                        break;
                    };
                    if send.send((buf, n)).is_err() {
                        return;
                    }
                    waker.wake();
                }
                drop(send);
                waker.wake();
            })?;
        Ok(Self {
            screen: Screen::new(size),
            stream,
            output,
            recycle,
        })
    }

    pub fn update(&mut self) -> io::Result<Option<Duration>> {
        let screen = &mut self.screen;
        let mut received = false;
        for _ in 0..BUFFERS {
            match self.output.try_recv() {
                Ok((buf, n)) => {
                    screen.term.feed(&buf[..n]);
                    let _ = self.recycle.send(buf);
                    received = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    screen.closed = true;
                    break;
                }
            }
        }
        if received {
            // Ignore side effects, including OSC 52. Taking command blocks lets
            // Winc retire metadata for prompts that have left scrollback.
            let events = screen.term.take_events();
            if events.iter().any(|e| matches!(e, Event::Command(_))) {
                let _ = screen.term.take_blocks();
            }
            // Queries must not wait for the end of a synchronized frame.
            let responses = screen.term.take_responses();
            if !responses.is_empty() && !screen.closed {
                pipe::write_all(&self.stream, &responses, 1000)?;
            }
        } else if screen.deadline.is_none() {
            return Ok(None);
        }
        Ok(screen.flush(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(rows: u16) -> Size {
        Size {
            cols: 8,
            rows,
            width: 80,
            height: rows * 16,
        }
    }

    #[test]
    fn local_commands_and_preedit_never_type_into_the_shell() {
        use crate::{controls::Controls, input, render::Layout};
        use cpui::{App, Context, Font, Key, Offscreen, Shortcut, Sizing, Theme, Ui};

        struct Client {
            screen: Option<Screen>,
            controls: Controls,
            sent: Vec<u8>,
        }
        impl App for Client {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let layout = Layout::new(ui, Font::mono(16.));
                let screen = self.screen.get_or_insert_with(|| {
                    let mut screen = Screen::new(layout.size);
                    screen.term.feed("first hit\r\n界e\u{301}".as_bytes());
                    for _ in 0..layout.size.rows {
                        screen.term.feed(b"\r\n");
                    }
                    screen.term.feed(b"last hit");
                    screen.publish();
                    screen
                });
                let area = ui
                    .custom_area(0, Sizing::FILL, Sizing::FILL)
                    .keys(input::KEYS)
                    .ime()
                    .response();
                self.controls
                    .update(ui, &area, layout, screen, &mut self.sent);
            }
        }
        let mut client = Client {
            screen: None,
            controls: Controls::default(),
            sent: Vec::new(),
        };
        let mut target = Offscreen::new(640., 340., 1.).unwrap();
        let mut ctx = Context::new(Theme::dark());
        for _ in 0..3 {
            ctx.frame(&mut target, &mut client);
        }
        ctx.input.push_shortcut(Shortcut::command('a').shift());
        ctx.frame(&mut target, &mut client);
        ctx.input.push_shortcut(Shortcut::command('c'));
        let copied = ctx.frame(&mut target, &mut client).clipboard.unwrap();
        assert!(copied.starts_with("first hit\r\n界e\u{301}\r\n") && copied.ends_with("last hit"));
        ctx.input.push_shortcut(Shortcut::command('f').shift());
        for _ in 0..3 {
            ctx.frame(&mut target, &mut client);
        }
        ctx.input.text.push_str("HIT");
        ctx.frame(&mut target, &mut client);
        ctx.input.push_shortcut(Shortcut::new(Key::Enter));
        ctx.frame(&mut target, &mut client);
        assert!(client.screen.as_ref().unwrap().offset > 0);
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        for _ in 0..2 {
            ctx.frame(&mut target, &mut client);
        }
        ctx.input.preedit = "ni".into();
        let ime = ctx.frame(&mut target, &mut client);
        assert!(ime.ime_area.is_some());
        assert_eq!(client.controls.ime.text, "ni");
        assert_eq!(client.screen.as_ref().unwrap().offset, 0);
        assert!(client.sent.is_empty(), "{:?}", client.sent);
        ctx.input.preedit.clear();
        ctx.input.text.push('你');
        ctx.frame(&mut target, &mut client);
        ctx.input.push_shortcut(Shortcut::command('c'));
        ctx.frame(&mut target, &mut client);
        assert_eq!(client.sent, "你\x03".as_bytes());
    }

    #[test]
    fn split_sync_frame_publishes_text_and_cursor_together() {
        let mut screen = Screen::new(size(2));
        let now = Instant::now();
        screen.term.feed(b"old");
        screen.flush(now);
        screen.term.feed(b"\x1b[?2026h\rnew\xe7");
        assert_eq!(screen.flush(now), Some(SYNC_TIMEOUT));
        assert_eq!(screen.line(0).text, "old");
        screen.term.feed(b"\x95\x8c\x1b[?25l\x1b[?2026");
        screen.flush(now);
        assert_eq!(screen.line(0).text, "old");
        assert!(screen.cursor.visible);
        screen.term.feed(b"l");
        assert_eq!(screen.flush(now), None);
        assert_eq!(screen.line(0).text, "new界");
        assert!(!screen.cursor.visible);
    }

    #[test]
    fn unfinished_sync_expires_without_another_read() {
        let mut screen = Screen::new(size(2));
        let now = Instant::now();
        screen.term.feed(b"\x1b[?2026ha");
        screen.flush(now);
        screen.term.feed(b"b");
        screen.flush(now + SYNC_TIMEOUT / 2);
        assert_eq!(screen.line(0).text, "");
        assert_eq!(screen.flush(now + SYNC_TIMEOUT), None);
        assert_eq!(screen.line(0).text, "ab");
    }

    #[test]
    fn scroll_deltas_keep_the_view_anchored_until_history_is_cleared() {
        let mut screen = Screen::new(size(3));
        screen.term.feed(b"a\r\nb\r\nc");
        screen.publish();
        screen.term.feed(b"\r\nd");
        screen.publish();
        assert_eq!(screen.line(0).text, "b");
        screen.scroll(1);
        assert_eq!(screen.line(0).text, "a");
        assert_eq!(screen.line(2).text, "c");
        screen.term.feed(b"\r\ne");
        screen.publish();
        assert_eq!(screen.line(0).text, "a");
        assert_eq!(screen.line(2).text, "c");
        screen.resize(size(4));
        assert_eq!(screen.line(3).text, "d");
        screen.term.feed(b"\x1b[3J");
        screen.publish();
        assert_eq!(screen.offset, 0);
        assert_eq!(screen.line(0).text, "b");
        assert_eq!(screen.line(3).text, "e");
    }

    #[test]
    fn a_scrolled_view_follows_the_oldest_retained_line_on_eviction() {
        let mut screen = Screen::new(size(2));
        for i in 0..129 {
            screen.term.feed(format!("{i}\r\n").as_bytes());
        }
        screen.term.feed(b"129");
        screen.publish();
        screen.scroll(i32::MAX);
        assert_eq!(screen.line(0).text, "0");
        screen.term.feed(b"\r\n130\r\n131");
        screen.publish();
        assert_eq!(screen.line(0).text, "2");
        assert_eq!(screen.line(1).text, "3");
        screen.scroll(i32::MIN);
        assert_eq!(screen.line(0).text, "130");
        assert_eq!(screen.line(1).text, "131");
    }

    #[test]
    fn width_reflow_replaces_cached_history_at_the_same_line_number() {
        let mut screen = Screen::new(size(2));
        screen.term.feed(b"abcdefgh\r\nij\r\nkl");
        screen.publish();
        screen.scroll(1);
        assert_eq!(screen.line(0).text, "abcdefgh");
        screen.resize(Size {
            cols: 4,
            width: 40,
            ..size(2)
        });
        assert_eq!(screen.line(0).text, "abcd");
        assert_eq!(screen.line(1).text, "efgh");
        screen.bottom();
        assert_eq!(screen.line(1).text, "kl");
    }

    #[test]
    fn alternate_screen_never_displays_primary_history() {
        let mut screen = Screen::new(size(2));
        screen.term.feed(b"one\r\ntwo\r\nthree");
        screen.publish();
        screen.scroll(1);
        screen.term.feed(b"\x1b[?1049h\x1b[Halt");
        screen.publish();
        screen.scroll(1);
        assert_eq!(screen.offset, 0);
        assert_eq!(screen.line(0).text, "alt");
        screen.term.feed(b"\x1b[?1049l");
        screen.publish();
        screen.scroll(1);
        assert_eq!(screen.line(0).text, "one");
        screen.bottom();
        assert_eq!(screen.line(1).text, "three");
    }
}
