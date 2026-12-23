// SPDX-License-Identifier: GPL-3.0-or-later
#![windows_subsystem = "windows"]

use conview::native::{self, Cursor, CursorShape, Modes, Surface};
use openconsole_rs_core::{self as core, Console, Display, Frame, StyleRun};
use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::{LazyLock, OnceLock};

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Local,
    Host,
    Client,
    Help,
}

// Inspect only the option prefix. ConsoleArguments still parses the original
// Windows command line, including the implicit command and quoting rules.
fn mode(mut args: impl Iterator<Item = OsString>) -> Mode {
    let mut first = true;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("start" | "attach") if first => return Mode::Client,
            Some("-h" | "--help") if first => return Mode::Help,
            Some("--persistent") if first => return Mode::Host,
            Some("--headless") => return Mode::Host,
            Some(
                "--server" | "--signal" | "--width" | "--height" | "--feature"
                | "--textMeasurement",
            ) => {
                args.next();
            }
            Some(
                "--inheritcursor" | "--ambiguousIsWide" | "-ForceNoHandoff" | "-ForceV1"
                | "-Embedding",
            ) => {}
            Some(s) if s.starts_with("0x") || s.starts_with(r"\??\") => {}
            _ => break,
        }
        first = false;
    }
    Mode::Local
}

struct Desktop(Surface);
struct Input(&'static Console);

impl native::Console for Input {
    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.0.local_input(bytes)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.0.resize(cols.into(), rows.into())
    }
}

fn styles(runs: &[StyleRun]) -> impl ExactSizeIterator<Item = native::StyleRun> {
    runs.iter().map(|r| {
        let s = r.style;
        native::StyleRun {
            offset: r.offset,
            flags: s.flags,
            foreground: s.fg,
            background: s.bg,
            underline: s.underline,
        }
    })
}

impl Display for Desktop {
    fn clear_scrollback(&self) {
        self.0.clear_scrollback();
    }

    fn scroll(&self, text: &str, wrapped: bool, runs: &[StyleRun]) {
        self.0.scroll(text, wrapped, styles(runs));
    }
    fn row(&self, index: u16, text: &str, wrapped: bool, runs: &[StyleRun]) {
        self.0.row(index, text, wrapped, styles(runs));
    }
    fn present(&self, frame: Frame) {
        let cursor = Cursor {
            row: frame.y,
            col: frame.x,
            visible: frame.cursor != 0,
            blink: false,
            shape: match frame.cursor {
                2 => CursorShape::Underline,
                3 => CursorShape::Bar,
                _ => CursorShape::Block,
            },
        };
        // The shared UI encodes input using Winc's mode vocabulary. It does
        // not instantiate a Winc VT parser for a native console.
        let mut modes = Modes::default();
        for (bit, flag) in [
            Modes::ALT_SCREEN,
            Modes::REVERSE,
            Modes::BRACKETED_PASTE,
            Modes::APP_CURSOR,
            Modes::APP_KEYPAD,
            0,
            Modes::FOCUS,
            Modes::MOUSE_PRESS,
            Modes::MOUSE_DRAG,
            Modes::MOUSE_MOTION,
            Modes::MOUSE_SGR,
            0,
            Modes::ALT_SCROLL,
        ]
        .into_iter()
        .enumerate()
        {
            modes.set(flag, frame.modes & (1 << bit) != 0);
        }
        use native::ActivityKind;
        let kind = match frame.activity {
            core::Activity::Idle => ActivityKind::Idle,
            core::Activity::Progress => ActivityKind::Progress,
            core::Activity::Error => ActivityKind::Error,
            core::Activity::Indeterminate => ActivityKind::Busy,
            core::Activity::Paused => ActivityKind::Paused,
            core::Activity::Succeeded => ActivityKind::Success,
            core::Activity::Failed => ActivityKind::Failure,
            core::Activity::Finished => ActivityKind::Finished,
        };
        self.0.present(
            frame.cols,
            frame.rows,
            cursor,
            modes,
            native::Activity {
                kind,
                value: frame.percent,
            },
        );
    }
}

fn main() -> ExitCode {
    match mode(std::env::args_os().skip(1)) {
        Mode::Host => reconsole_tty_windows::run(),
        Mode::Client => conview::client(conview::DirectHost::Embedded),
        Mode::Help => {
            conview::show_help(
                "openconsole-cpui [--width W] [--height H] [--] [PROGRAM [ARGS...]]\nopenconsole-cpui --headless [OPTIONS] -- PROGRAM [ARGS...]\nopenconsole-cpui --persistent NAME [OPTIONS] -- PROGRAM [ARGS...]\nopenconsole-cpui start NAME [OPTIONS] -- PROGRAM [ARGS...]\nopenconsole-cpui attach NAME [OPTIONS]\n\nWithout a command, start cmd.exe. Closing a local window ends its console. Named sessions detach instead. Use -- before a program named start or attach.\n\nDirect: --namespace NS [--key-file PATH] (self-hosted).\nRegistered: --runtime NAME (adjacent persistent OpenConsole.exe, arguments stored by SDK).",
            );
            ExitCode::SUCCESS
        }
        Mode::Local => {
            static DISPLAY: LazyLock<Desktop> = LazyLock::new(|| Desktop(Surface::default()));
            static INPUT: OnceLock<Input> = OnceLock::new();
            core::run_local(&*DISPLAY, |console| {
                let result = conview::desktop(&DISPLAY.0, INPUT.get_or_init(|| Input(console)));
                console.terminate();
                std::process::exit(i32::from(result != ExitCode::SUCCESS))
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_options_never_select_host_mode() {
        let route = |s: &str| mode(s.split_whitespace().map(OsString::from));
        for args in [
            "",
            "-- start x",
            "-- attach x",
            "cmd /c echo --headless",
            "--width 80 -- node --persistent",
            "--feature pty -ForceNoHandoff cmd --headless",
        ] {
            assert_eq!(route(args), Mode::Local, "{args}");
        }
        for args in [
            "--headless --server 0x12 --signal 0x18",
            "--width 80 --height 25 --headless -- cmd",
            "--persistent a -- cmd",
        ] {
            assert_eq!(route(args), Mode::Host, "{args}");
        }
        assert_eq!(route("attach work"), Mode::Client);
        assert_eq!(route("start work -- cmd"), Mode::Client);
    }
}
