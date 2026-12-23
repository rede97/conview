// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright 2026 ConView contributors

//! Shared CPUI window for a connected session or an in-process console.

mod activity;
mod composition;
mod connection;
mod controls;
mod find;
mod input;
pub mod native;
mod pages;
mod render;
mod scrollback;
mod taskbar;
mod terminal;
mod text;

use connection::Options;
pub use connection::{RuntimeConnector, RuntimeRequest, TerminalStream};
use cpui::{App, AppControl, Appearance, Font, Frame, Rect, Sizing, Ui};
use render::Layout;
use std::io::{self, Write};
use std::os::windows::io::AsRawHandle;
use std::process::ExitCode;
use terminal::Terminal;
use winc_pty::{input as vt, protocol::Modes};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

#[derive(Clone, Copy)]
pub enum Host {
    Adjacent,
    Embedded,
    /// Adjacent direct host by default, with an opt-in SDK adapter.
    WithRuntime(RuntimeConnector),
}

enum Launch {
    Connected(Options, Host),
    Local(&'static native::Surface, &'static dyn native::Console),
}

struct View {
    pending: Option<Launch>,
    fit_native_grid: bool,
    font: Font,
    active: Option<Session>,
}

struct Session {
    title: String,
    history_status: Option<&'static str>,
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
        if let Some(launch) = self.pending.take() {
            // The actual font and monitor scale are available only in the window.
            let (title, terminal) = match launch {
                Launch::Connected(options, program) => {
                    let terminal = if options.registered {
                        let Host::WithRuntime(connect) = program else {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "--runtime requires the ReConsole SDK build of ConView",
                            ));
                        };
                        let stream = connect(options.runtime_request(size.cols, size.rows))?;
                        Terminal::from_stream(stream, size, ui.waker(), None, None)?
                    } else {
                        let (host, file) = options.connect(size.cols, size.rows, program)?;
                        Terminal::open(file, size, ui.waker(), host)?
                    };
                    let prefix = if options.registered {
                        "ReConsole · "
                    } else {
                        ""
                    };
                    (
                        format!("{prefix}{} / {}", options.namespace, options.name),
                        terminal,
                    )
                }
                Launch::Local(surface, console) => (
                    String::from("OpenConsole"),
                    Terminal::local(surface, console, ui.waker()),
                ),
            };
            self.active = Some(Session {
                title,
                history_status: None,
                terminal,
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
        if self.fit_native_grid {
            // Native ConsoleArguments chose the initial grid. Do not overwrite it
            // with the provisional window size before seeing the first frame.
            if let Some((cols, rows)) = s.terminal.native_grid() {
                self.fit_native_grid = false;
                let grid = layout.grid();
                ui.set_window_size(
                    2. * grid.x + f32::from(cols) * layout.cell_width() + 0.5,
                    2. * grid.y + f32::from(rows) * layout.cell_height() + 0.5,
                );
            }
            s.layout = layout;
        } else if changed {
            s.terminal.resize(size, s.layout.size)?;
            s.layout = layout;
        }
        let mode = s.terminal.screen.modes;
        s.input.clear();
        let focused = ui.window_focused();
        if s.focused != focused {
            vt::focus(focused, mode, &mut s.input);
            s.focused = focused;
            s.terminal.screen.revision += 1;
        }
        let local = s.terminal.is_local();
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
            if local {
                // There is no detachable seat in traditional console mode.
                s.input.push(0x1d);
            } else {
                ui.close_window();
                return Ok(());
            }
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
            s.terminal.input(&s.input)?;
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

pub fn show_help(text: &str) {
    message(text, false);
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

fn window(
    launch: Launch,
    fonts: &[String],
    font_size: f32,
) -> Result<(), Box<dyn std::error::Error>> {
    let local = matches!(launch, Launch::Local(..));
    let window = cpui::Options::new(if local { "OpenConsole" } else { "ConView" })
        .size(900, 540)
        .min_size(if local { 32 } else { 320 }, if local { 48 } else { 180 })
        .centered()
        .appearance(Appearance::Dark)
        .fonts(render::fonts(fonts));
    cpui::run(
        window,
        View {
            font: Font::mono(font_size),
            pending: Some(launch),
            fit_native_grid: local,
            active: None,
        },
    )?;
    Ok(())
}

pub fn desktop(
    surface: &'static native::Surface,
    console: &'static dyn native::Console,
) -> ExitCode {
    result(window(
        Launch::Local(surface, console),
        &connection::default_fonts(),
        16.,
    ))
}

pub fn client(host: Host) -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_none_or(|s| s == "--help" || s == "-h")
    {
        if matches!(host, Host::WithRuntime(_)) {
            message(
                &format!("{}{}", connection::HELP, connection::RUNTIME_HELP),
                false,
            );
        } else {
            message(connection::HELP, false);
        }
        return ExitCode::SUCCESS;
    }
    result(
        Options::parse(std::env::args_os().skip(1))
            .map_err(Into::into)
            .and_then(|mut options| {
                let size = options.font_size;
                let fonts = std::mem::take(&mut options.fonts);
                window(Launch::Connected(options, host), &fonts, size)
            }),
    )
}

fn result(result: Result<(), Box<dyn std::error::Error>>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            message(&error.to_string(), true);
            ExitCode::FAILURE
        }
    }
}
