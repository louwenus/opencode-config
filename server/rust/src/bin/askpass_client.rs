//! Askpass helper for sudo: asks the launcher's local graphical broker for the
//! password over the forwarded private Unix socket.
//!
//! Exit status:
//!   0  password printed on stdout
//!   1  user cancelled the local password dialog
//!   2  local broker unavailable / unusable (caller should fall back)
use opencode_llm::*;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let prompt = if args.is_empty() {
        "Password:".to_string()
    } else {
        args.join(" ")
    };
    let launcher = env::var("OPENCODE_ASKPASS_LAUNCHER")
        .or_else(|_| env::var("OPENCODE_LAUNCHER_USER"))
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("SUDO_USER")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| current_username().unwrap_or_default());
    let request = LocalApprovalRequest {
        kind: "askpass".to_string(),
        launcher: launcher.clone(),
        host: hostname(),
        target: String::new(),
        command: String::new(),
        extra: None,
        session_id: env::var("OPENCODE_SESSION_DIR")
            .ok()
            .and_then(|path| {
                std::path::Path::new(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            }),
        prompt: Some(prompt),
    };
    let mut line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(_) => std::process::exit(2),
    };
    line.push(b'\n');

    for socket in local_broker_sockets(&launcher) {
        if !socket.exists() {
            continue;
        }
        let Ok(mut stream) = UnixStream::connect(&socket) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(PROMPT_TIMEOUT + 15)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        if stream.write_all(&line).is_err() {
            continue;
        }
        let _ = stream.flush();
        let mut reader = BufReader::new(stream);
        let mut reply_line = String::new();
        if reader.read_line(&mut reply_line).is_err() || reply_line.trim().is_empty() {
            continue;
        }
        let Ok(reply) = serde_json::from_str::<LocalApprovalReply>(&reply_line) else {
            continue;
        };
        match reply.decision.as_str() {
            "password" => {
                if let Some(password) = reply.password {
                    if writeln!(std::io::stdout(), "{password}").is_err() {
                        std::process::exit(2);
                    }
                    std::process::exit(0);
                }
            }
            "cancelled" => std::process::exit(1),
            _ => continue,
        }
    }
    std::process::exit(2);
}
