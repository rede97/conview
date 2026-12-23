use reconsole::windows::{DirectAuth, DirectHost, DirectSession};
use reconsole::{Runtime, View};
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::PathBuf;

pub const HELP: &str = r#"conview attach NAME [OPTIONS]
conview start NAME [OPTIONS] [--history SIZE] -- PROGRAM [ARGS...]

  --namespace NS   Direct session namespace (default: default)
  --runtime NAME   Registered session, instead of --namespace and --key-file.
                   The SDK stores arguments and cwd. Do not pass secrets.
  --key-file PATH  Read a local key file, or create a new one on start
  --font LIST      Ordered families, e.g. "Consolas, 'JetBrainsMono NF', 微软雅黑"
  --font-size N    Logical pixels, 8 to 36 (default: 16)
  --history SIZE   Host history budget in bytes, KiB or MiB (start only)

Use the adjacent persistent OpenConsole.exe from the ReConsole Windows host
package, not the standard headless-only ConPTY host.
Closing the window detaches without terminating the session."#;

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
            .filter(|name| reconsole::valid_name(name) && !name.starts_with("--"))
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
                    history = Some(reconsole::parse_history(text()?)?);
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
            namespace: namespace.unwrap_or_else(|| "default".to_owned()),
            registered,
            fonts: fonts.unwrap_or_else(default_fonts),
            font_size: font_size.unwrap_or(16.0),
            key_file,
            history,
            program,
        })
    }

    pub fn connect(&self, cols: u16, rows: u16, host: DirectHost) -> io::Result<View> {
        if self.registered {
            let runtime = Runtime::open(&self.namespace)?;
            let session = if let Some((program, args)) = self.program.split_first() {
                fn unicode(arg: &OsString) -> io::Result<&str> {
                    arg.to_str()
                        .ok_or_else(|| invalid("ReConsole registration requires Unicode arguments"))
                }
                let args = args.iter().map(unicode).collect::<io::Result<Vec<_>>>()?;
                // `start` never silently reuses a registration or takes over a seat.
                runtime
                    .session(&self.name)
                    .history(self.history.unwrap_or(0))
                    .start(unicode(program)?, &args)?
            } else {
                runtime.get(&self.name)?
            };
            return session.attach_view(cols, rows);
        }

        let auth = match self.key_file.as_deref() {
            Some(path) => DirectAuth::KeyFile(path),
            None => DirectAuth::User,
        };
        let direct = DirectSession::new(&self.namespace, &self.name, auth, host)?;
        if self.program.is_empty() {
            direct.attach_view(cols, rows)
        } else {
            direct.start_view(&self.program, self.history.unwrap_or(0), cols, rows)
        }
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
        assert_eq!(options.namespace, "r");
        assert_eq!(options.history, Some(1 << 20));
        assert_eq!(
            options.program,
            ["cmd.exe", "--runtime", "child"].map(OsString::from)
        );
        assert!(
            !parse("start a -- cmd.exe --runtime child")
                .unwrap()
                .registered
        );
    }

    #[test]
    fn direct_key_path_and_child_arguments_stay_separate() {
        let options = Options::parse(
            [
                "start",
                "work",
                "--key-file",
                "a b.key",
                "--",
                "cmd.exe",
                "--key-file",
                "child.key",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap();
        assert!(!options.registered);
        assert_eq!(options.key_file, Some(PathBuf::from("a b.key")));
        assert_eq!(
            options.program,
            ["cmd.exe", "--key-file", "child.key"].map(OsString::from)
        );
    }
}
