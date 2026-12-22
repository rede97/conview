use crate::{
    terminal::Screen,
    text::{self, Span},
};
use cpui::{Color, IconName, Key, Place, Response, Ui};

#[derive(Default)]
pub struct Find {
    query: String,
    hits: Vec<Span>,
    current: usize,
    content: Option<u64>,
    focus: bool,
}

impl Find {
    pub fn focus(&mut self, seed: Option<String>) {
        self.focus = true;
        if let Some(query) = seed.filter(|q| !q.is_empty() && !q.contains(['\r', '\n'])) {
            self.query = query;
            self.content = None;
        }
    }

    pub fn highlights(&self, row: u64) -> impl Iterator<Item = (Span, bool)> + '_ {
        let first = self.hits.partition_point(|hit| hit.end.row < row);
        self.hits[first..]
            .iter()
            .take_while(move |hit| hit.start.row <= row)
            .enumerate()
            .map(move |(i, hit)| (*hit, first + i == self.current))
    }

    fn refresh(&mut self, screen: &mut Screen, edited: bool) {
        if !edited && self.content == Some(screen.content_revision) {
            return;
        }
        let previous = self.hits.get(self.current).copied();
        let changed = edited || self.content.is_none();
        self.content = Some(screen.content_revision);
        self.hits = text::find(screen, &self.query);
        // Keep the current absolute match when the live view scrolls, without
        // pulling the user away from a manually chosen scroll position.
        self.current = if changed {
            self.hits.len().saturating_sub(1)
        } else if let Some(old) = previous {
            self.hits
                .partition_point(|hit| hit.start < old.start)
                .min(self.hits.len().saturating_sub(1))
        } else {
            0
        };
        screen.revision += 1;
    }

    fn reveal(&self, screen: &mut Screen, rows: u16) {
        let Some(hit) = self.hits.get(self.current) else {
            return;
        };
        let top = screen.top();
        if hit.start.row < top || hit.end.row >= top + u64::from(rows) {
            let target = hit
                .start
                .row
                .saturating_sub(u64::from(rows) / 2)
                .max(screen.range().start);
            screen.scroll((i128::from(top) - i128::from(target)) as i32);
        }
        screen.reveal_column(hit.start.row, hit.start.col);
    }

    // Overlay rather than a layout row: opening Find must not resize a remote TUI.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        screen: &mut Screen,
        rows: u16,
        area: &Response,
    ) -> bool {
        let composing = !ui.input().preedit.is_empty();
        if !composing && ui.take_key(Key::Escape) {
            return false;
        }
        let shift = ui.input().shift;
        let step = !composing && ui.take_key(Key::F3);
        let (width, height) = ui.window_size();
        let w = 402f32.min(width - 24.);
        let mut close = false;
        let under = self
            .hits
            .get(self.current)
            .is_some_and(|hit| hit.start.row.saturating_sub(screen.top()) < 3);
        let y = if under { height - 60. } else { 10. };
        ui.overlay(Place::At(width - w - 12., y))
            .w(w)
            .p(6)
            .rounded(6)
            .bg(Color::hex(0x252526))
            .border(1, Color::hex(0x46464a))
            .shadow_md()
            .children(|ui| {
                ui.row().w_fill().items_center().gap(4).children(|ui| {
                    let field = ui
                        .text_input(&mut self.query)
                        .small()
                        .w_fill()
                        .icon(IconName::Search)
                        .placeholder("查找已加载的内容")
                        .response();
                    let focus = std::mem::take(&mut self.focus);
                    if focus {
                        ui.focus(&field);
                        ui.select_text(&field, 0..self.query.len());
                    }
                    let edited = field.changed();
                    self.refresh(screen, edited);
                    let count = self.hits.len();
                    let current = if count == 0 { 0 } else { self.current + 1 };
                    ui.text(format_args!("{current} / {count}"))
                        .text_sm()
                        .muted();
                    let mut button = |icon: IconName, label: &str, disabled: bool| {
                        ui.button(label)
                            .icon(icon)
                            .icon_only()
                            .small()
                            .ghost()
                            .disabled(disabled)
                            .tooltip(label)
                            .clicked()
                    };
                    let prev = button(IconName::ArrowUp, "上一个 (Shift+Enter)", count == 0);
                    let next = button(IconName::ArrowDown, "下一个 (Enter)", count == 0);
                    close = button(IconName::Close, "关闭 (Esc)", false);
                    let navigate = !composing && (field.submitted() || step || prev || next);
                    if navigate && count > 0 {
                        let backwards = prev || (shift && !next);
                        self.current =
                            (self.current + if backwards { count - 1 } else { 1 }) % count;
                        ui.focus(&field);
                        screen.revision += 1;
                    }
                    if edited || focus || navigate {
                        self.reveal(screen, rows);
                    }
                });
            });
        !close && !(ui.input().pressed && area.pressed())
    }
}
