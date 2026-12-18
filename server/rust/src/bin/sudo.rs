//! OpenCode sudo shim.
//!
//! The llm agent calls this instead of /usr/bin/sudo. It is deliberately dumb:
//! it forwards the raw argument vector and environment to the per-session
//! broker running as the human who launched OpenCode. The broker parses sudo
//! options, shows the exact command/workdir and asks for approval, then
//! enforces the target/authentication rules.
use opencode_llm::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::exit;

const ENV_FILE: &str = "OPENCODE_LAUNCHER_FILE";

fn die(msg: &str) -> ! {
    eprintln!("sudo: {msg}");
    exit(1);
}

#[derive(Serialize)]
struct Request<'a> {
    token: &'a str,
    args: &'a [String],
    cwd: String,
    env: &'a HashMap<String, String>,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    background: bool,
}

fn main() {
    let launcher_file = env::var(ENV_FILE).unwrap_or_default();
    if launcher_file.is_empty() || !std::path::Path::new(&launcher_file).is_file() {
        die("no OpenCode launcher session; privileged commands are disabled");
    }
    let info = load_launcher(&launcher_file)
        .unwrap_or_else(|e| die(&format!("cannot read launcher metadata: {e}")));

    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string());
    let environment: HashMap<String, String> = env::vars().collect();
    let request = Request {
        token: &info.token,
        args: &args,
        cwd,
        env: &environment,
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
        if let Err(error) = reader.read_exact(&mut head) {
            die(&format!("broker request failed: {error}"));
        }
        let kind = head[0];
        let size = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut data = vec![0u8; size];
        if let Err(error) = reader.read_exact(&mut data) {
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
