use openconsole_protocol::{Secret, client, credential, pipe};
use serde_json::json;
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, ERROR_SHARING_VIOLATION,
};
use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

pub const HELP: &str = r#"conview attach NAME [OPTIONS]
conview start NAME [OPTIONS] [--history SIZE] -- PROGRAM [ARGS...]

  --namespace NS   Session namespace (default: default)
  --key-file PATH  Read a local key file, or create a new one on start
  --font LIST      Ordered families, e.g. "Consolas, 'JetBrainsMono NF', 微软雅黑"
  --font-size N    Logical pixels, 8 to 36 (default: 16)
  --history SIZE   Host history budget in bytes, KiB or MiB (start only)

Closing the window detaches without terminating the session."#;

pub(crate) struct Options {
    pub name: String,
    pub namespace: String,
    pub fonts: Vec<String>,
    pub font_size: f32,
    key_file: Option<PathBuf>,
    history: Option<OsString>,
    program: Vec<OsString>,
}

pub(crate) struct Connection {
    scope: pipe::Namespace,
    name: String,
    key: Option<Secret>,
    pid: u32,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn font_list(mut list: &str) -> io::Result<Vec<String>> {
    let mut fonts = Vec::new();
    loop {
        list = list.trim_start();
        let (family, rest) = match list.chars().next() {
            Some(quote @ ('\'' | '"')) => list[1..]
                .split_once(quote)
                .ok_or_else(|| invalid("unclosed font family quote"))?,
            _ => list.split_at(list.find(',').unwrap_or(list.len())),
        };
        let family = family.trim();
        if family.is_empty() {
            return Err(invalid("expected a font family"));
        }
        fonts.push(family.to_owned());
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(fonts);
        }
        list = rest
            .strip_prefix(',')
            .ok_or_else(|| invalid("expected a comma between font families"))?;
    }
}

