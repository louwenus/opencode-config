//! Local approval broker.
//!
//! Runs on the launcher's own machine (the client), not on the remote host.
//! A private Unix socket is forwarded to the remote host over SSH (reverse
//! stream-local forward). The distant per-session broker asks this process for
//! an approval decision, so the native dialog appears locally instead of over
//! a laggy ssh -X display connection.
//!
//! It never executes commands: it only returns approve / deny / accept10 (or
//! unavailable so the distant broker can fall back to its own prompt).
use opencode_llm::*;
use serde::Serialize;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Serialize)]
struct Reply<'a> {
    decision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

struct LocalBroker {
    log_path: PathBuf,
    test_approve: Option<String>,
    test_askpass: Option<String>,
    prompt_lock: Mutex<()>,
}

impl LocalBroker {
    fn log(&self, message: &str) {
        let line = format!("{} {}\n", now_secs(), message);
        if let Some(parent) = self.log_path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = chmod_path(parent, 0o700);
        }
        if let Ok(mut file) = open_private_append(&self.log_path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

fn default_state_dir() -> PathBuf {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| current_username().and_then(|user| home_for(&user).map(PathBuf::from)))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".local/state/opencode")
}

fn default_socket() -> PathBuf {
    if let Some(path) = env::var_os("OPENCODE_LOCAL_BROKER_SOCKET") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    default_state_dir().join("local-broker.sock")
}

fn run_dialog(argv: &[String], title: Option<&str>) -> Option<Output> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(title) = title {
        popup_sway_window(title);
    }
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let out_thread = thread::spawn(move || {
        let mut data = Vec::new();
        let mut reader = stdout;
        let _ = reader.read_to_end(&mut data);
        data
    });
    let err_thread = thread::spawn(move || {
        let mut data = Vec::new();
        let mut reader = stderr;
        let _ = reader.read_to_end(&mut data);
        data
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(PROMPT_TIMEOUT) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let stdout = out_thread.join().ok()?;
    let stderr = err_thread.join().ok()?;
    Some(Output {
        status,
        stdout,
        stderr,
    })
}

fn prompt_text(request: &LocalApprovalRequest) -> String {
    let mut text = format!(
        "OpenCode (llm) on {} requests to run as {}:\n\n{}",
        request.host, request.target, request.command
    );
    if let Some(extra) = &request.extra {
        text.push_str(&format!("\n\n{extra}"));
    }
    text.push_str(&format!("\n\nlauncher: {}", request.launcher));
    if let Some(session) = &request.session_id {
        text.push_str(&format!("\nsession: {session}"));
    }
    text
}

fn prompt_gui(broker: &LocalBroker, request: &LocalApprovalRequest) -> Option<String> {
    let has_display = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_display {
        broker.log("local GUI unavailable: no DISPLAY/WAYLAND_DISPLAY on this machine");
        return Some("unavailable".to_string());
    }
    let title = "OpenCode sudo request (local)";
    let raw_text = prompt_text(request);
    if let Some(gui) = gui_binary() {
        let argv = vec![
            gui.to_string_lossy().into_owned(),
            "approval".to_string(),
            "--title".to_string(),
            title.to_string(),
            "--text".to_string(),
            raw_text.clone(),
        ];
        if let Some(output) = run_dialog(&argv, Some(title)) {
            if output.status.success() {
                let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
                broker.log(&format!("GUI(native) prompt answer={answer:?}"));
                return Some(parse_gui_choice(&answer));
            }
            if output.status.code() != Some(2) {
                broker.log(&format!(
                    "native GUI prompt failed status={}; falling back",
                    output.status
                ));
            }
        }
    }
    let tool = which("zenity")
        .or_else(|| which("kdialog"))
        .or_else(|| which("yad"));
    let Some(tool) = tool else {
        broker.log("local GUI unavailable: install zenity, kdialog or yad");
        return Some("unavailable".to_string());
    };
    let name = tool.file_name()?.to_string_lossy().to_string();
    let text = wrap_text_lines(&raw_text, 100);
    let argv: Vec<String> = if name == "zenity" {
        vec![
            "zenity".into(),
            "--list".into(),
            "--title".into(),
            title.into(),
            "--text".into(),
            html_escape(&text),
            "--radiolist".into(),
            "--column".into(),
            "Select".into(),
            "--column".into(),
            "Action".into(),
            "--print-column=2".into(),
            "--hide-header".into(),
            "--width=760".into(),
            "--height=420".into(),
            "--modal".into(),
            "FALSE".into(),
            "Approve once".into(),
            "TRUE".into(),
            "Deny".into(),
            "FALSE".into(),
            "Accept for 10 min".into(),
        ]
    } else if name == "kdialog" {
        vec![
            "kdialog".into(),
            "--title".into(),
            title.into(),
            "--menu".into(),
            text,
            "approve".into(),
            "Approve once".into(),
            "deny".into(),
            "Deny".into(),
            "accept10".into(),
            "Accept for 10 min".into(),
        ]
    } else {
        vec![
            "yad".into(),
            "--list".into(),
            format!("--title={title}"),
            format!("--text={text}"),
            "--radiolist".into(),
            "--column=Select".into(),
            "--column=Action".into(),
            "--print-column=2".into(),
            "--hide-header".into(),
            "--width=760".into(),
            "--height=420".into(),
            "--modal".into(),
            "FALSE".into(),
            "Approve once".into(),
            "TRUE".into(),
            "Deny".into(),
            "FALSE".into(),
            "Accept for 10 min".into(),
        ]
    };
    let output = match run_dialog(&argv, Some(title)) {
        Some(output) => output,
        None => {
            broker.log("local GUI prompt timed out or could not start");
            return Some("unavailable".to_string());
        }
    };
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if error.contains("cannot open display")
            || error.contains("failed to open display")
            || error.contains("gtk-warning")
            || error.contains("wayland")
            || error.trim().is_empty()
        {
            broker.log(&format!(
                "local GUI unavailable (status={}): {}",
                output.status,
                error.trim()
            ));
            return Some("unavailable".to_string());
        }
        broker.log(&format!("local GUI prompt closed: {}", error.trim()));
        return Some("deny".to_string());
    }
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
    broker.log(&format!("GUI prompt answer={answer:?}"));
    Some(parse_gui_choice(&answer))
}

