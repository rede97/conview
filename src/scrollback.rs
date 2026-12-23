//! Viewport anchoring and bounded cache for SDK pages and local display rows.
use crate::pages::Page;
use reconsole::Boundary;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use winc_pty::Line;

pub(crate) const LIMIT: usize = 512;
const TEXT_LIMIT: usize = 1 << 20;
const PAGE_ROWS: usize = 128;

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
        if page.boundary.sequence < requested_at
            || page.boundary.generation != generation
            || page.boundary.first >= before
            || page.boundary.next < before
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
                    boundary: mark,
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
                boundary: mark,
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
}
