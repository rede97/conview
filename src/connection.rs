use openconsole_rs_protocol::{Secret, client, credential, pipe};
use serde_json::{Value, json};
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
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

Use the adjacent persistent OpenConsole.exe from the ReConsole Windows host
package, not the standard headless-only ConPTY host.
Closing the window detaches without terminating the session."#;

const HOST_HINT: &str = "Use the matching reconsole-tty-windows package or the persistent OpenConsole.exe built from reconsole-openconsole.";

pub const RUNTIME_HELP: &str = "\n\n  --runtime NAME   Use a ReConsole SDK registration instead of --namespace and --key-file.\n                   The SDK stores program arguments and cwd. Do not pass secrets.";

pub trait TerminalStream: Send + Sync {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize>;
    fn input(&self, data: &[u8]) -> io::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
}

pub struct RuntimeRequest<'a> {
    pub namespace: &'a str,
    pub name: &'a str,
    /// Empty for attach, otherwise the program followed by its arguments.
    pub command: &'a [OsString],
    pub history: usize,
    pub cols: u16,
    pub rows: u16,
}

pub type RuntimeConnector = fn(RuntimeRequest<'_>) -> io::Result<Arc<dyn TerminalStream>>;

pub(crate) struct Options {
    pub name: String,
    pub namespace: String,
    pub fonts: Vec<String>,
    pub font_size: f32,
    pub registered: bool,
    key_file: Option<PathBuf>,
    history: Option<usize>,
    program: Vec<OsString>,
}

pub(crate) struct Connection {
    scope: pipe::Namespace,
    name: String,
    key: Option<Secret>,
    pid: u32,
    session_id: Option<String>,
    pub activity: bool,
}

fn scrollback_id(info: &mut Value) -> io::Result<Option<String>> {
    let Some(capability) = info.get_mut("scrollback") else {
        return Ok(None);
    };
    // A malformed negotiation cannot safely fall back to unframed VT.
    let malformed = || io::Error::new(ErrorKind::InvalidData, "invalid scrollback negotiation");
    if capability["version"].as_u64() != Some(1) {
        return Err(malformed());
    }
    match capability.get_mut("session_id").map(Value::take) {
        Some(Value::String(id))
            if id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Ok(Some(id))
        }
        _ => Err(malformed()),
    }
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

pub fn default_fonts() -> Vec<String> {
    ["Consolas", "JetBrainsMono NF", "Microsoft YaHei"]
        .map(String::from)
        .into()
}

impl Options {
    pub fn parse(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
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
        let mut registered = false;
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
                Some("--namespace" | "--runtime") if namespace.is_none() => {
                    registered = flag == "--runtime";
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
                    history = Some(pipe::history_bytes(text()?)?);
                }
                _ => return Err(invalid(HELP)),
            }
        }
        if registered && key_file.is_some() {
            return Err(invalid(
                "--runtime manages credentials; do not pass --key-file",
            ));
        }
        if start && program.first().is_none_or(|arg| arg.is_empty()) {
            return Err(invalid("start requires -- PROGRAM [ARGS...]"));
        }
        Ok(Self {
            name,
            namespace: namespace.unwrap_or_else(|| pipe::DEFAULT_NAMESPACE.to_owned()),
            registered,
            fonts: fonts.unwrap_or_else(default_fonts),
            font_size: font_size.unwrap_or(16.0),
            key_file,
            history,
            program,
        })
    }

    pub fn runtime_request(&self, cols: u16, rows: u16) -> RuntimeRequest<'_> {
        RuntimeRequest {
            namespace: &self.namespace,
            name: &self.name,
            command: &self.program,
            history: self.history.unwrap_or(0),
            cols,
            rows,
        }
    }

    fn load_key(&self, scope: &pipe::Namespace) -> io::Result<Option<Secret>> {
        self.key_file
            .as_deref()
            .map(|path| credential::load(path, scope.prefix().as_bytes()))
            .transpose()
    }

    pub fn connect(
        &self,
        cols: u16,
        rows: u16,
        program: crate::Host,
    ) -> io::Result<(Arc<Connection>, File)> {
        let scope = pipe::Namespace::current(&self.namespace)?;
        if self.program.is_empty() {
            return self.attach(scope, None, cols, rows);
        }
        scope.session(&self.name, None)?;
        if !(2..=500).contains(&cols) || !(2..=300).contains(&rows) {
            return Err(invalid("invalid initial terminal dimensions"));
        }
        let mut child = self.launch(cols, rows, program)?;
        let result = self.attach(scope, Some(&mut child), cols, rows);
        // Roll back only our own launch, never a host found by name.
        if result.is_err() && child.kill().is_ok() {
            let _ = child.wait();
        }
        result
    }

    fn launch(&self, cols: u16, rows: u16, program: crate::Host) -> io::Result<Child> {
        let mut image = env::current_exe()?;
        if !matches!(program, crate::Host::Embedded) {
            image.set_file_name("OpenConsole.exe");
        }
        let mut host = Command::new(image);
        host.arg("--persistent")
            .arg(&self.name)
            .arg("--namespace")
            .arg(&self.namespace);
        if let Some(path) = &self.key_file {
            // The host generates the secret and exclusively creates its DPAPI file.
            host.arg("--key-file").arg(path);
        }
        if let Some(size) = self.history {
            host.arg("--history").arg(size.to_string());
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
            .map_err(|err| {
                if !matches!(program, crate::Host::Embedded) && err.kind() == ErrorKind::NotFound {
                    io::Error::new(
                        err.kind(),
                        format!("OpenConsole.exe not found. {HOST_HINT}"),
                    )
                } else {
                    err
                }
            })
    }

    fn attach(
        &self,
        scope: pipe::Namespace,
        mut child: Option<&mut Child>,
        cols: u16,
        rows: u16,
    ) -> io::Result<(Arc<Connection>, File)> {
        let deadline = Instant::now() + client::TIMEOUT;
        let expected = child.as_ref().map(|child| child.id());
        let mut key = None;
        loop {
            if let Some(child) = child.as_deref_mut() {
                if let Some(status) = child.try_wait()? {
                    if status.code() == Some(87) {
                        return Err(io::Error::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "OpenConsole rejected --persistent or its arguments (87). {HOST_HINT}"
                            ),
                        ));
                    }
                    return Err(io::Error::other(format!("OpenConsole exited: {status}")));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(ErrorKind::TimedOut, "OpenConsole not ready"));
                }
            }
            if self.key_file.is_some() && key.is_none() {
                // Until startup commits, the file is exclusive and delete-pending.
                match self.load_key(&scope) {
                    Ok(secret) => key = secret,
                    Err(e)
                        if child.is_some()
                            && (e.kind() == ErrorKind::NotFound
                                || matches!(
                                    e.raw_os_error().map(|v| v as u32),
                                    Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED)
                                )) =>
                    {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            // Pin a new session to our child before authenticating. For an existing
            // session the SDK verifies the returned PID against the control pipe.
            let session = scope.session(&self.name, key.as_ref())?;
            let params = json!({"cols": cols, "rows": rows, "scrollback": 1, "activity": 1});
            match client::request(session, "session.attach", params, expected, deadline) {
                Ok(mut info) => {
                    let pid = info["pid"].as_u64().expect("verified host PID") as u32;
                    let session_id = scrollback_id(&mut info)?;
                    let activity = match info.get("activity") {
                        None => false,
                        Some(v) if v.as_u64() == Some(1) => true,
                        _ => return Err(io::ErrorKind::InvalidData.into()),
                    };
                    let vt = pipe::open_overlapped(session, "vt", Some(pid))?;
                    let connection = Connection {
                        scope,
                        name: self.name.clone(),
                        key,
                        pid,
                        session_id,
                        activity,
                    };
                    return Ok((Arc::new(connection), vt));
                }
                Err(e)
                    if child.is_some()
                        && (matches!(e.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock)
                            || matches!(
                                e.raw_os_error().map(|v| v as u32),
                                Some(ERROR_PIPE_BUSY | ERROR_SEM_TIMEOUT)
                            )) =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Connection {
    pub fn has_scrollback(&self) -> bool {
        self.session_id.is_some()
    }

    pub fn open_history(
        &self,
        generation: u64,
        before: u64,
        rows: usize,
        deadline: Instant,
    ) -> io::Result<(File, &str)> {
        let id = self.session_id.as_deref().ok_or(ErrorKind::Unsupported)?;
        let session = self.scope.session(&self.name, self.key.as_ref())?;
        let pid = Some(self.pid);
        client::request(
            session,
            "session.history",
            json!({
                "format": "lines", "session_id": id, "generation": generation,
                "before": before, "rows": rows,
            }),
            pid,
            deadline,
        )?;
        Ok((pipe::open_overlapped(session, "hist", pid)?, id))
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_names_cannot_override_credentials_or_direct_namespaces() {
        let parse = |args: &str| Options::parse(args.split_whitespace().map(OsString::from));
        for conflict in [
            "attach a --runtime r --namespace n",
            "attach a --namespace n --runtime r",
            "attach a --key-file x --runtime r",
            "attach a --runtime r --key-file x",
            "attach a --runtime r --runtime s",
        ] {
            assert!(parse(conflict).is_err(), "{conflict}");
        }
        let options =
            parse("start a --runtime r --history 1MiB -- cmd.exe --runtime child").unwrap();
        assert!(options.registered);
        let request = options.runtime_request(80, 25);
        assert_eq!(request.namespace, "r");
        assert_eq!(request.history, 1 << 20);
        assert_eq!(
            request.command,
            ["cmd.exe", "--runtime", "child"].map(OsString::from)
        );
        assert!(
            !parse("start a -- cmd.exe --runtime child")
                .unwrap()
                .registered
        );
    }

    #[test]
    fn only_absent_scrollback_selects_raw_vt() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        assert_eq!(scrollback_id(&mut json!({})).unwrap(), None);
        let mut info = json!({"scrollback": {"version": 1, "session_id": ID}});
        assert_eq!(scrollback_id(&mut info).unwrap().as_deref(), Some(ID));
        for bad in [
            Value::Null,
            json!({"version": 2, "session_id": ID}),
            json!({"version": 1, "session_id": ID.to_uppercase()}),
            json!({"version": 1, "session_id": "abc"}),
            json!({"version": 1}),
        ] {
            assert!(scrollback_id(&mut json!({"scrollback": bad})).is_err());
        }
    }
}
