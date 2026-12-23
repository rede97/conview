//! Negotiated output is a sequence of length-prefixed VT records and fixed
//! commit or activity markers. VT payloads cannot corrupt record boundaries.
use crate::activity::Activity;
use crate::pages::Page;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use winc_pty::Line;

pub(crate) const LIMIT: usize = 512;
const TEXT_LIMIT: usize = 1 << 20;
const PAGE_ROWS: usize = 128;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub sequence: u64,
    pub generation: u64,
    pub first: u64,
    pub next: u64,
}

pub struct Decoder {
    header: [u8; 36],
    used: usize,
    payload: usize,
    previous: Boundary,
    history: bool,
    activity: bool,
}

pub enum Record<'a> {
    Bytes(&'a [u8]),
    Commit(Boundary),
    Activity(Activity, bool),
}

impl Decoder {
    pub fn new(history: bool, activity: bool) -> Self {
        Self {
            header: [0; 36],
            used: 0,
            payload: 0,
            previous: Boundary::default(),
            history,
            activity,
        }
    }

    // The payload can be a large snapshot. Pass fragments directly to Winc,
    // which already handles fragmented UTF-8 and control sequences.
    pub fn feed(&mut self, mut data: &[u8], mut emit: impl FnMut(Record<'_>)) -> io::Result<()> {
        while !data.is_empty() {
            if self.payload != 0 {
                let n = self.payload.min(data.len());
                emit(Record::Bytes(&data[..n]));
                data = &data[n..];
                self.payload -= n;
                continue;
            }
            let end = if self.used < 4 {
                4
            } else if self.header[0] == 0xff {
                8
            } else {
                self.header.len()
            };
            let n = data.len().min(end - self.used);
            self.header[self.used..self.used + n].copy_from_slice(&data[..n]);
            self.used += n;
            data = &data[n..];
            if self.used == 4 {
                match u32::from_le_bytes(self.header[..4].try_into().unwrap()) {
                    0 if self.history => (),
                    u32::MAX if self.activity => (),
                    n @ 1..=0x0100_0000 => {
                        self.payload = n as usize;
                        self.used = 0;
                    }
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                }
            } else if self.used == 8 && end == 8 {
                let (state, initial) = Activity::decode(self.header[4..8].try_into().unwrap())?;
                self.used = 0;
                emit(Record::Activity(state, initial));
            } else if self.used == self.header.len() {
                let field =
                    |i: usize| u64::from_le_bytes(self.header[i..i + 8].try_into().unwrap());
                let mark = Boundary {
                    sequence: field(4),
                    generation: field(12),
                    first: field(20),
                    next: field(28),
                };
                if mark.first > mark.next
                    || mark.next - mark.first > i32::MAX as u64 - 300
                    || mark.next > u64::MAX - 300
                    || mark.sequence < self.previous.sequence
                    || mark.generation < self.previous.generation
                    || mark.first < self.previous.first
                    || mark.next < self.previous.next
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.previous = mark;
                self.used = 0;
                emit(Record::Commit(mark));
            }
        }
        Ok(())
    }
}

fn line_cost(line: &Line) -> usize {
    line.text.capacity() + line.runs.capacity() * size_of::<winc_pty::protocol::Run>()
}

#[derive(Default)]
pub struct Archive {
    pub mark: Boundary,
    rows: BTreeMap<u64, Line>,
    bytes: usize,
    pub pending: Option<(u64, u64, u64)>,
    pub failed: bool,
    pub lost: bool,
    blank: Line,
}

impl Archive {
    // Local scrolls arrive with the grid and cannot be fetched again. Advance
    // across dropped batches by their absolute cutoff, not by the queue length.
    pub fn append(&mut self, next: u64, rows: &mut std::collections::VecDeque<Line>) -> Boundary {
        let start = next - rows.len() as u64;
        if start != self.mark.next {
            self.rows.clear();
            self.bytes = 0;
        }
        for (id, line) in (start..).zip(rows.drain(..)) {
            self.bytes += line_cost(&line);
            self.rows.insert(id, line);
        }
        while self.rows.len() > LIMIT || (self.bytes > TEXT_LIMIT && self.rows.len() > 1) {
            self.bytes -= line_cost(&self.rows.pop_first().unwrap().1);
        }
        Boundary {
            first: self.rows.first_key_value().map_or(next, |(&id, _)| id),
            next,
            ..self.mark
        }
    }

    pub fn advance(&mut self, mark: Boundary) {
        if self.mark.generation != mark.generation {
            self.rows.clear();
            self.bytes = 0;
            self.failed = false;
        } else if mark.first > self.mark.first {
            self.failed = false;
            while self
                .rows
                .first_key_value()
                .is_some_and(|(&id, _)| id < mark.first)
            {
                self.bytes -= line_cost(&self.rows.pop_first().unwrap().1);
            }
        }
        self.mark = mark;
    }

    pub fn line(&self, id: u64) -> &Line {
        self.rows.get(&id).unwrap_or(&self.blank)
    }

    // Do not join two cached islands across missing rows, even for a soft wrap.
    pub fn loaded(&self, top: u64, live_end: u64) -> Range<u64> {
        let mut first = top;
        while first > self.mark.first && self.rows.contains_key(&(first - 1)) {
            first -= 1;
        }
        let mut end = top;
        while end < self.mark.next && self.rows.contains_key(&end) {
            end += 1;
        }
        first..if end == self.mark.next { live_end } else { end }
    }

    pub fn missing(&self, visible: Range<u64>) -> Option<u64> {
        visible.rev().find(|id| !self.rows.contains_key(id))
    }