fn decide(broker: &LocalBroker, request: &LocalApprovalRequest) -> String {
    if let Some(test) = &broker.test_approve {
        return match test.as_str() {
            "approve" => "approve".to_string(),
            "deny" => "deny".to_string(),
            "10min" | "accept10" => "accept10".to_string(),
            "unavailable" | "timeout" => "unavailable".to_string(),
            other => format!("unavailable: unknown test decision {other}"),
        };
    }
    let _guard = broker.prompt_lock.lock().unwrap();
    prompt_gui(broker, request).unwrap_or_else(|| "unavailable".to_string())
}

enum PasswordOutcome {
    Password(String),
    Cancelled,
    Unavailable(String),
}

fn prompt_password_gui(
    broker: &LocalBroker,
    request: &LocalApprovalRequest,
) -> PasswordOutcome {
    let has_display = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_display {
        return PasswordOutcome::Unavailable(
            "no DISPLAY/WAYLAND_DISPLAY on this machine".to_string(),
        );
    }
    let prompt = request
        .prompt
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "Password:".to_string());
    let title = "sudo authentication (local)";
    if let Some(gui) = gui_binary() {
        let argv = vec![
            gui.to_string_lossy().into_owned(),
            "password".to_string(),
            "--title".to_string(),
            title.to_string(),
            "--prompt".to_string(),
            prompt.clone(),
        ];
        if let Some(output) = run_dialog(&argv, Some(title)) {
            if output.status.success() {
                let mut password = String::from_utf8_lossy(&output.stdout).into_owned();
                if password.ends_with('\n') {
                    password.pop();
                    if password.ends_with('\r') {
                        password.pop();
                    }
                }
                broker.log("askpass GUI(native) password captured");
                return PasswordOutcome::Password(password);
            }
            if output.status.code() == Some(1) {
                broker.log("askpass GUI(native) cancelled");
                return PasswordOutcome::Cancelled;
            }
        }
    }
    let Some(tool) = which("zenity")
        .or_else(|| which("kdialog"))
        .or_else(|| which("yad"))
    else {
        return PasswordOutcome::Unavailable(
            "install zenity, kdialog or yad".to_string(),
        );
    };
    let name = tool.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let argv: Vec<String> = if name == "zenity" {
        vec![
            "zenity".into(),
            "--password".into(),
            "--title".into(),
            title.into(),
            "--text".into(),
            prompt,
            "--modal".into(),
        ]
    } else if name == "kdialog" {
        vec![
            "kdialog".into(),
            "--title".into(),
            title.into(),
            "--password".into(),
            prompt,
        ]
    } else {
        vec![
            "yad".into(),
            "--entry".into(),
            "--hide-text".into(),
            format!("--title={title}"),
            format!("--text={prompt}"),
            "--modal".into(),
        ]
    };
    let Some(output) = run_dialog(&argv, Some(title)) else {
        broker.log("local password prompt timed out or could not start");
        return PasswordOutcome::Unavailable(
            "password prompt timed out or could not start".to_string(),
        );
    };
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if error.contains("cannot open display")
            || error.contains("failed to open display")
            || error.contains("gtk-warning")
            || error.contains("wayland")
        {
            broker.log(&format!("local password prompt unavailable: {}", error.trim()));
            return PasswordOutcome::Unavailable(error.trim().to_string());
        }
        broker.log(&format!("local password prompt cancelled: {}", error.trim()));
        return PasswordOutcome::Cancelled;
    }
    let mut password = String::from_utf8_lossy(&output.stdout).into_owned();
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    PasswordOutcome::Password(password)
}

