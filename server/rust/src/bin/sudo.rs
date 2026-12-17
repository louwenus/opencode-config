//! OpenCode sudo shim.
//!
//! The llm agent calls this instead of /usr/bin/sudo. It forwards the request
//! to the per-session broker running as the human who launched OpenCode; the
//! broker shows the exact command and asks for approval. Only the launcher
//! account and root (if the launcher is in wheel) are valid targets.
use opencode_llm::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::exit;

const ENV_FILE: &str = "OPENCODE_LAUNCHER_FILE";

const REFUSE: &[&str] = &[
    "-i", "--login", "-s", "--shell", "-l", "--list", "-v", "--validate",
    "-k", "--reset-timestamp", "-K", "--remove-timestamp", "-e", "--edit",
    "-g", "--group", "-h", "--host", "-r", "--role", "-t", "--type",
    "-U", "--other-user", "-C", "--close-from", "-R", "--chroot",
    "-P", "--preserve-groups",
];

fn die(msg: &str) -> ! {
    eprintln!("sudo: {msg}");
    exit(1);
}

fn refused(arg: &str) -> bool {
    if REFUSE.contains(&arg) {
        return true;
    }
    REFUSE.iter().any(|opt| {
        opt.starts_with("--") && arg.starts_with(&format!("{opt}="))
    })
}

#[derive(Default)]
struct Parsed {
    target: Option<String>,
    options: Vec<String>,
    env: Option<HashMap<String, String>>,
    preserve_env: bool,
    non_interactive: bool,
    prompt: Option<String>,
    background: bool,
    no_tty: bool,
    chdir: Option<String>,
    command: Vec<String>,
}

