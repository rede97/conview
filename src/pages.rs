use cpui::Waker;
use reconsole::{Boundary, HistoryPage, StyleRun, View};
use std::io::{self, ErrorKind};
use std::sync::{Arc, mpsc};
use winc_pty::protocol::{Attrs, Color, Line, Run, Style, Underline};
use winc_pty::width::cells;

pub struct Page {
    pub boundary: Boundary,
    pub lines: Vec<(u64, Line)>,
}

impl Page {
    // The SDK has validated the identity, cutoff, text and style runs. Only
    // convert to display columns on this worker; move the strings into Winc.
    fn from_history(page: HistoryPage) -> io::Result<Self> {
        let mut lines = Vec::with_capacity(page.lines.len());
        for row in page.lines {
            let mut line = Line {
                text: row.text,
                wrapped: row.wrapped,
                ..Line::default()
            };
            fill_runs(&line.text, row.runs.into_iter(), &mut line.runs)?;
            lines.push((row.line_id, line));
        }
        Ok(Self {
            boundary: page.boundary,
            lines,
        })
    }
}

struct Request {
    generation: u64,
    before: u64,
    rows: usize,
}

pub struct Pages {
    host: Arc<View>,
    wake: Waker,
    worker: Option<Worker>,
    pending: bool,
}

struct Worker {
    requests: mpsc::Sender<Request>,
    replies: mpsc::Receiver<io::Result<Page>>,
}

impl Pages {
    pub fn new(host: Arc<View>, wake: Waker) -> Self {
        Self {
            host,
            wake,
            worker: None,
            pending: false,
        }
    }

    pub fn request(&mut self, generation: u64, before: u64, rows: usize) -> io::Result<()> {
        if self.pending {
            return Err(ErrorKind::WouldBlock.into());
        }
        let worker = match &self.worker {
            Some(worker) => worker,
            None => self
                .worker
                .insert(Worker::start(self.host.clone(), self.wake.clone())?),
        };
        let request = Request {
            generation,
            before,
            rows,
        };
        if worker.requests.send(request).is_err() {
            self.worker = None;
            return Err(ErrorKind::BrokenPipe.into());
        }
        self.pending = true;
        Ok(())
    }

    pub fn poll(&mut self) -> Option<io::Result<Page>> {
        if !self.pending {
            return None;
        }
        let result = match self.worker.as_ref()?.replies.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.worker = None;
                Err(ErrorKind::BrokenPipe.into())
            }
        };
        self.pending = false;
        Some(result)
    }
}

impl Worker {
    fn start(host: Arc<View>, wake: Waker) -> io::Result<Self> {
        let (requests, inbox) = mpsc::channel::<Request>();
        let (outbox, replies) = mpsc::channel();
        // One outstanding request bounds both queues. Closing the view drops the
        // channels without waiting for a pending overlapped operation to finish.
        std::thread::Builder::new()
            .name("history".into())
            .spawn(move || {
                for request in inbox {
                    let page = host
                        .history_page(request.generation, request.before, request.rows)
                        .and_then(Page::from_history);
                    if outbox.send(page).is_err() {
                        break;
                    }
                    wake.wake();
                }
            })?;
        Ok(Self { requests, replies })
    }
}

fn malformed() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "style cannot be represented in the terminal grid",
    )
}

fn color(value: i32) -> io::Result<Color> {
    match value {
        -1 => Ok(Color::Default),
        n @ 0..=255 => Ok(Color::Indexed(n as u8)),
        n @ 0x1000000..=0x1ffffff => Ok(Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)),
        _ => Err(malformed()),
    }
}

pub(crate) fn native_line(
    line: &mut Line,
    text: &str,
    wrapped: bool,
    runs: impl ExactSizeIterator<Item = StyleRun>,
) {
    line.text.clear();
    line.text.push_str(text);
    line.wrapped = wrapped;
    line.runs.clear();
    // A native callback must not unwind or leave a partially styled row.
    if fill_runs(text, runs, &mut line.runs).is_err() {
        line.runs.clear();
    }
}

