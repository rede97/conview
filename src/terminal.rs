use cpui::Waker;
use reconsole::{Activity, Boundary, Output, OutputDecoder, View};
use std::io;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use winc_pty::protocol::{Cursor, Modes, Size};
use winc_pty::{Event, Line};

use crate::{activity, pages::Pages, render::THEME, scrollback::Archive};

const SCROLLBACK: usize = 128;
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

pub struct Screen {
    term: Option<winc_pty::Terminal>,
    cols: usize,
    blank: Line,
    lines: Vec<Line>,
    history: (u64, u64),
    scrolled: Vec<Line>,
    archive: Option<Archive>,
    pan: usize,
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
    #[cfg(test)]
    fn new(size: Size) -> Self {
        Self::with_history(size, false)
    }

    fn with_history(size: Size, host: bool) -> Self {
        // Only one authority for scrollback. In framed mode Winc keeps the
        // live grid, but cannot add its own duplicate rows during RIS/reflow.
        let mut term = winc_pty::Terminal::new(
            size.cols.into(),
            size.rows.into(),
            if host { 0 } else { SCROLLBACK },
        );
        term.set_theme(Some(THEME));
        term.resize(size); // Also supplies the pixel dimensions for window queries.
        let mut screen = Self::empty(host);
        screen.term = Some(term);
        screen.cols = size.cols.into();
        screen.publish();
        screen
    }

    fn empty(host: bool) -> Self {
        Self {
            term: None,
            cols: 0,
            blank: Line::default(),
            lines: Vec::new(),
            history: (0, 0),
            scrolled: Vec::new(),
            archive: host.then(Archive::default),
            pan: 0,
            deadline: None,
            revision: 0,
            content_revision: 0,
            epoch: 0,
            closed: false,
            modes: Modes::default(),
            keyboard: 0,
            cursor: Cursor::default(),
            offset: 0,
        }
    }

    fn vt(&mut self) -> &mut winc_pty::Terminal {
        self.term.as_mut().expect("connected VT session")
    }

    fn feed(&mut self, data: &[u8]) {
        self.vt().feed(data);
    }