    pub fn request(&self, visible: Range<u64>) -> Option<(u64, usize)> {
        if self.pending.is_some() || self.failed {
            return None;
        }
        let before = self.missing(visible)? + 1;
        Some((before, PAGE_ROWS.min((before - self.mark.first) as usize)))
    }

    pub fn accept(&mut self, result: io::Result<Page>, visible: Range<u64>) {
        let Some((generation, before, requested_at)) = self.pending.take() else {
            return;
        };
        if generation != self.mark.generation || visible.is_empty() || before <= self.mark.first {
            return;
        }
        let Ok(page) = result else {
            self.failed = visible.contains(&(before - 1));
            return;
        };
        // The export may have raced a new commit. Only the VT stream may move
        // the seam. Never let a page splice newer output into an older screen.
        if page.sequence < requested_at
            || page.generation != generation
            || page.oldest_line_id >= before
            || page.next_line_id < before
        {
            self.lost = true;
            self.failed = true;
            return;
        }
        if page.lines.is_empty() {
            self.failed = true;
            return;
        }
        for (id, line) in page.lines {
            if id < self.mark.first || id >= self.mark.next {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = self.rows.entry(id) {
                self.bytes += line_cost(&line);
                slot.insert(line);
            }
        }
        // Keep only the pages nearest the viewport. Never evict a visible row
        // to satisfy the soft byte budget: that would refetch it indefinitely.
        while self.rows.len() > LIMIT || self.bytes > TEXT_LIMIT {
            let low = *self.rows.first_key_value().unwrap().0;
            let high = *self.rows.last_key_value().unwrap().0;
            let left = visible.start.saturating_sub(low);
            let right = (high + 1).saturating_sub(visible.end);
            if left == 0 && right == 0 {
                break;
            }
            let removed = if left > right {
                self.rows.pop_first()
            } else {
                self.rows.pop_last()
            };
            self.bytes -= line_cost(&removed.unwrap().1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_evicts_distant_pages_and_refuses_a_late_generation() {
        let mut a = Archive::default();
        let mark = Boundary {
            sequence: 45,
            generation: 2,
            first: 0,
            next: 1024,
        };
        a.advance(mark);
        for page in (1..=8).rev() {
            let before = page * 128;
            let lines = (before - 128..before)
                .map(|id| {
                    (
                        id,
                        Line {
                            text: format!("line-{id}"),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            a.pending = Some((2, before, 45));
            a.accept(
                Ok(Page {
                    generation: 2,
                    sequence: 45,
                    oldest_line_id: 0,
                    next_line_id: 1024,
                    lines,
                }),
                before - 12..before,
            );
        }
        assert_eq!(a.line(127).text, "line-127");
        assert_eq!(a.request(1000..1024), Some((1024, 128)));
        assert_eq!(a.loaded(0, 1026), 0..512);
        a.pending = Some((2, 1024, 45));
        a.advance(Boundary {
            sequence: 46,
            generation: 3,
            first: 1024,
            next: 1025,
        });
        a.accept(
            Ok(Page {
                generation: 2,
                sequence: 45,
                oldest_line_id: 0,
                next_line_id: 1024,
                lines: vec![(
                    1023,
                    Line {
                        text: "old".into(),
                        ..Default::default()
                    },
                )],
            }),
            1024..1025,
        );
        assert_eq!(a.line(1023).text, "");
        assert_eq!(a.request(1024..1025), Some((1025, 1)));
    }

    #[test]
    fn activity_without_history_rejects_unnegotiated_and_malformed_records() {
        let mut wire = [255, 255, 255, 255, 2, 30, 0, 0];
        assert!(Decoder::new(true, false).feed(&wire, |_| {}).is_err());
        let mut parser = Decoder::new(false, true);
        let mut state = None;
        parser
            .feed(&wire, |r| {
                if let Record::Activity(a, false) = r {
                    state = Some(a)
                }
            })
            .unwrap();
        assert_eq!(state.unwrap().kind, crate::activity::Kind::Error);
        assert!(parser.feed(&[0; 4], |_| {}).is_err());
        for data in [
            [8, 0, 0, 0],
            [1, 101, 0, 0],
            [5, 0, 2, 0],
            [3, 0, 0, 1],
            [6, 77, 0, 0],
        ] {
            wire[4..].copy_from_slice(&data);
            assert!(Decoder::new(false, true).feed(&wire, |_| {}).is_err());
        }
    }

    #[test]
    fn markers_survive_fragmentation_and_payload_is_not_a_control_channel() {
        let payload = b"\x1b[H\x1b]9;fake\x07\0\0\0\0";
        let mut wire = (payload.len() as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(payload);
        wire.extend_from_slice(&0u32.to_le_bytes());
        for v in [9u64, 2, 400, 592] {
            wire.extend_from_slice(&v.to_le_bytes());
        }
        wire.extend_from_slice(&[255, 255, 255, 255, 1, 82, 1, 0]);
        for width in 1..=wire.len() {
            let mut parser = Decoder::new(true, true);
            let mut activity = Vec::new();
            let mut bytes = Vec::new();
            let mut marks = Vec::new();
            for chunk in wire.chunks(width) {
                parser
                    .feed(chunk, |record| match record {
                        Record::Bytes(data) => bytes.extend_from_slice(data),
                        Record::Commit(b) => marks.push(b),
                        Record::Activity(a, initial) => activity.push((a.kind, a.value, initial)),
                    })
                    .unwrap();
            }
            assert_eq!(bytes, payload);
            assert_eq!(activity, [(crate::activity::Kind::Progress, 82, true)]);
            assert_eq!(
                marks,
                [Boundary {
                    sequence: 9,
                    generation: 2,
                    first: 400,
                    next: 592
                }]
            );
            assert!(parser.feed(&[0; 36], |_| {}).is_err());
        }
    }
}
