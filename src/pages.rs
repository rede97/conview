use crate::connection::Connection;
use cpui::Waker;
use openconsole_protocol::{client, pipe};
use serde_json::Value;
use std::io::{self, ErrorKind};
use std::sync::{Arc, mpsc};
use std::time::Instant;
use winc_pty::Line;

const MAX_PAGE: usize = 4 * 1024 * 1024;

pub struct Page {
    pub generation: u64,
    pub sequence: u64,
    pub oldest_line_id: u64,
    pub next_line_id: u64,
    pub lines: Vec<(u64, Line)>,
}

struct Request {
    generation: u64,
    before: u64,
    rows: usize,
}

pub struct Pages {
    host: Arc<Connection>,
    wake: Waker,
    worker: Option<Worker>,
    pending: bool,
}

struct Worker {
    requests: mpsc::Sender<Request>,
    replies: mpsc::Receiver<io::Result<Page>>,
}

impl Pages {
    pub fn new(host: Arc<Connection>, wake: Waker) -> Self {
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
        if !(1..=128).contains(&rows) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if !self.host.has_scrollback() {
            return Err(ErrorKind::Unsupported.into());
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
    fn start(host: Arc<Connection>, wake: Waker) -> io::Result<Self> {
        let (requests, inbox) = mpsc::channel::<Request>();
        let (outbox, replies) = mpsc::channel();
        // One outstanding request bounds both queues. Closing the view drops the
        // channels without waiting for a pending overlapped operation to finish.
        std::thread::Builder::new()
            .name("history".into())
            .spawn(move || {
                let mut buf = Vec::new();
                for request in inbox {
                    if outbox.send(request.fetch(&host, &mut buf)).is_err() {
                        break;
                    }
                    wake.wake();
                }
            })?;
        Ok(Self { requests, replies })
    }
}

fn malformed() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid scrollback page")
}

// Chunk boundaries may split UTF-8 code points. Bound the aggregate before
// growing the buffer, and wait for the zero terminator before parsing any JSON.
fn receive(
    buf: &mut Vec<u8>,
    mut read_exact: impl FnMut(&mut [u8]) -> io::Result<()>,
) -> io::Result<()> {
    buf.clear();
    loop {
        let mut header = [0; 4];
        read_exact(&mut header)?;
        let n = u32::from_le_bytes(header) as usize;
        if n == 0 {
            return Ok(());
        }
        let start = buf.len();
        if n > pipe::HISTORY_CHUNK || n > MAX_PAGE - start {
            return Err(malformed());
        }
        buf.resize(start + n, 0);
        read_exact(&mut buf[start..])?;
    }
}

impl Request {
    fn fetch(self, host: &Connection, buf: &mut Vec<u8>) -> io::Result<Page> {
        let deadline = Instant::now() + client::TIMEOUT;
        let (file, id) = host.open_history(self.generation, self.before, self.rows, deadline)?;
        receive(buf, |mut dst| {
            while !dst.is_empty() {
                let ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                if ms == 0 {
                    return Err(ErrorKind::TimedOut.into());
                }
                let n = pipe::read(&file, dst, ms as u32)?;
                if n == 0 {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                dst = &mut dst[n..];
            }
            Ok(())
        })?;
        drop(file);
        self.parse(buf, id)
    }

    fn parse(&self, buf: &[u8], id: &str) -> io::Result<Page> {
        if buf.contains(&b'\n') {
            return Err(malformed());
        }
        let mut page: Value = serde_json::from_slice(buf).map_err(|_| malformed())?;
        if page["session_id"].as_str() != Some(id) {
            return Err(malformed());
        }
        let generation = page["generation"].as_u64().ok_or_else(malformed)?;
        let sequence = page["sequence"].as_u64().ok_or_else(malformed)?;
        let oldest_line_id = page["oldest_line_id"].as_u64().ok_or_else(malformed)?;
        let next_line_id = page["next_line_id"].as_u64().ok_or_else(malformed)?;
        let rows = page
            .get_mut("lines")
            .and_then(Value::as_array_mut)
            .ok_or_else(malformed)?;
        let in_range = generation == self.generation
            && oldest_line_id < self.before
            && self.before <= next_line_id;
        if oldest_line_id > next_line_id || rows.len() > self.rows || rows.is_empty() == in_range {
            return Err(malformed());
        }
        // Byte-limited pages can be short, but must end exactly at `before`.
        let first = self
            .before
            .checked_sub(rows.len() as u64)
            .ok_or_else(malformed)?;
        if in_range && first < oldest_line_id {
            return Err(malformed());
        }
        let mut lines = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter_mut().enumerate() {
            let line_id = first + i as u64;
            if row["line_id"].as_u64() != Some(line_id) {
                return Err(malformed());
            }
            let wrapped = row["wrapped"].as_bool().ok_or_else(malformed)?;
            let Some(Value::String(text)) = row.get_mut("text").map(Value::take) else {
                return Err(malformed());
            };
            if text.chars().any(char::is_control) {
                return Err(malformed());
            }
            let line = Line {
                text,
                wrapped,
                ..Line::default()
            };
            lines.push((line_id, line));
        }
        Ok(Page {
            generation,
            sequence,
            oldest_line_id,
            next_line_id,
            lines,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Read;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const REQUEST: Request = Request {
        generation: 4,
        before: 7,
        rows: 2,
    };

    fn page() -> Value {
        json!({
            "session_id": ID, "generation": 4, "sequence": 12,
            "oldest_line_id": 3, "next_line_id": 8,
            "lines": [
                {"line_id": 5, "text": "界 ", "wrapped": true},
                {"line_id": 6, "text": "tail", "wrapped": false}
            ]
        })
    }

    fn parse(page: &Value) -> io::Result<Page> {
        REQUEST.parse(&serde_json::to_vec(page).unwrap(), ID)
    }

    #[test]
    fn split_utf8_and_short_page_preserve_wrapping() {
        let mut value = page();
        value["lines"].as_array_mut().unwrap().pop();
        value["lines"][0]["line_id"] = json!(6);
        let json = serde_json::to_vec(&value).unwrap();
        let split = json.iter().position(|b| !b.is_ascii()).unwrap() + 1;
        let mut frame = Vec::new();
        for chunk in [&json[..split], &json[split..], &[]] {
            frame.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            frame.extend_from_slice(chunk);
        }
        let mut input = frame.as_slice();
        let mut buf = Vec::new();
        receive(&mut buf, |dst| input.read_exact(dst)).unwrap();
        let result = REQUEST.parse(&buf, ID).unwrap();
        assert_eq!(result.lines[0].0, 6);
        assert_eq!(result.lines[0].1.text, "界 ");
        assert!(result.lines[0].1.wrapped);
    }

    #[test]
    fn rejects_truncated_or_oversize_chunks_and_missing_terminator() {
        for mut input in [
            &[1, 0, 0][..],
            &[2, 0, 0, 0, 1],
            &[1, 0, 0, 0, 1],
            &[255, 255, 255, 255],
        ] {
            assert!(receive(&mut Vec::new(), |dst| input.read_exact(dst)).is_err());
        }
        let mut chunks = std::iter::repeat_n(
            pipe::HISTORY_CHUNK as u32,
            MAX_PAGE / pipe::HISTORY_CHUNK + 1,
        );
        let result = receive(&mut Vec::new(), |dst| {
            if dst.len() == 4 {
                dst.copy_from_slice(&chunks.next().unwrap_or(0).to_le_bytes());
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_wrong_identity_gaps_and_unsafe_text() {
        for (path, bad) in [
            ("/session_id", json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")),
            ("/generation", json!(5)),
            ("/oldest_line_id", json!(6)),
            ("/next_line_id", json!(6)),
            ("/lines/0/line_id", json!(4)),
            ("/lines/1/line_id", json!(5)),
            ("/lines/0/wrapped", json!(1)),
            ("/lines/0/text", json!("a\n")),
            ("/lines/0/text", json!("\u{1b}]52;")),
            ("/lines/0/text", json!("\u{9b}31m")),
        ] {
            let mut bad_page = page();
            *bad_page.pointer_mut(path).unwrap() = bad;
            assert!(parse(&bad_page).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_excess_rows_and_underflow_at_first_line() {
        let mut value = page();
        value["oldest_line_id"] = json!(0);
        let raw = serde_json::to_vec(&value).unwrap();
        let single = Request { rows: 1, ..REQUEST };
        assert!(single.parse(&raw, ID).is_err());
        let first = Request {
            before: 1,
            ..REQUEST
        };
        assert!(first.parse(&raw, ID).is_err());
    }

    #[test]
    fn empty_pages_only_for_stale_requests() {
        let mut value = page();
        value["lines"] = json!([]);
        assert!(parse(&value).is_err());
        value["oldest_line_id"] = json!(7);
        assert!(parse(&value).unwrap().lines.is_empty());
        value["oldest_line_id"] = json!(9);
        assert!(parse(&value).is_err());
        value["oldest_line_id"] = json!(3);
        value["generation"] = json!(5);
        assert_eq!(parse(&value).unwrap().generation, 5);
    }
}