fn decide_password(broker: &LocalBroker, request: &LocalApprovalRequest) -> PasswordOutcome {
    let _guard = broker.prompt_lock.lock().unwrap();
    prompt_password_gui(broker, request)
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    if rc == 0 {
        Ok(cred.uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn send_reply(stream: &mut UnixStream, reply: &Reply<'_>) {
    if let Ok(mut data) = serde_json::to_vec(reply) {
        data.push(b'\n');
        let _ = stream.write_all(&data);
    }
}

fn handle_connection(mut stream: UnixStream, broker: Arc<LocalBroker>) {
    let mut reader = match stream.try_clone() {
        Ok(clone) => BufReader::new(clone),
        Err(error) => {
            broker.log(&format!("cannot clone connection: {error}"));
            return;
        }
    };
    let mut line = String::new();
    if let Err(error) = reader.read_line(&mut line) {
        broker.log(&format!("bad request read: {error}"));
        return;
    }
    if line.trim().is_empty() {
        return;
    }
    let request: LocalApprovalRequest = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(error) => {
            broker.log(&format!("bad request json: {error}"));
            send_reply(
                &mut stream,
                &Reply {
                    decision: "unavailable",
                    error: Some("invalid request".to_string()),
                    password: None,
                },
            );
            return;
        }
    };
    let kind = if request.kind.is_empty() {
        "approval"
    } else {
        request.kind.as_str()
    };
    if kind == "askpass" {
        broker.log(&format!(
            "askpass request host={} launcher={} prompt={:?}",
            request.host,
            request.launcher,
            request.prompt.as_deref().unwrap_or("")
        ));
        if let Some(test) = &broker.test_askpass {
            broker.log("askpass decision=password (test)");
            send_reply(
                &mut stream,
                &Reply {
                    decision: "password",
                    error: None,
                    password: Some(test.clone()),
                },
            );
            return;
        }
        match decide_password(&broker, &request) {
            PasswordOutcome::Password(password) => {
                broker.log("askpass decision=password");
                send_reply(
                    &mut stream,
                    &Reply {
                        decision: "password",
                        error: None,
                        password: Some(password),
                    },
                );
            }
            PasswordOutcome::Cancelled => {
                broker.log("askpass decision=cancelled");
                send_reply(
                    &mut stream,
                    &Reply {
                        decision: "cancelled",
                        error: None,
                        password: None,
                    },
                );
            }
            PasswordOutcome::Unavailable(reason) => {
                broker.log(&format!("askpass decision=unavailable: {reason}"));
                send_reply(
                    &mut stream,
                    &Reply {
                        decision: "unavailable",
                        error: Some(reason),
                        password: None,
                    },
                );
            }
        }
        return;
    }
    broker.log(&format!(
        "request host={} launcher={} target={} command={:?}",
        request.host, request.launcher, request.target, request.command
    ));
    let decision = decide(&broker, &request);
    broker.log(&format!("decision={decision} target={}", request.target));
    let (decision_name, error) = if decision.starts_with("unavailable:") {
        ("unavailable", Some(decision.clone()))
    } else {
        (decision.as_str(), None)
    };
    send_reply(
        &mut stream,
        &Reply {
            decision: decision_name,
            error,
            password: None,
        },
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut socket = default_socket();
    let mut pid_file: Option<PathBuf> = None;
    let mut log_path: Option<PathBuf> = None;
    let mut test_approve: Option<String> = None;
    let mut test_askpass: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                i += 1;
                socket = args
                    .get(i)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        eprintln!("local-broker: --socket needs a value");
                        std::process::exit(2);
                    });
            }
            "--pid-file" => {
                i += 1;
                pid_file = args.get(i).map(PathBuf::from);
                if pid_file.is_none() {
                    eprintln!("local-broker: --pid-file needs a value");
                    std::process::exit(2);
                }
            }
            "--log" => {
                i += 1;
                log_path = args.get(i).map(PathBuf::from);
                if log_path.is_none() {
                    eprintln!("local-broker: --log needs a value");
                    std::process::exit(2);
                }
            }
            "--test-approve" => {
                i += 1;
                test_approve = args.get(i).cloned();
                if test_approve.is_none() {
                    eprintln!("local-broker: --test-approve needs a value");
                    std::process::exit(2);
                }
            }
            "--test-askpass" => {
                i += 1;
                test_askpass = args.get(i).cloned();
                if test_askpass.is_none() {
                    eprintln!("local-broker: --test-askpass needs a value");
                    std::process::exit(2);
                }
            }
            "-h" | "--help" => {
                println!(
                    "Usage: opencode-local-broker [--socket PATH] [--pid-file PATH] [--log PATH] [--test-approve approve|deny|10min|unavailable] [--test-askpass PASSWORD]"
                );
                return;
            }
            other => {
                eprintln!("local-broker: unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if let Some(parent) = socket.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            eprintln!(
                "local-broker: cannot create socket directory {}: {error}",
                parent.display()
            );
            std::process::exit(1);
        }
        let _ = chmod_path(parent, 0o700);
    }
    let log_path = log_path.unwrap_or_else(|| default_state_dir().join("local-broker.log"));
    let broker = Arc::new(LocalBroker {
        log_path,
        test_approve,
        test_askpass,
        prompt_lock: Mutex::new(()),
    });

    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap_or_else(|error| {
        eprintln!(
            "local-broker: cannot bind {}: {error}",
            socket.display()
        );
        std::process::exit(1);
    });
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);

    if let Some(path) = &pid_file {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(error) = fs::write(path, format!("{}\n", std::process::id())) {
            broker.log(&format!("cannot write pid file {}: {error}", path.display()));
        }
    }
    broker.log(&format!(
        "local broker listening socket={} pid={}",
        socket.display(),
        std::process::id()
    ));

    let my_uid = unsafe { libc::getuid() };
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let peer = match peer_uid(&stream) {
                    Ok(uid) => uid,
                    Err(error) => {
                        broker.log(&format!("peer credentials failed: {error}"));
                        continue;
                    }
                };
                if peer != my_uid {
                    broker.log(&format!("rejected peer uid={peer}"));
                    let mut stream = stream;
                    send_reply(
                        &mut stream,
                        &Reply {
                            decision: "unavailable",
                            error: Some("unauthorized peer".to_string()),
                            password: None,
                        },
                    );
                    continue;
                }
                let broker = Arc::clone(&broker);
                thread::spawn(move || handle_connection(stream, broker));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                broker.log(&format!("accept failed: {error}"));
                break;
            }
        }
    }
    let _ = fs::remove_file(&socket);
    if let Some(path) = &pid_file {
        let _ = fs::remove_file(path);
    }
    broker.log("local broker stopped");
}

