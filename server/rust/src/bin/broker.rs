//! Per-session OpenCode authorization broker.
//!
//! Runs as the human who launched `opencode` (never root). The llm agent's
//! sudo shim connects over a Unix socket; this process shows the exact command,
//! asks Approve / Deny / Accept for 10 min, and executes the command as the
//! launcher (or through the launcher's sudo for root).
use opencode_llm::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Deserialize)]
struct Request {
    token: String,
    target: String,
    command: Vec<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    preserve_env: bool,
    #[serde(default)]
    non_interactive: bool,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    no_tty: bool,
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<bool>,
}

struct Session {
    info: LauncherInfo,
    test_approve: Option<String>,
    llm_uid: u32,
    log_path: PathBuf,
    askpass: String,
    approvals: Mutex<HashMap<String, u64>>,
}

impl Session {
    fn log(&self, message: &str) {
        let line = format!("{} {}\n", now_secs(), message);
        if let Ok(mut file) = open_private_append(&self.log_path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn launcher_in_group(&self, group: &str) -> bool {
        user_in_group(&self.info.user, group)
    }

    fn approved(&self, target: &str) -> bool {
        let now = now_secs();
        let mut approvals = self.approvals.lock().unwrap();
        match approvals.get(target).copied() {
            Some(until) if until > now => true,
            Some(_) => {
                approvals.remove(target);
                false
            }
            None => false,
        }
    }

    fn remember(&self, target: &str) {
        self.approvals
            .lock()
            .unwrap()
            .insert(target.to_string(), now_secs() + CACHE_SECONDS);
    }

    fn backend_env(&self, request: &Request) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        if request.preserve_env {
            if let Some(requested) = &request.env {
                for (key, value) in requested {
                    env.insert(key.clone(), value.clone());
                }
            }
        }
        env.insert("SUDO_ASKPASS".to_string(), self.askpass.clone());
        env.insert("SUDO_ASKPASS_REQUIRE".to_string(), "force".to_string());
        env.insert(
            "OPENCODE_ASKPASS_TTY".to_string(),
            self.info.tty.clone().unwrap_or_default(),
        );
        if let Some(display) = &self.info.display {
            env.insert("DISPLAY".to_string(), display.clone());
        }
        if let Some(xauthority) = &self.info.xauthority {
            env.insert("XAUTHORITY".to_string(), xauthority.clone());
        }
        if let Some(wayland) = &self.info.wayland_display {
            env.insert("WAYLAND_DISPLAY".to_string(), wayland.clone());
        }
        env
    }
}

fn send_line(stream: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    let mut data = serde_json::to_vec(reply)
        .map_err(io::Error::other)?;
    data.push(b'\n');
    stream.write_all(&data)
}

fn reply_error(stream: &mut UnixStream, message: &str) {
    let _ = send_line(
        stream,
        &Reply {
            ok: false,
            error: Some(message.to_string()),
            background: None,
        },
    );
}

fn send_frame(stream: &mut UnixStream, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(5 + data.len());
    frame.push(kind);
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame)
}

