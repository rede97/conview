// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright 2026 ConView contributors

#![windows_subsystem = "windows"]

mod activity;
mod composition;
mod connection;
mod controls;
mod find;
mod input;
mod pages;
mod render;
mod scrollback;
mod taskbar;
mod terminal;
mod text;

use connection::{Connection, Options};
use cpui::{App, AppControl, Appearance, Font, Frame, Rect, Sizing, Ui};
use openconsole_rs_protocol::pipe;
use render::Layout;
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::process::ExitCode;
use std::sync::Arc;
use terminal::Terminal;
use winc_pty::{input as vt, protocol::Modes};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

struct View {
    pending: Option<Options>,
    font: Font,
    active: Option<Session>,
}

struct Session {
    title: String,
    history_status: Option<&'static str>,
    host: Arc<Connection>,
    terminal: Terminal,
    layout: Layout,
    focused: bool,
    blink_hidden: bool,
    activity: activity::Activity,
    taskbar: taskbar::Taskbar,
    title_dirty: bool,
    controls: controls::Controls,
    input: Vec<u8>,
}

impl Session {
    // App::update also runs for minimized windows. Don't defer taskbar updates
    // until a paint, and never flash for a restored status.
    fn update(&mut self) -> io::Result<Option<std::time::Duration>> {
        let delay = self.terminal.update()?;
        let notify = std::mem::take(&mut self.terminal.notify);
        let changed = self.terminal.activity != self.activity;
        if changed {
            self.activity = self.terminal.activity;
            self.title_dirty = true;
            self.terminal.screen.revision += 1;
        }
        if notify || changed {
            self.taskbar.set(self.activity, notify);
        }
        Ok(delay)
    }
}

impl View {
    fn frame(&mut self, ui: &mut Ui<'_>) -> io::Result<()> {
        let layout = Layout::new(ui, self.font);
        let size = layout.size;
        let changed = self.active.as_ref().is_none_or(|s| s.layout != layout);
        if let Some(options) = self.pending.take() {
            // The actual font and monitor scale are available only in the window.
            let (host, file) = options.connect(size.cols, size.rows)?;
            self.active = Some(Session {
                title: format!("{} / {}", options.namespace, options.name),
                history_status: None,
                terminal: Terminal::open(file, size, ui.waker(), &host)?,
                host,
                layout,
                focused: ui.window_focused(),
                blink_hidden: false,
                activity: activity::Activity::default(),
                taskbar: taskbar::Taskbar::default(),
                title_dirty: true,
                controls: controls::Controls::default(),
                input: Vec::new(),
            });
        }
        let s = self.active.as_mut().unwrap();
        s.taskbar.bind(ui);
        // Drain queued output at the old size. A redraw triggered by resize must
        // be parsed only after both ends have switched to the new grid.
        if let Some(delay) = s.update()? {
            ui.request_repaint_after(delay);
        }
        if s.terminal.screen.closed {
            ui.close_window();
            return Ok(());
        }
        if changed {
            let old = s.layout.size;
            if old.cols != size.cols || old.rows != size.rows {
                s.host.resize(size.cols, size.rows)?;
            }
            s.layout = layout;
            s.terminal.screen.resize(size);
        }
        let mode = s.terminal.screen.modes;
        s.input.clear();
        let focused = ui.window_focused();
        if s.focused != focused {
            vt::focus(focused, mode, &mut s.input);
            s.focused = focused;
            s.terminal.screen.revision += 1;
        }
        let screen = &mut s.terminal.screen;
        // Idle windows without visible blinking text need no timer.
        let blink = focused
            && (0..usize::from(size.rows)).any(|row| {
                screen
                    .line(row)
                    .runs
                    .iter()
                    .any(|run| run.style.attrs.has(winc_pty::protocol::Attrs::BLINK))
            });
        let hidden = if blink {
            let ms = ui.elapsed().as_millis() as u64;
            ui.request_repaint_after(std::time::Duration::from_millis(500 - ms % 500));
            ms % 1000 >= 500
        } else {
            false
        };
        if s.blink_hidden != hidden {
            s.blink_hidden = hidden;
            screen.revision += 1;
        }
        let revision = screen.revision;
        let area = ui
            .custom_area(0, Sizing::FILL, Sizing::FILL)
            .opaque()
            .revision(screen.revision)
            .keys(input::KEYS)
            .ime();
        let area = if mode.has(Modes::MOUSE_MOTION) {
            area.track_pointer()
        } else {
            area
        }
        .response();
        if s.controls.update(ui, &area, layout, screen, &mut s.input) {
            ui.close_window();
            return Ok(());
        }
        let status = screen.history_status();
        if changed || s.title_dirty || s.history_status != status {
            s.title_dirty = false;
            s.history_status = status;
            let suffix = status.unwrap_or_default();
            let separator = if status.is_some() { "    ·    " } else { "" };
            ui.set_title(format_args!(
                "{}{}    ·    {} × {}{separator}{suffix}    —    ConView",
                s.activity, s.title, size.cols, size.rows
            ));
        }
        if screen.revision != revision {
            ui.request_repaint();
        }
        if !s.input.is_empty() {
            pipe::write_all(&s.terminal.stream, &s.input, 1000)?;
            if s.input.capacity() > 65536 {
                s.input = Vec::new();
            }
        }
        Ok(())
    }
}

impl App for View {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Err(error) = self.frame(ui) {
            message(&error.to_string(), true);
            std::process::exit(1);
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if app.windows().is_empty() {
            app.quit();
        } else if let Some(s) = &mut self.active {
            // Even a minimized TUI may be blocked on a device query.
            if let Err(e) = s.update() {
                message(&e.to_string(), true);
                app.quit();
            } else if s.terminal.screen.closed {
                app.quit();
            }
        }
    }

    fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
        if let Some(s) = &self.active {
            s.layout.paint(
                frame,
                rect,
                &s.terminal.screen,
                s.focused,
                s.blink_hidden,
                &s.controls,
            );
            s.activity.paint(frame, rect);
        }
    }
}

fn message(text: &str, error: bool) {
    if !io::stderr().as_raw_handle().is_null() {
        let _ = writeln!(io::stderr(), "{text}");
    } else {
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "ConView\0".encode_utf16().collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                if error { MB_ICONERROR } else { MB_OK },
            );
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os()
        .nth(1)
        .is_none_or(|s| s == "--help" || s == "-h")
    {
        message(connection::HELP, false);
        return Ok(());
    }
    let options = Options::parse()?;
    let window = cpui::Options::new("ConView")
        .size(900, 540)
        .min_size(320, 180)
        .centered()
        .appearance(Appearance::Dark)
        .fonts(render::fonts(&options.fonts));
    cpui::run(
        window,
        View {
            font: Font::mono(options.font_size),
            pending: Some(options),
            active: None,
        },
    )?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            message(&error.to_string(), true);
            ExitCode::FAILURE
        }
    }
}