fn parse_args(argv: &[String]) -> Parsed {
    let mut parsed = Parsed::default();
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            parsed.command = argv[i + 1..].to_vec();
            return parsed;
        }
        if arg == "-u" || arg == "--user" {
            if i + 1 >= argv.len() {
                die(&format!("{arg} needs a value"));
            }
            parsed.target = Some(argv[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--user=") {
            parsed.target = Some(value.to_string());
            i += 1;
            continue;
        }
        if arg == "-n" || arg == "--non-interactive" {
            parsed.non_interactive = true;
            i += 1;
            continue;
        }
        if arg == "-p" || arg == "--prompt" {
            if i + 1 >= argv.len() {
                die(&format!("{arg} needs a value"));
            }
            parsed.prompt = Some(argv[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--prompt=") {
            parsed.prompt = Some(value.to_string());
            i += 1;
            continue;
        }
        if arg == "-A" || arg == "--askpass" || arg == "-S" || arg == "--stdin" {
            i += 1;
            continue;
        }
        if arg == "-D" || arg == "--chdir" {
            if i + 1 >= argv.len() {
                die(&format!("{arg} needs a value"));
            }
            parsed.chdir = Some(argv[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--chdir=") {
            parsed.chdir = Some(value.to_string());
            i += 1;
            continue;
        }
        if arg == "-b" || arg == "--background" {
            parsed.background = true;
            i += 1;
            continue;
        }
        if arg == "-T" || arg == "--command-timeout" {
            // sudo's -T takes a timeout value; the broker does not enforce it,
            // but consume the value so the command is parsed cleanly.
            if i + 1 >= argv.len() {
                die(&format!("{arg} needs a value"));
            }
            i += 2;
            continue;
        }
        if arg.starts_with("--command-timeout=") {
            i += 1;
            continue;
        }
        if arg == "--no-tty" {
            parsed.no_tty = true;
            i += 1;
            continue;
        }
        if arg == "-E" || arg == "--preserve-env" {
            parsed.preserve_env = true;
            parsed.env = Some(env::vars().collect());
            i += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--preserve-env=") {
            parsed.preserve_env = true;
            let names: Vec<&str> = value.split(',').filter(|n| !n.is_empty()).collect();
            let mut selected = HashMap::new();
            for (key, val) in env::vars() {
                if names.contains(&key.as_str()) {
                    selected.insert(key, val);
                }
            }
            parsed.env = Some(selected);
            i += 1;
            continue;
        }
        if refused(arg) {
            die(&format!("option {arg} is not supported by the OpenCode sudo shim"));
        }
        if arg.starts_with('-') && arg != "-" {
            parsed.options.push(arg.to_string());
            i += 1;
            continue;
        }
        parsed.command = argv[i..].to_vec();
        return parsed;
    }
    die("no command given");
}

#[derive(Serialize)]
struct Request<'a> {
    token: &'a str,
    target: &'a str,
    command: &'a [String],
    options: &'a [String],
    cwd: String,
    env: Option<HashMap<String, String>>,
    preserve_env: bool,
    non_interactive: bool,
    prompt: Option<String>,
    background: bool,
    no_tty: bool,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    background: bool,
}

fn read_exact(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    reader.read_exact(buf)
}

fn main() {
    let launcher_file = env::var(ENV_FILE).unwrap_or_default();
    if launcher_file.is_empty() || !std::path::Path::new(&launcher_file).is_file() {
        die("no OpenCode launcher session; privileged commands are disabled");
    }
    let info = load_launcher(&launcher_file).unwrap_or_else(|e| die(&format!("cannot read launcher metadata: {e}")));

    let mut parsed = parse_args(&env::args().skip(1).collect::<Vec<_>>());
    let target = match parsed.target.as_deref() {
        None | Some("root") => "root".to_string(),
        Some(name) if name == info.user => info.user.clone(),
        Some(_name) => die(&format!(
            "only the launcher ({}) or root may be targeted",
            info.user
        )),
    };
    if parsed.command.is_empty() {
        die("no command given");
    }

    let cwd = parsed.chdir.take().unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string())
    });
    let request = Request {
        token: &info.token,
        target: &target,
        command: &parsed.command,
        options: &parsed.options,
        cwd,
        env: parsed.env,
        preserve_env: parsed.preserve_env,
        non_interactive: parsed.non_interactive,
        prompt: parsed.prompt,
        background: parsed.background,
        no_tty: parsed.no_tty,
    };

    let stream = UnixStream::connect(&info.socket).unwrap_or_else(|e| {
        die(&format!(
            "broker request failed: cannot connect to {}: {e}",
            info.socket
        ))
    });
    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(error) => die(&format!("broker request failed: {error}")),
    };
    let mut reader = BufReader::new(stream);
    let mut line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(error) => die(&format!("cannot encode request: {error}")),
    };
    line.push(b'\n');
    if let Err(error) = writer.write_all(&line) {
        die(&format!("broker request failed: {error}"));
    }

    let mut reply_line = String::new();
    if let Err(error) = reader.read_line(&mut reply_line) {
        die(&format!("broker request failed: {error}"));
    }
    if reply_line.is_empty() {
        die("broker request failed: broker closed before replying");
    }
    let reply: Reply = serde_json::from_str(&reply_line)
        .unwrap_or_else(|e| die(&format!("broker request failed: invalid reply: {e}")));
    if !reply.ok {
        die(reply.error.as_deref().unwrap_or("request denied"));
    }
    if reply.background {
        return;
    }

    loop {
        let mut head = [0u8; 5];
        if let Err(error) = read_exact(&mut reader, &mut head) {
            die(&format!("broker request failed: {error}"));
        }
        let kind = head[0];
        let size = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut data = vec![0u8; size];
        if let Err(error) = read_exact(&mut reader, &mut data) {
            die(&format!("broker request failed: {error}"));
        }
        match kind {
            b'O' => {
                let _ = io::stdout().write_all(&data);
                let _ = io::stdout().flush();
            }
            b'E' => {
                let _ = io::stderr().write_all(&data);
                let _ = io::stderr().flush();
            }
            b'X' => {
                if data.len() < 4 {
                    die("broker request failed: bad exit frame");
                }
                let code = i32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                exit(code);
            }
            _ => die(&format!("broker request failed: unknown frame {kind}")),
        }
    }
}