fn stream_fd<R: Read>(mut reader: R, kind: u8, writer: Arc<Mutex<UnixStream>>) {
    let mut buf = [0u8; 65536];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut stream = match writer.lock() {
                    Ok(stream) => stream,
                    Err(_) => break,
                };
                if send_frame(&mut stream, kind, &buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

type ExecPlan = (Vec<String>, String, HashMap<String, String>);

fn build_argv(
    session: &Session,
    request: &Request,
) -> Result<ExecPlan, String> {
    let target = request.target.as_str();
    if target != "root" && target != session.info.user {
        return Err("invalid target".to_string());
    }
    if target == "root" && !session.launcher_in_group("wheel") {
        return Err("launcher is not in the wheel group".to_string());
    }
    let wheel = session.launcher_in_group("wheel");

    let mut auth_flags: Vec<String> = Vec::new();
    if target == "root" || wheel {
        auth_flags.push("-A".to_string());
        if request.non_interactive {
            auth_flags.push("-n".to_string());
        }
        if request.preserve_env {
            auth_flags.push("-E".to_string());
        }
        if let Some(prompt) = &request.prompt {
            auth_flags.push("-p".to_string());
            auth_flags.push(prompt.clone());
        }
    }

    let sudo = if Path::new(SUDO_BIN).is_file() {
        SUDO_BIN.to_string()
    } else {
        "sudo".to_string()
    };

    let argv = if target == "root" {
        let mut argv = vec![sudo];
        argv.extend(auth_flags);
        argv.extend(request.options.clone());
        argv.extend(request.command.clone());
        argv
    } else if wheel {
        let mut argv = vec![sudo, "-u".to_string(), session.info.user.clone()];
        argv.extend(auth_flags);
        argv.extend(request.options.clone());
        argv.extend(request.command.clone());
        argv
    } else {
        let filtered: Vec<String> = request
            .options
            .iter()
            .filter(|option| !matches!(option.as_str(), "-H" | "--set-home"))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return Err("sudo options are not supported for a non-wheel launcher".to_string());
        }
        request.command.clone()
    };

    Ok((argv, target.to_string(), session.backend_env(request)))
}

fn spawn_command(
    argv: &[String],
    env: &HashMap<String, String>,
    cwd: &str,
    background: bool,
) -> io::Result<Child> {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    let directory = if Path::new(cwd).is_dir() {
        PathBuf::from(cwd)
    } else {
        PathBuf::from("/home/llm")
    };
    command.current_dir(directory);
    command.env_clear();
    command.envs(env);
    command.stdin(Stdio::null());
    if background {
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
    }
    command.spawn()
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

fn prompt_gui(
    session: &Session,
    target: &str,
    command: &str,
    extra: Option<&str>,
) -> Option<String> {
    let mut text = format!("OpenCode (llm) requests to run as {target}:\n\n{command}");
    if let Some(extra) = extra {
        text.push_str(&format!("\n\n{extra}"));
    }
    text.push_str(&format!("\n\nlauncher: {}", session.info.user));

    let title = "OpenCode sudo request";
    if let Some(gui) = gui_binary() {
        let argv = vec![
            gui.to_string_lossy().into_owned(),
            "approval".to_string(),
            "--title".to_string(),
            title.to_string(),
            "--text".to_string(),
            text.clone(),
        ];
        if let Some(output) = run_dialog(&argv, Some(title)) {
            if output.status.success() {
                let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
                session.log(&format!("GUI(native) prompt answer={answer:?}"));
                return Some(parse_gui_choice(&answer));
            }
            if output.status.code() != Some(2) {
                session.log(&format!(
                    "native GUI prompt failed status={}; falling back",
                    output.status
                ));
            }
        }
    }

    let tool = which("zenity")
        .or_else(|| which("kdialog"))
        .or_else(|| which("yad"))?;
    let name = tool.file_name()?.to_string_lossy().to_string();
    let wrapped = wrap_text_lines(&text, 100);
    let argv: Vec<String> = if name == "zenity" {
        vec![
            "zenity".into(),
            "--list".into(),
            "--title".into(),
            title.into(),
            "--text".into(),
            html_escape(&wrapped),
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
            format!("--text={wrapped}"),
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
    let output = run_dialog(&argv, Some(title))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if error.contains("cannot open display")
            || error.contains("failed to open display")
            || error.contains("gtk-warning")
            || error.contains("wayland")
        {
            session.log(&format!("GUI prompt unavailable: {}", error.trim()));
            return None;
        }
        return Some("deny".to_string());
    }
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
    session.log(&format!("GUI prompt answer={answer:?}"));
    Some(parse_gui_choice(&answer))
}

fn prompt_tty(
    session: &Session,
    target: &str,
    command: &str,
    extra: Option<&str>,
) -> String {
    let tty = session
        .info
        .tty
        .clone()
        .or_else(|| session.info.ssh_tty.clone());
    let Some(tty) = tty else {
        return "deny".to_string();
    };
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&tty);
    let Ok(mut file) = file else {
        return "deny".to_string();
    };
    let mut text = format!("\n[OpenCode sudo] run as {target}:\n{command}\n");
    if let Some(extra) = extra {
        text.push_str(extra);
        text.push('\n');
    }
    text.push_str("[a]pprove / [d]eny / [1]0 min: ");
    if file.write_all(text.as_bytes()).is_err() {
        return "deny".to_string();
    }
    let _ = file.flush();

    let fd = file.as_raw_fd();
    let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe {
        libc::FD_ZERO(&mut fds);
        libc::FD_SET(fd, &mut fds);
    }
    let mut timeout = libc::timeval {
        tv_sec: PROMPT_TIMEOUT as libc::time_t,
        tv_usec: 0,
    };
    let rc = unsafe {
        libc::select(
            fd + 1,
            &mut fds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut timeout,
        )
    };
    if rc <= 0 {
        return "deny".to_string();
    }
    let mut buf = [0u8; 64];
    let n = file.read(&mut buf).unwrap_or(0);
    let answer = String::from_utf8_lossy(&buf[..n]).trim().to_lowercase();
    match answer.chars().next() {
        Some('a') | Some('y') => "approve".to_string(),
        Some('1') | Some('t') => "accept10".to_string(),
        _ => "deny".to_string(),
    }
}

fn query_local_broker(
    session: &Session,
    target: &str,
    command: &str,
    extra: Option<&str>,
) -> Option<String> {
    if local_broker_disabled() {
        return None;
    }
    let sockets = local_broker_sockets(&session.info.user);
    let mut connected: Option<UnixStream> = None;
    for socket in &sockets {
        if !socket.exists() {
            continue;
        }
        match UnixStream::connect(socket) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => {
                session.log(&format!(
                    "local broker unreachable at {}: {error}",
                    socket.display()
                ));
            }
        }
    }
    let Some(mut stream) = connected else {
        return None;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(PROMPT_TIMEOUT + 15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let request = LocalApprovalRequest {
        kind: "approval".to_string(),
        launcher: session.info.user.clone(),
        host: hostname(),
        target: target.to_string(),
        command: command.to_string(),
        extra: extra.map(|value| value.to_string()),
        session_id: Path::new(&session.info.session_dir)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        prompt: None,
    };
    let mut line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(error) => {
            session.log(&format!("local broker request encode failed: {error}"));
            return None;
        }
    };
    line.push(b'\n');
    if let Err(error) = stream.write_all(&line) {
        session.log(&format!("local broker write failed: {error}"));
        return None;
    }
    let _ = stream.flush();
    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    if let Err(error) = reader.read_line(&mut reply_line) {
        session.log(&format!("local broker read failed: {error}"));
        return None;
    }
    if reply_line.trim().is_empty() {
        session.log("local broker closed before replying");
        return None;
    }
    let reply: LocalApprovalReply = match serde_json::from_str(&reply_line) {
        Ok(reply) => reply,
        Err(error) => {
            session.log(&format!("local broker invalid reply: {error}"));
            return None;
        }
    };
    if let Some(error) = &reply.error {
        session.log(&format!("local broker note: {error}"));
    }
    match reply.decision.as_str() {
        "approve" | "deny" | "accept10" => Some(reply.decision),
        "10min" => Some("accept10".to_string()),
        "unavailable" => {
            session.log(&format!(
                "local broker unavailable: {}; falling back",
                reply.error.as_deref().unwrap_or("no reason")
            ));
            None
        }
        other => {
            session.log(&format!("local broker unknown decision {other:?}; falling back"));
            None
        }
    }
}

fn ask(
    session: &Session,
    target: &str,
    command: &str,
    extra: Option<&str>,
    non_interactive: bool,
    no_tty: bool,
) -> String {
    if let Some(test) = &session.test_approve {
        if test == "deny" {
            session.log(&format!("test: denied target={target}"));
            return "deny".to_string();
        }
        if test == "10min" {
            session.remember(target);
        }
        session.log(&format!("test: approved target={target}"));
        return "approve".to_string();
    }
    if session.approved(target) {
        session.log(&format!("auto-approved target={target} (10 min window)"));
        return "approve".to_string();
    }
    if non_interactive {
        session.log(&format!(
            "denied target={target}: approval required but -n was used"
        ));
        return "deny".to_string();
    }
    if let Some(decision) = query_local_broker(session, target, command, extra) {
        if decision == "accept10" {
            session.remember(target);
            session.log(&format!(
                "approved target={target} for 10 min (local broker)"
            ));
            return "approve".to_string();
        }
        session.log(&format!("{decision} target={target} (local broker)"));
        return decision;
    }
    let has_display = session.info.display.is_some()
        || session.info.wayland_display.is_some()
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    let gui = if has_display {
        prompt_gui(session, target, command, extra)
    } else {
        None
    };
    let result = match gui {
        Some(result) => result,
        None if no_tty => {
            session.log(&format!(
                "denied target={target}: no display and -T requested no TTY prompt"
            ));
            return "deny".to_string();
        }
        None => prompt_tty(session, target, command, extra),
    };
    if result == "accept10" {
        session.remember(target);
        session.log(&format!("approved target={target} for 10 min"));
        "approve".to_string()
    } else {
        session.log(&format!("{result} target={target}"));
        result
    }
}

/// Write a per-session askpass wrapper. sudo may reset the environment, so the
/// wrapper bakes in the launcher's display/TTY settings and then runs the
/// system-wide askpass helper.
fn write_askpass_wrapper(path: &Path, info: &LauncherInfo) -> io::Result<()> {
    let mut vars: Vec<(String, String)> = Vec::new();
    if let Some(value) = &info.display {
        vars.push(("DISPLAY".to_string(), value.clone()));
    }
    if let Some(value) = &info.xauthority {
        vars.push(("XAUTHORITY".to_string(), value.clone()));
    }
    if let Some(value) = &info.wayland_display {
        vars.push(("WAYLAND_DISPLAY".to_string(), value.clone()));
    }
    if let Ok(value) = std::env::var("XDG_RUNTIME_DIR") {
        vars.push(("XDG_RUNTIME_DIR".to_string(), value));
    }
    if let Some(tty) = info.tty.clone().or_else(|| info.ssh_tty.clone()) {
        vars.push(("OPENCODE_ASKPASS_TTY".to_string(), tty));
    }
    vars.push((
        "OPENCODE_ASKPASS_LAUNCHER".to_string(),
        info.user.clone(),
    ));
    let assignments = vars
        .iter()
        .map(|(key, value)| format!("{key}={}", shell_quote(value)))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "#!/bin/sh\nexec /usr/bin/env {assignments} {ASKPASS} \"$@\"\n"
    );
    fs::write(path, script)?;
    chmod_path(path, 0o700)?;
    Ok(())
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

fn handle_connection(mut stream: UnixStream, request: Request, session: Arc<Session>) {
    if !ct_eq(&request.token, &session.info.token) {
        reply_error(&mut stream, "invalid session token");
        return;
    }
    if request.target != "root" && request.target != session.info.user {
        reply_error(&mut stream, "invalid target");
        return;
    }
    if request.command.is_empty() {
        reply_error(&mut stream, "empty command");
        return;
    }
    let (argv, _target, env) = match build_argv(&session, &request) {
        Ok(value) => value,
        Err(error) => {
            reply_error(&mut stream, &error);
            return;
        }
    };
    let command_text = shell_join(&argv);
    let extra = request.prompt.as_deref();
    session.log(&format!(
        "request target={} command={:?}",
        request.target, command_text
    ));
    let decision = ask(
        &session,
        &request.target,
        &command_text,
        extra,
        request.non_interactive,
        request.no_tty,
    );
    if decision != "approve" {
        session.log(&format!("denied target={}", request.target));
        reply_error(&mut stream, "denied by the launcher");
        return;
    }

    if request.background {
        match spawn_command(&argv, &env, &request.cwd, true) {
            Ok(_child) => {
                let _ = send_line(
                    &mut stream,
                    &Reply {
                        ok: true,
                        error: None,
                        background: Some(true),
                    },
                );
                session.log(&format!("started background command={command_text:?}"));
            }
            Err(error) => {
                session.log(&format!("spawn failed: {error}"));
                reply_error(&mut stream, &format!("cannot run command: {error}"));
            }
        }
        return;
    }

    let mut child = match spawn_command(&argv, &env, &request.cwd, false) {
        Ok(child) => child,
        Err(error) => {
            session.log(&format!("spawn failed: {error}"));
            reply_error(&mut stream, &format!("cannot run command: {error}"));
            return;
        }
    };
    if send_line(
        &mut stream,
        &Reply {
            ok: true,
            error: None,
            background: None,
        },
    )
    .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }

    let writer = Arc::new(Mutex::new(stream));
    let mut handles = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let cloned = Arc::clone(&writer);
        handles.push(thread::spawn(move || stream_fd(stdout, b'O', cloned)));
    }
    if let Some(stderr) = child.stderr.take() {
        let cloned = Arc::clone(&writer);
        handles.push(thread::spawn(move || stream_fd(stderr, b'E', cloned)));
    }
    let status = child.wait();
    for handle in handles {
        let _ = handle.join();
    }
    let code = status
        .map(|status| {
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
        })
        .unwrap_or(1);
    if let Ok(mut writer) = writer.lock() {
        let _ = send_frame(&mut writer, b'X', &code.to_be_bytes());
    }
    session.log(&format!("exit={code} command={command_text:?}"));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut launcher_file: Option<String> = None;
    let mut test_approve: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--launcher-file" => {
                i += 1;
                launcher_file = args.get(i).cloned();
            }
            "--test-approve" => {
                i += 1;
                test_approve = args.get(i).cloned();
            }
            other => {
                eprintln!("broker: unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let Some(launcher_file) = launcher_file else {
        eprintln!("broker: --launcher-file is required");
        std::process::exit(2);
    };
    let info = load_launcher(&launcher_file).unwrap_or_else(|e| {
        eprintln!("broker: {e}");
        std::process::exit(1);
    });
    let Some((llm_uid, llm_gid)) = llm_ids() else {
        eprintln!("broker: user/group llm does not exist");
        std::process::exit(1);
    };
    let socket_path = info.socket.clone();
    let askpass_path = PathBuf::from(&info.session_dir).join("askpass.sh");
    let askpass = match write_askpass_wrapper(&askpass_path, &info) {
        Ok(()) => askpass_path.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("broker: cannot write per-session askpass wrapper: {error}");
            ASKPASS.to_string()
        }
    };
    let session = Arc::new(Session {
        log_path: PathBuf::from(&info.session_dir).join("broker.log"),
        info,
        test_approve,
        llm_uid,
        askpass,
        approvals: Mutex::new(HashMap::new()),
    });

    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path).unwrap_or_else(|e| {
        eprintln!("broker: cannot bind {socket_path}: {e}");
        std::process::exit(1);
    });
    let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666));
    let _ = chown_path(Path::new(&socket_path), None, Some(llm_gid));
    let _ = listener.set_nonblocking(true);
    session.log(&format!(
        "broker listening user={} socket={socket_path}",
        session.info.user
    ));

    loop {
        if !Path::new(&format!("/proc/{}", session.info.launcher_pid)).exists() {
            session.log("launcher exited; broker stopping");
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let peer = match peer_uid(&stream) {
                    Ok(uid) => uid,
                    Err(error) => {
                        session.log(&format!("peer credentials failed: {error}"));
                        continue;
                    }
                };
                if peer != session.llm_uid {
                    session.log(&format!("rejected peer uid={peer}"));
                    let mut stream = stream;
                    reply_error(&mut stream, "unauthorized peer");
                    continue;
                }
                let mut reader = match stream.try_clone() {
                    Ok(clone) => BufReader::new(clone),
                    Err(error) => {
                        session.log(&format!("cannot clone connection: {error}"));
                        continue;
                    }
                };
                let mut line = String::new();
                if let Err(error) = reader.read_line(&mut line) {
                    session.log(&format!("bad request: {error}"));
                    continue;
                }
                if line.trim().is_empty() {
                    continue;
                }
                let request: Request = match serde_json::from_str(&line) {
                    Ok(request) => request,
                    Err(error) => {
                        session.log(&format!("bad request: {error}"));
                        continue;
                    }
                };
                let session = Arc::clone(&session);
                thread::spawn(move || handle_connection(stream, request, session));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                session.log(&format!("accept failed: {error}"));
                break;
            }
        }
    }
    let _ = fs::remove_file(&socket_path);
    session.log("broker stopped");
}