    pub fn resize(&mut self, size: Size) {
        let reflow = self.cols != size.cols as usize || self.vt().rows() != size.rows as usize;
        self.cols = size.cols.into();
        self.vt().resize(size);
        if reflow {
            self.pan = 0;
            // The painter needs the new row count even during synchronized output.
            self.publish();
        } else {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn line(&self, row: usize) -> &Line {
        if row < self.offset {
            match &self.archive {
                Some(a) => a.line(self.top() + row as u64),
                None => &self.scrolled[row],
            }
        } else {
            // During a native resize the layout can precede the committed grid.
            self.lines.get(row - self.offset).unwrap_or(&self.blank)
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

    // Search and copy only cover a contiguous loaded range. Never silently
    // concatenate the two sides of an unloaded page.
    pub fn loaded(&self) -> std::ops::Range<u64> {
        let range = self.range();
        if let Some(a) = &self.archive
            && !self.modes.has(Modes::ALT_SCREEN)
        {
            return a.loaded(self.top(), range.end);
        }
        range
    }

    fn visible_history(&self) -> std::ops::Range<u64> {
        self.top()..self.top() + self.offset.min(self.lines.len()) as u64
    }

    pub fn pan_at(&self, row: usize) -> usize {
        if row < self.offset { self.pan } else { 0 }
    }

    pub fn pan_by(&mut self, delta: i32) {
        if self.archive.is_none() || self.offset == 0 {
            return;
        }
        let width = (0..self.offset.min(self.lines.len()))
            .map(|row| {
                winc_pty::width::cells(&self.line(row).text)
                    .map(|(_, n)| n)
                    .sum::<usize>()
            })
            .max()
            .unwrap_or(0);
        let limit = width.saturating_sub(self.cols);
        let next = self.pan.saturating_add_signed(delta as isize).min(limit);
        if self.pan != next {
            self.pan = next;
            self.revision += 1;
        }
    }

    pub fn reveal_column(&mut self, row: u64, col: usize) {
        if row < self.history.1 && (col < self.pan || col >= self.pan + self.cols) {
            self.pan_by(col.saturating_sub(self.cols / 2) as i32 - self.pan as i32);
        }
    }

    pub fn history_status(&self) -> Option<&'static str> {
        let a = self.archive.as_ref()?;
        if self.modes.has(Modes::ALT_SCREEN) {
            return None;
        }
        if a.failed && self.offset != 0 {
            return Some("历史暂不可用 · 滚动重试");
        }
        if a.lost {
            return Some("历史已截断 · 已定位到最早保留行");
        }
        if self.offset == 0 {
            return None;
        }
        if a.missing(self.visible_history()).is_some() {
            return Some("正在读取历史…");
        }
        if self.top() == a.mark.first && (a.mark.first > 0 || a.mark.generation > 0) {
            return Some("更早的历史已被回收");
        }
        None
    }

    pub fn visit(&self, rows: std::ops::Range<u64>, mut visit: impl FnMut(u64, &Line)) {
        let available = self.loaded();
        let start = rows.start.max(available.start);
        let end = rows.end.min(available.end);
        let live = self.history.1;
        if let Some(a) = &self.archive {
            for row in start..end.min(live) {
                visit(row, a.line(row));
            }
        } else if start < end.min(live)
            && let Some(term) = &self.term
            && !term.renumbered()
        {
            let (actual, lines) = term.history(start, end.min(live));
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
        if let Some(a) = &mut self.archive
            && (a.failed || a.lost)
        {
            a.failed = false;
            a.lost = false;
            self.revision += 1;
        }
        let top = self.top().saturating_add_signed(-i64::from(delta));
        self.viewport(self.history, top, false);
        if self.offset != old {
            self.revision = self.revision.wrapping_add(1);
            if self.archive.is_some() {
                self.content_revision += 1;
            }
        }
    }

    pub fn bottom(&mut self) {
        self.scroll(-(self.offset as i32));
    }

    // Offset changes as output arrives; an already scrolled viewport stays
    // anchored to its absolute first row until the host evicts it.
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
            self.pan = 0;
        }
        if self.archive.is_some() {
            // Host row IDs survive resize. Only old rows can be wider than
            // the current grid; don't pan newly arriving live rows with them.
            self.offset = offset;
            self.history = history;
            if self.pan != 0 {
                self.pan_by(0);
            }
            return;
        }
        if count == 0 {
            self.scrolled.clear();
        } else if reset || self.top() != top || self.scrolled.len() != count {
            let (actual, lines) = self.vt().history(top, top + count as u64);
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

    fn advance(&mut self, mark: Boundary) {
        let old = self.top();
        let a = self.archive.as_mut().unwrap();
        let reset = a.mark.generation != mark.generation;
        if reset || (self.offset != 0 && old < mark.first) {
            self.epoch += 1;
            a.lost = self.offset != 0;
        }
        a.advance(mark);
        let history = (mark.first, mark.next);
        if self.history != history || reset {
            self.viewport(
                history,
                if self.offset == 0 { mark.next } else { old },
                reset,
            );
            self.revision += 1;
            self.content_revision += 1;
        }
    }

    fn commit(&mut self, mark: Boundary) -> io::Result<()> {
        // The scrollbar uses signed offsets; reserve space for the live grid
        // even if the next resize grows it to the maximum 300 rows.
        if mark.next > u64::MAX - 300 || mark.next - mark.first > i32::MAX as u64 - 300 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.advance(mark);
        if !self.vt().syncing() {
            self.publish();
        } else {
            self.deadline
                .get_or_insert_with(|| Instant::now() + SYNC_TIMEOUT);
        }
        Ok(())
    }

    fn publish(&mut self) {
        self.deadline = None;
        let Some(frame) = self.vt().take_frame() else {
            return;
        };
        if frame.full || self.modes.has(Modes::ALT_SCREEN) != frame.modes.has(Modes::ALT_SCREEN) {
            self.epoch = self.epoch.wrapping_add(1);
        }
        let history = if self.archive.is_some() {
            self.history
        } else {
            frame.history
        };
        if frame.full || !frame.lines.is_empty() || self.history != history || frame.scroll != 0 {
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
            history.1
        } else {
            self.top()
        };
        self.viewport(history, top, frame.full);
        self.revision = self.revision.wrapping_add(1);
    }

    fn flush(&mut self, now: Instant) -> Option<Duration> {
        if self.vt().syncing() && !self.closed {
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

struct Remote {
    stream: Arc<View>,
    output: mpsc::Receiver<io::Result<(Buffer, usize)>>,
    recycle: mpsc::SyncSender<Buffer>,
    decoder: OutputDecoder,
    pages: Option<Pages>,
}

enum Backend {
    Connected(Remote),
    Local {
        surface: &'static crate::native::Surface,
        console: &'static dyn crate::native::Console,
        scroll: std::collections::VecDeque<Line>,
    },
}

pub struct Terminal {
    pub screen: Screen,
    backend: Backend,
    pub activity: Activity,
    pub notify: bool,
}

impl Terminal {
    pub fn open(view: View, size: Size, waker: Waker) -> io::Result<Self> {
        let stream = Arc::new(view);
        let decoder = stream.decoder();
        let pages = stream
            .capabilities()
            .session_id()
            .map(|_| Pages::new(stream.clone(), waker.clone()));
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
                    let n = match reader.read_chunk(&mut buf[..], u32::MAX) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(err) => {
                            let _ = send.send(Err(err));
                            break;
                        }
                    };
                    if send.send(Ok((buf, n))).is_err() {
                        return;
                    }
                    waker.wake();
                }
                drop(send);
                waker.wake();
            })?;
        Ok(Self {
            screen: Screen::with_history(size, pages.is_some()),
            backend: Backend::Connected(Remote {
                decoder,
                pages,
                stream,
                output,
                recycle,
            }),
            activity: activity::IDLE,
            notify: false,
        })
    }

    pub fn local(
        surface: &'static crate::native::Surface,
        console: &'static dyn crate::native::Console,
        waker: Waker,
    ) -> Self {
        surface.bind(waker);
        Self {
            screen: Screen::empty(true),
            backend: Backend::Local {
                surface,
                console,
                scroll: Default::default(),
            },
            activity: activity::IDLE,
            notify: false,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self.backend, Backend::Local { .. })
    }

    pub fn native_grid(&self) -> Option<(u16, u16)> {
        (self.screen.cols != 0).then_some((self.screen.cols as u16, self.screen.lines.len() as u16))
    }

    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        match &self.backend {
            Backend::Connected(remote) => remote.stream.input(bytes),
            Backend::Local { console, .. } => console.input(bytes),
        }
    }

    pub fn resize(&mut self, size: Size, old: Size) -> io::Result<()> {
        let grid_changed = size.cols != old.cols || size.rows != old.rows;
        match &self.backend {
            Backend::Connected(remote) => {
                if grid_changed {
                    remote.stream.resize(size.cols, size.rows)?;
                }
                self.screen.resize(size);
            }
            Backend::Local { console, .. } => {
                if grid_changed && self.native_grid() != Some((size.cols, size.rows)) {
                    console.resize(size.cols, size.rows)?;
                }
                self.screen.revision += 1;
            }
        }
        Ok(())
    }

    pub fn update(&mut self) -> io::Result<Option<Duration>> {
        let screen = &mut self.screen;
        let remote = match &mut self.backend {
            Backend::Connected(remote) => remote,
            Backend::Local {
                surface, scroll, ..
            } => {
                if let Some(frame) = surface.take(&mut screen.lines, scroll) {
                    self.notify |=
                        frame.alert || activity::alert(frame.activity, self.activity, false);
                    self.activity = frame.activity;
                    let switched =
                        screen.modes.has(Modes::ALT_SCREEN) != frame.modes.has(Modes::ALT_SCREEN);
                    if switched || screen.cols != usize::from(frame.cols) {
                        screen.epoch += 1;
                        screen.pan = 0;
                    }
                    screen.cols = frame.cols.into();
                    screen.cursor = frame.cursor;
                    screen.modes = frame.modes;
                    if frame.cleared {
                        screen.epoch += 1;
                        screen.offset = 0;
                        screen.pan = 0;
                        screen.archive = Some(Archive::default());
                    }
                    let mark = screen.archive.as_mut().unwrap().append(frame.next, scroll);
                    screen.advance(mark);
                    if switched {
                        screen.bottom();
                    }
                    screen.content_revision += 1;
                    screen.revision += 1;
                }
                return Ok(None);
            }
        };
        let mut received = false;
        for _ in 0..BUFFERS {
            match remote.output.try_recv() {
                Ok(result) => {
                    let (buf, n) = result?;
                    let mut result = Ok(());
                    remote.decoder.feed(&buf[..n], |record| {
                        if result.is_err() {
                            return;
                        }
                        match record {
                            Output::Bytes(data) => screen.feed(data),
                            Output::Commit(mark) => result = screen.commit(mark),
                            Output::Activity(state, initial) => {
                                self.notify |= activity::alert(state, self.activity, initial);
                                self.activity = state;
                            }
                        }
                    })?;
                    result?;
                    let _ = remote.recycle.send(buf);
                    received = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    remote.decoder.finish()?;
                    screen.closed = true;
                    break;
                }
            }
        }
        if received {
            // Never surface application-supplied notification text, copy to
            // the clipboard or execute shell actions. Only request attention.
            let mut commands = false;
            for event in screen.vt().take_events() {
                match event {
                    Event::Notify { .. } => self.notify = true,
                    Event::Command(_) => commands = true,
                    _ => {}
                }
            }
            if commands {
                let _ = screen.vt().take_blocks();
            }
            // Queries must not wait for the end of a synchronized frame.
            let responses = screen.vt().take_responses();
            if !responses.is_empty() && !screen.closed {
                remote.stream.input(&responses)?;
            }
        }
        if let Some(pages) = &mut remote.pages {
            let visible = screen.visible_history();
            let archive = screen.archive.as_mut().unwrap();
            if let Some(result) = pages.poll() {
                archive.accept(result, visible.clone());
                screen.content_revision += 1;
                screen.revision += 1;
            }
            if let Some((before, rows)) = archive.request(visible) {
                let mark = archive.mark;
                if pages.request(mark.generation, before, rows).is_ok() {
                    archive.pending = Some((mark.generation, before, mark.sequence));
                } else {
                    archive.failed = true;
                    screen.revision += 1;
                }
            }
            // Do not expose partially received snapshots just because the pipe
            // split a large payload. Only a marker (or sync timeout) publishes.
            if screen.deadline.is_none() || !screen.vt().syncing() {
                return Ok(None);
            }
        } else if !received && screen.deadline.is_none() {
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
                    screen.feed("first hit\r\n界e\u{301}".as_bytes());
                    for _ in 0..layout.size.rows {
                        screen.feed(b"\r\n");
                    }
                    screen.feed(b"last hit");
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
    fn impossible_scroll_ranges_do_not_move_the_viewport() {
        let mut screen = Screen::with_history(size(3), true);
        for (first, next) in [(0, i32::MAX as u64), (u64::MAX - 1, u64::MAX)] {
            let mark = Boundary {
                first,
                next,
                ..Boundary::default()
            };
            assert_eq!(
                screen.commit(mark).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(screen.range(), 0..3);
        }
    }

    #[test]
    fn host_cutoff_connects_old_lines_to_the_grid_once_and_keeps_reader_anchored() {
        use crate::{
            pages::Page,
            text::{self, Point, Span},
        };
        let mut screen = Screen::with_history(size(3), true);
        let mark = Boundary {
            sequence: 10,
            generation: 0,
            first: 0,
            next: 500,
        };
        screen.feed(b"507\r\n508\r\n509");
        screen.commit(mark).unwrap();
        let a = screen.archive.as_ref().unwrap();
        assert_eq!(a.request(screen.visible_history()), None);
        screen.scroll(2);
        let visible = screen.visible_history();
        let a = screen.archive.as_mut().unwrap();
        assert_eq!(a.request(visible.clone()), Some((500, 128)));
        a.pending = Some((0, 500, 10));
        // While the page is in flight, another row scrolls into history.
        screen.feed(b"\r\n510");
        screen
            .commit(Boundary {
                sequence: 11,
                next: 501,
                ..mark
            })
            .unwrap();
        assert_eq!(screen.top(), 498);
        let visible = screen.visible_history();
        let a = screen.archive.as_mut().unwrap();
        a.accept(
            Ok(Page {
                boundary: Boundary {
                    sequence: 11,
                    next: 501,
                    ..mark
                },
                lines: vec![
                    (
                        498,
                        Line {
                            text: "505".into(),
                            ..Default::default()
                        },
                    ),
                    (
                        499,
                        Line {
                            text: "506".into(),
                            ..Default::default()
                        },
                    ),
                ],
            }),
            visible.clone(),
        );
        assert_eq!(a.request(visible.clone()), Some((501, 128)));
        a.pending = Some((0, 501, 11));
        a.accept(
            Ok(Page {
                boundary: Boundary {
                    sequence: 11,
                    next: 501,
                    ..mark
                },
                lines: vec![(
                    500,
                    Line {
                        text: "507".into(),
                        ..Default::default()
                    },
                )],
            }),
            visible,
        );
        assert_eq!(screen.line(0).text, "505");
        assert_eq!(screen.line(2).text, "507");
        let copy = text::selected(
            &screen,
            Span::between(Point { row: 498, col: 0 }, Point { row: 503, col: 3 }),
        );
        assert_eq!(copy, "505\r\n506\r\n507\r\n508\r\n509\r\n510");
        assert_eq!(text::find(&screen, "507")[0].start.row, 500);
        screen.resize(size(4));
        assert_eq!(screen.line(0).text, "505");
        screen
            .commit(Boundary {
                sequence: 12,
                first: 500,
                next: 501,
                ..mark
            })
            .unwrap();
        assert_eq!(screen.top(), 500);
        assert!(screen.history_status().is_some());
        assert_eq!(screen.line(0).text, "507");
        screen.bottom();
        assert_eq!(screen.offset, 0);
        screen.feed(b"\x1b[?1049h\x1b[Halt");
        screen
            .commit(Boundary {
                sequence: 13,
                first: 500,
                next: 501,
                ..mark
            })
            .unwrap();
        screen.scroll(3);
        assert_eq!(screen.offset, 0);
        assert!(text::find(&screen, "507").is_empty());
    }

    #[test]
    fn split_sync_frame_publishes_text_and_cursor_together() {
        let mut screen = Screen::new(size(2));
        let now = Instant::now();
        screen.feed(b"old");
        screen.flush(now);
        screen.feed(b"\x1b[?2026h\rnew\xe7");
        assert_eq!(screen.flush(now), Some(SYNC_TIMEOUT));
        assert_eq!(screen.line(0).text, "old");
        screen.feed(b"\x95\x8c\x1b[?25l\x1b[?2026");
        screen.flush(now);
        assert_eq!(screen.line(0).text, "old");
        assert!(screen.cursor.visible);
        screen.feed(b"l");
        assert_eq!(screen.flush(now), None);
        assert_eq!(screen.line(0).text, "new界");
        assert!(!screen.cursor.visible);
    }

    #[test]
    fn unfinished_sync_expires_without_another_read() {
        let mut screen = Screen::new(size(2));
        let now = Instant::now();
        screen.feed(b"\x1b[?2026ha");
        screen.flush(now);
        screen.feed(b"b");
        screen.flush(now + SYNC_TIMEOUT / 2);
        assert_eq!(screen.line(0).text, "");
        assert_eq!(screen.flush(now + SYNC_TIMEOUT), None);
        assert_eq!(screen.line(0).text, "ab");
    }

    #[test]
    fn scroll_deltas_keep_the_view_anchored_until_history_is_cleared() {
        let mut screen = Screen::new(size(3));
        screen.feed(b"a\r\nb\r\nc");
        screen.publish();
        screen.feed(b"\r\nd");
        screen.publish();
        assert_eq!(screen.line(0).text, "b");
        screen.scroll(1);
        assert_eq!(screen.line(0).text, "a");
        assert_eq!(screen.line(2).text, "c");
        screen.feed(b"\r\ne");
        screen.publish();
        assert_eq!(screen.line(0).text, "a");
        assert_eq!(screen.line(2).text, "c");
        screen.resize(size(4));
        assert_eq!(screen.line(3).text, "d");
        screen.feed(b"\x1b[3J");
        screen.publish();
        assert_eq!(screen.offset, 0);
        assert_eq!(screen.line(0).text, "b");
        assert_eq!(screen.line(3).text, "e");
    }

    #[test]
    fn a_scrolled_view_follows_the_oldest_retained_line_on_eviction() {
        let mut screen = Screen::new(size(2));
        for i in 0..129 {
            screen.feed(format!("{i}\r\n").as_bytes());
        }
        screen.feed(b"129");
        screen.publish();
        screen.scroll(i32::MAX);
        assert_eq!(screen.line(0).text, "0");
        screen.feed(b"\r\n130\r\n131");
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
        screen.feed(b"abcdefgh\r\nij\r\nkl");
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
        screen.feed(b"one\r\ntwo\r\nthree");
        screen.publish();
        screen.scroll(1);
        screen.feed(b"\x1b[?1049h\x1b[Halt");
        screen.publish();
        screen.scroll(1);
        assert_eq!(screen.offset, 0);
        assert_eq!(screen.line(0).text, "alt");
        screen.feed(b"\x1b[?1049l");
        screen.publish();
        screen.scroll(1);
        assert_eq!(screen.line(0).text, "one");
        screen.bottom();
        assert_eq!(screen.line(1).text, "three");
    }
}
