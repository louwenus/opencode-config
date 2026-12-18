//! Askpass helper for sudo: asks the launcher's local graphical broker for the
//! password over the forwarded private Unix socket.
//!
//! Exit status:
//!   0  password printed on stdout
//!   1  user cancelled (or sudo no longer needs the password, e.g. fingerprint)
//!   2  local broker unavailable / unusable (caller should fall back)
use opencode_llm::*;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn proc_stat(pid: u32) -> Option<(u32, String)> {
    let data = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = data.find('(')?;
    let close = data.rfind(')')?;
    let comm = data.get(open + 1..close)?.to_string();
    let rest = data.get(close + 2..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some((ppid, comm))
}

/// Return `(sudo_pid, askpass_shell_pid)` when running under sudo, where
/// `askpass_shell_pid` is the direct child of sudo on our ancestry path.
fn sudo_ancestry() -> Option<(u32, u32)> {
    let mut probe = unsafe { libc::getppid() } as u32;
    let mut direct_child: Option<u32> = None;
    for _ in 0..8 {
        if probe <= 1 {
            break;
        }
        let (ppid, comm) = proc_stat(probe)?;
        if comm == "sudo" {
            return Some((probe, direct_child.unwrap_or(probe)));
        }
        direct_child = Some(probe);
        probe = ppid;
    }
    None
}

fn proc_children(pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return children;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(child_pid) = name.parse::<u32>() else {
            continue;
        };
        if let Some((ppid, _)) = proc_stat(child_pid) {
            if ppid == pid {
                children.push(child_pid);
            }
        }
    }
    children
}

/// True while sudo is still waiting for authentication. Once sudo has
/// authenticated (for example via fingerprint) it starts the requested command
/// as another child, or exits; either way the password dialog is no longer
/// needed.
fn sudo_still_waiting(sudo_pid: u32, askpass_pid: u32) -> bool {
    let Some((_, comm)) = proc_stat(sudo_pid) else {
        return false;
    };
    if comm != "sudo" {
        return false;
    }
    for child in proc_children(sudo_pid) {
        if child != askpass_pid {
            return false;
        }
    }
    true
}

/// True if the reader of our stdout pipe (sudo) has closed its end.
fn stdout_reader_closed() -> bool {
    let mut pfd = libc::pollfd {
        fd: 1,
        events: 0,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0
        && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
}

enum WaitOutcome {
    Reply(String),
    Retry,
    Cancelled,
}

fn wait_for_reply(
    stream: &mut UnixStream,
    watch: Option<(u32, u32)>,
    started: Instant,
) -> WaitOutcome {
    let mut data = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if let Some((sudo_pid, askpass_pid)) = watch {
            if !sudo_still_waiting(sudo_pid, askpass_pid) {
                return WaitOutcome::Cancelled;
            }
        }
        if stdout_reader_closed() {
            return WaitOutcome::Cancelled;
        }
        match stream.read(&mut buf) {
            Ok(0) => return WaitOutcome::Retry,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if let Some(pos) = data.iter().position(|&b| b == b'\n') {
                    data.truncate(pos);
                    return WaitOutcome::Reply(String::from_utf8_lossy(&data).into_owned());
                }
                if data.len() > 64 * 1024 {
                    return WaitOutcome::Retry;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if started.elapsed() > Duration::from_secs(PROMPT_TIMEOUT + 15) {
                    return WaitOutcome::Retry;
                }
            }
            Err(_) => return WaitOutcome::Retry,
        }
    }
}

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
    let watch = sudo_ancestry();

    for socket in local_broker_sockets(&launcher) {
        if !socket.exists() {
            continue;
        }
        let Ok(mut stream) = UnixStream::connect(&socket) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        if stream.write_all(&line).is_err() {
            continue;
        }
        let _ = stream.flush();
        let started = Instant::now();
        let reply_line = match wait_for_reply(&mut stream, watch, started) {
            WaitOutcome::Reply(reply) => reply,
            WaitOutcome::Cancelled => std::process::exit(1),
            WaitOutcome::Retry => continue,
        };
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