impl Options {
    pub fn parse() -> io::Result<Self> {
        let mut args = env::args_os().skip(1);
        let start = match args.next().as_deref().and_then(|arg| arg.to_str()) {
            Some("start") => true,
            Some("attach") => false,
            _ => return Err(invalid(HELP)),
        };
        let name = args
            .next()
            .and_then(|arg| arg.into_string().ok())
            .filter(|name| pipe::valid_name(name) && !name.starts_with("--"))
            .ok_or_else(|| invalid("expected a session name"))?;
        let mut namespace = None;
        let mut key_file = None;
        let mut fonts = None;
        let mut font_size = None;
        let mut history = None;
        let mut program = Vec::new();
        while let Some(flag) = args.next() {
            if start && flag == "--" {
                program = args.collect();
                break;
            }
            let value = args
                .next()
                .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"--"))
                .ok_or_else(|| invalid(HELP))?;
            let text = || {
                value
                    .to_str()
                    .ok_or_else(|| invalid("expected Unicode text"))
            };
            match flag.to_str() {
                Some("--namespace") if namespace.is_none() => {
                    namespace = Some(
                        value
                            .into_string()
                            .map_err(|_| invalid("invalid namespace"))?,
                    );
                }
                Some("--key-file") if key_file.is_none() => key_file = Some(PathBuf::from(value)),
                Some("--font") if fonts.is_none() => fonts = Some(font_list(text()?)?),
                Some("--font-size") if font_size.is_none() => {
                    let size = text()?
                        .parse::<f32>()
                        .ok()
                        .filter(|n| (8.0..=36.0).contains(n))
                        .ok_or_else(|| invalid("expected --font-size between 8 and 36"))?;
                    font_size = Some(size);
                }
                Some("--history") if start && history.is_none() => {
                    pipe::history_bytes(text()?)?;
                    history = Some(value);
                }
                _ => return Err(invalid(HELP)),
            }
        }
        if start && program.first().is_none_or(|arg| arg.is_empty()) {
            return Err(invalid("start requires -- PROGRAM [ARGS...]"));
        }
        Ok(Self {
            name,
            namespace: namespace.unwrap_or_else(|| pipe::DEFAULT_NAMESPACE.to_owned()),
            fonts: fonts.unwrap_or_else(|| {
                ["Consolas", "JetBrainsMono NF", "Microsoft YaHei"]
                    .map(String::from)
                    .into()
            }),
            font_size: font_size.unwrap_or(16.0),
            key_file,
            history,
            program,
        })
    }

    fn load_key(&self, scope: &pipe::Namespace) -> io::Result<Option<Secret>> {
        self.key_file
            .as_deref()
            .map(|path| credential::load(path, scope.prefix().as_bytes()))
            .transpose()
    }

    pub fn connect(&self, cols: u16, rows: u16) -> io::Result<(Connection, File)> {
        let scope = pipe::Namespace::current(&self.namespace)?;
        let (pid, key, vt) = if self.program.is_empty() {
            let key = self.load_key(&scope)?;
            let session = scope.session(&self.name, key.as_ref())?;
            let (pid, vt) = client::attach(session, json!({"cols": cols, "rows": rows}))?;
            (pid, key, vt)
        } else {
            scope.session(&self.name, None)?;
            if !(2..=500).contains(&cols) || !(2..=300).contains(&rows) {
                return Err(invalid("invalid initial terminal dimensions"));
            }
            let mut child = self.launch(cols, rows)?;
            match self.attach_new(&scope, &mut child, cols, rows) {
                Ok((key, vt)) => (child.id(), key, vt),
                Err(error) => {
                    // Roll back only our own launch, never a host found by name.
                    if child.kill().is_ok() {
                        let _ = child.wait();
                    }
                    return Err(error);
                }
            }
        };
        let connection = Connection {
            scope,
            name: self.name.clone(),
            key,
            pid,
        };
        Ok((connection, vt))
    }

    fn launch(&self, cols: u16, rows: u16) -> io::Result<Child> {
        let mut host = Command::new(env::current_exe()?.with_file_name("OpenConsole.exe"));
        host.arg("--persistent")
            .arg(&self.name)
            .arg("--namespace")
            .arg(&self.namespace);
        if let Some(path) = &self.key_file {
            // The host generates the secret and exclusively creates its DPAPI file.
            host.arg("--key-file").arg(path);
        }
        if let Some(size) = &self.history {
            host.arg("--history").arg(size);
        }
        host.arg("--width")
            .arg(cols.to_string())
            .arg("--height")
            .arg(rows.to_string())
            .arg("--")
            .args(&self.program)
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }

    fn attach_new(
        &self,
        scope: &pipe::Namespace,
        child: &mut Child,
        cols: u16,
        rows: u16,
    ) -> io::Result<(Option<Secret>, File)> {
        let deadline = Instant::now() + client::TIMEOUT;
        let pid = Some(child.id());
        let mut key = None;
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!("OpenConsole exited: {status}")));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "OpenConsole not ready"));
            }
            if self.key_file.is_some() && key.is_none() {
                // Until startup commits, the file is exclusive and delete-pending.
                match self.load_key(scope) {
                    Ok(secret) => key = secret,
                    Err(e)
                        if e.kind() == ErrorKind::NotFound
                            || matches!(
                                e.raw_os_error().map(|v| v as u32),
                                Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                            ) =>
                    {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            // Attach itself checks readiness. Pin both channels before authenticating
            // so a duplicate name cannot redirect the new view to an existing host.
            let session = scope.session(&self.name, key.as_ref())?;
            let params = json!({"cols": cols, "rows": rows});
            match client::request(session, "session.attach", params, pid, deadline) {
                Ok(_) => {
                    let vt = pipe::open_overlapped(session, "vt", pid)?;
                    return Ok((key, vt));
                }
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock)
                        || matches!(
                            e.raw_os_error().map(|v| v as u32),
                            Some(ERROR_PIPE_BUSY | ERROR_SEM_TIMEOUT)
                        ) =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Connection {
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        client::request(
            self.scope.session(&self.name, self.key.as_ref())?,
            "session.resize",
            json!({"cols": cols, "rows": rows}),
            Some(self.pid),
            Instant::now() + client::TIMEOUT,
        )?;
        Ok(())
    }
}
