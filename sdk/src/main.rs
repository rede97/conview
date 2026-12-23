// SPDX-License-Identifier: GPL-3.0-or-later
#![windows_subsystem = "windows"]

use conview::{Host, RuntimeRequest, TerminalStream};
use reconsole::{Runtime, Terminal};
use std::io;
use std::sync::Arc;

struct Registered(Terminal);

impl TerminalStream for Registered {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf, u32::MAX)
    }

    fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.0.input(bytes)
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.0.resize(cols, rows)
    }
}

fn connect(request: RuntimeRequest<'_>) -> io::Result<Arc<dyn TerminalStream>> {
    let runtime = Runtime::open(request.namespace)?;
    let session = if let Some((program, args)) = request.command.split_first() {
        fn unicode(arg: &std::ffi::OsString) -> io::Result<&str> {
            arg.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ReConsole registration requires Unicode arguments",
                )
            })
        }
        let args = args.iter().map(unicode).collect::<io::Result<Vec<_>>>()?;
        // `start` must not silently attach to another program with this name.
        runtime
            .session(request.name)
            .history(request.history)
            .start(unicode(program)?, &args)?
    } else {
        runtime.get(request.name)?
    };
    // Release only the seat on window close. A registration can outlive both
    // this client and the program; it is never forgotten implicitly.
    let stream = session.attach_sized(request.cols, request.rows)?;
    Ok(Arc::new(Registered(stream)))
}

fn main() -> std::process::ExitCode {
    conview::client(Host::WithRuntime(connect))
}