fn fill_runs(
    text: &str,
    runs: impl ExactSizeIterator<Item = StyleRun>,
    out: &mut Vec<Run>,
) -> io::Result<()> {
    let mut runs = runs.peekable();
    let Some(first) = runs.peek() else {
        return Ok(());
    };
    let prefix = first.offset != 0;
    out.reserve(runs.len() + usize::from(prefix));
    // Use Winc's own widths for combining characters and wide glyphs.
    let mut chars = cells(text);
    let mut byte = 0;
    let mut col = 0u16;
    for run in runs {
        let offset = run.offset as usize;
        while byte < offset {
            let (ch, w) = chars.next().ok_or_else(malformed)?;
            byte += ch.len_utf8();
            col = col.checked_add(w as u16).ok_or_else(malformed)?;
        }
        let flags = u16::try_from(run.flags).map_err(|_| malformed())?;
        let mut attrs = Attrs(flags & 0x7f);
        attrs.set(crate::render::OVERLINE, flags & 0x80 != 0);
        attrs.set_underline(match flags >> 8 {
            0 => Underline::None,
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => return Err(malformed()),
        });
        let style = Style {
            attrs,
            fg: color(run.foreground)?,
            bg: color(run.background)?,
            underline_color: color(run.underline)?,
            link: 0,
        };
        if out.is_empty() && col != 0 {
            out.push(Run {
                start: 0,
                style: Style::default(),
            });
        }
        if let Some(last) = out.last_mut().filter(|last| last.start == col) {
            last.style = style;
        } else {
            out.push(Run { start: col, style });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reconsole::HistoryLine;

    #[test]
    fn history_runs_follow_wide_cells_accents_and_resets() {
        let style = |offset, flags, foreground, background, underline| StyleRun {
            offset,
            flags,
            foreground,
            background,
            underline,
        };
        let page = HistoryPage {
            boundary: Boundary {
                first: 3,
                next: 7,
                generation: 4,
                sequence: 12,
            },
            lines: vec![
                HistoryLine {
                    line_id: 5,
                    text: "界e\u{301}XY  ".into(),
                    wrapped: true,
                    runs: vec![
                        style(3, 0x305, 0x01010203, 25, 196),
                        style(6, 0x50, 9, -1, -1),
                        style(7, 0, -1, -1, -1),
                        style(8, 0, -1, 4, -1),
                    ],
                },
                HistoryLine {
                    line_id: 6,
                    text: "tail".into(),
                    wrapped: false,
                    runs: Vec::new(),
                },
            ],
        };
        let parsed = Page::from_history(page).unwrap();
        assert_eq!(parsed.lines[0].0, 5);
        let line = &parsed.lines[0].1;
        assert!(line.wrapped);
        let runs = &line.runs;
        assert_eq!(
            runs.iter().map(|r| r.start).collect::<Vec<_>>(),
            [0, 2, 3, 4, 5]
        );
        assert_eq!(runs[0].style, Style::default());
        let style = runs[1].style;
        assert_eq!(style.fg, Color::Rgb(1, 2, 3));
        assert_eq!(style.bg, Color::Indexed(25));
        assert_eq!(style.underline_color, Color::Indexed(196));
        assert_eq!(style.attrs.underline(), Underline::Curly);
        assert!(style.attrs.has(Attrs::BOLD | Attrs::ITALIC));
        assert!(runs[2].style.attrs.has(Attrs::INVERSE | Attrs::STRIKE));
        assert_eq!(runs[3].style, Style::default());
        assert_eq!(runs[4].style.bg, Color::Indexed(4));
        assert!(parsed.lines[1].1.runs.is_empty());
    }

    #[test]
    fn native_rows_reuse_storage_without_stale_styles() {
        let mut line = Line::default();
        let run = StyleRun {
            offset: 0,
            flags: 0x80,
            foreground: 0,
            background: 255,
            underline: -1,
        };
        native_line(&mut line, "界", true, std::iter::once(run));
        let style = line.runs[0].style;
        assert_eq!(style.fg, Color::Indexed(0));
        assert_eq!(style.bg, Color::Indexed(255));
        assert!(style.attrs.has(crate::render::OVERLINE));
        assert!(!style.attrs.has(Attrs::FILLER));
        native_line(&mut line, "plain", false, std::iter::empty());
        assert!(line.runs.is_empty());
        assert!(!line.wrapped);
        assert_eq!(line.text, "plain");
    }
}
