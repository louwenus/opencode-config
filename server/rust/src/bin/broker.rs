//! Per-session OpenCode authorization broker.
//!
//! Runs as the human who launched `opencode` (never root). The llm agent's
//! sudo shim connects over a Unix socket; this process shows the exact command,
//! asks Approve / Deny / Accept for 10 min, and executes the command as the
//! launcher or, through the launcher's real sudo (with askpass), as root or
//! another allowed account such as serv.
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
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Deserialize)]
struct Request {
    token: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    env: HashMap<String, String>,
}

const REFUSE: &[&str] = &[
    "-i", "--login", "-s", "--shell", "-l", "--list", "-v", "--validate",
    "-k", "--reset-timestamp", "-K", "--remove-timestamp", "-e", "--edit",
    "-g", "--group", "-h", "--host", "-r", "--role", "-t", "--type",
    "-U", "--other-user", "-C", "--close-from", "-R", "--chroot",
    "-P", "--preserve-groups",
];

fn refused(arg: &str) -> bool {
    if REFUSE.contains(&arg) {
        return true;
    }
    REFUSE.iter().any(|opt| {
        opt.starts_with("--") && arg.starts_with(&format!("{opt}="))
    })
}

#[derive(Default)]
struct ParsedSudo {
    target: Option<String>,
    command: Vec<String>,
    chdir: Option<String>,
    prompt: Option<String>,
    preserve_env: bool,
    preserve_only: Option<Vec<String>>,
    non_interactive: bool,
    background: bool,
    no_tty: bool,
}

impl ParsedSudo {
    fn env_overrides(&self, env: &HashMap<String, String>) -> Option<HashMap<String, String>> {
        if !self.preserve_env {
            return None;
        }
        match &self.preserve_only {
            None => Some(env.clone()),
            Some(names) => {
                let mut selected = HashMap::new();
                for key in names {
                    if let Some(value) = env.get(key) {
                        selected.insert(key.clone(), value.clone());
                    }
                }
                Some(selected)
            }
        }
    }
}

fn parse_sudo_args(argv: &[String]) -> Result<ParsedSudo, String> {
    let mut parsed = ParsedSudo::default();
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            parsed.command = argv[i + 1..].to_vec();
            if parsed.command.is_empty() {
                return Err("no command given".to_string());
            }
            return Ok(parsed);
        }
        if arg == "-u" || arg == "--user" {
            let value = argv
                .get(i + 1)
                .ok_or_else(|| format!("{arg} needs a value"))?;
            parsed.target = Some(value.clone());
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
            let value = argv
                .get(i + 1)
                .ok_or_else(|| format!("{arg} needs a value"))?;
            parsed.prompt = Some(value.clone());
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
            let value = argv
                .get(i + 1)
                .ok_or_else(|| format!("{arg} needs a value"))?;
            parsed.chdir = Some(value.clone());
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
            if i + 1 >= argv.len() {
                return Err(format!("{arg} needs a value"));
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
            parsed.preserve_only = None;
            i += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--preserve-env=") {
            parsed.preserve_env = true;
            parsed.preserve_only = Some(
                value
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(|name| name.to_string())
                    .collect(),
            );
            i += 1;
            continue;
        }
        if arg == "-H" || arg == "--set-home" {
            // Harmless sudo default; the broker already chooses a valid cwd.
            i += 1;
            continue;
        }
        if refused(arg) {
            return Err(format!("option {arg} is not supported by the OpenCode sudo shim"));
        }
        if arg.starts_with('-') && arg != "-" {
            return Err(format!("option {arg} is not supported by the OpenCode sudo shim"));
        }
        parsed.command = argv[i..].to_vec();
        return Ok(parsed);
    }
    Err("no command given".to_string())
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<bool>,
}

#[derive(Clone, PartialEq, Default)]
struct Presentation {
    tty: Option<String>,
    ssh_tty: Option<String>,
    display: Option<String>,
    xauthority: Option<String>,
    wayland_display: Option<String>,
}

impl Presentation {
    fn from_info(info: &LauncherInfo) -> Self {
        Self {
            tty: info.tty.clone(),
            ssh_tty: info.ssh_tty.clone(),
            display: info.display.clone(),
            xauthority: info.xauthority.clone(),
            wayland_display: info.wayland_display.clone(),
        }
    }
}

struct Session {
    info: LauncherInfo,
    launcher_file: PathBuf,
    presentation: Mutex<Presentation>,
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

    fn presentation(&self) -> Presentation {
        self.presentation.lock().unwrap().clone()
    }

    fn refresh_presentation(&self) {
        let Some(path) = self.launcher_file.to_str() else {
            return;
        };
        let Ok(info) = load_launcher(path) else {
            return;
        };
        let fresh = Presentation::from_info(&info);
        let changed = {
            let mut current = self.presentation.lock().unwrap();
            if *current == fresh {
                false
            } else {
                *current = fresh;
                true
            }
        };
        if changed {
            if let Err(error) = write_askpass_wrapper(Path::new(&self.askpass), &info) {
                self.log(&format!("cannot refresh askpass wrapper: {error}"));
            }
            self.log("refreshed presentation metadata");
        }
    }

    fn backend_env(&self, overrides: Option<&HashMap<String, String>>) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        if let Some(requested) = overrides {
            for (key, value) in requested {
                env.insert(key.clone(), value.clone());
            }
        }
        env.insert("SUDO_ASKPASS".to_string(), self.askpass.clone());
        env.insert("SUDO_ASKPASS_REQUIRE".to_string(), "force".to_string());
        let presentation = self.presentation();
        env.insert(
            "OPENCODE_ASKPASS_TTY".to_string(),
            presentation.tty.or(presentation.ssh_tty).unwrap_or_default(),
        );
        if let Some(display) = &presentation.display {
            env.insert("DISPLAY".to_string(), display.clone());
        }
        if let Some(xauthority) = &presentation.xauthority {
            env.insert("XAUTHORITY".to_string(), xauthority.clone());
        }
        if let Some(wayland_display) = &presentation.wayland_display {
            env.insert("WAYLAND_DISPLAY".to_string(), wayland_display.clone());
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
    target: &str,
    command: &[String],
    preserve_env: bool,
    preserve_only: Option<&[String]>,
    non_interactive: bool,
    env_overrides: Option<&HashMap<String, String>>,
) -> Result<ExecPlan, String> {
    if !valid_target_user(target) {
        return Err("invalid target".to_string());
    }
    if passwd_by_name(target).is_none() {
        return Err(format!("unknown target user: {target}"));
    }
    let launcher = session.info.user.as_str();
    if target == launcher {
        // The broker already runs as the launcher, so no escalation is needed;
        // the approval step above still applies.
        return Ok((
            command.to_vec(),
            target.to_string(),
            session.backend_env(env_overrides),
        ));
    }

    // Root and other accounts go through the launcher's real sudo. Do not
    // pre-check group membership (wheel vs sudo differs by distro); sudo itself
    // decides whether the launcher may escalate to this target and handles any
    // required authentication via askpass.
    let mut auth_flags: Vec<String> = vec!["-A".to_string()];
    if non_interactive {
        auth_flags.push("-n".to_string());
    }
    if preserve_env {
        match preserve_only {
            // Transfer only the exact variables requested by
            // --preserve-env=NAMES to the real sudo invocation.
            Some(names) if !names.is_empty() => {
                auth_flags.push(format!("--preserve-env={}", names.join(",")));
            }
            Some(_) => {}
            None => auth_flags.push("-E".to_string()),
        }
    }

    let sudo = if Path::new(SUDO_BIN).is_file() {
        SUDO_BIN.to_string()
    } else {
        "sudo".to_string()
    };
    let mut argv = vec![sudo];
    if target != "root" {
        argv.push("-u".to_string());
        argv.push(target.to_string());
    }
    argv.extend(auth_flags);
    // Terminate sudo options explicitly so command arguments can never be
    // reinterpreted as additional sudo options.
    argv.push("--".to_string());
    argv.extend(command.iter().cloned());

    Ok((
        argv,
        target.to_string(),
        session.backend_env(env_overrides),
    ))
}

fn spawn_command(
    argv: &[String],
    env: &HashMap<String, String>,
    workdir: &Path,
    background: bool,
) -> io::Result<Child> {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command.current_dir(workdir);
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

/// Render an untrusted string as printable ASCII (debug-style escapes) so
/// approval prompts cannot be spoofed by control characters, terminal escape
/// sequences, Unicode bidi/format characters, or unusual glyphs.
fn escape_ascii_preview(value: &str, limit: Option<usize>) -> (String, bool) {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in value.chars() {
        if let Some(limit) = limit {
            if count >= limit {
                truncated = true;
                break;
            }
        }
        count += 1;
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_graphic() || c == ' ' => out.push(c),
            c if c.is_ascii() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        }
    }
    if truncated {
        out.push_str("...");
    }
    (out, truncated)
}

fn escape_display(value: &str) -> String {
    escape_ascii_preview(value, None).0
}

fn approval_warning(
    preserve_env: bool,
    env_overrides: Option<&HashMap<String, String>>,
) -> Option<String> {
    if !preserve_env {
        return None;
    }
    const MAX_WARNING_CHARS: usize = 4096;
    const MAX_FIELD_CHARS: usize = 200;
    let mut lines: Vec<String> = Vec::new();
    lines.push(
        "Warning: -E/--preserve-env adds environment overrides not interpreted by the broker:"
            .to_string(),
    );
    let mut used: usize = lines[0].chars().count();
    let mut truncated = false;
    match env_overrides {
        Some(env) if !env.is_empty() => {
            let mut entries: Vec<(&String, &String)> = env.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let total = entries.len();
            for (index, (key, value)) in entries.into_iter().enumerate() {
                let (key_escaped, _) = escape_ascii_preview(key, Some(MAX_FIELD_CHARS));
                let (value_escaped, _) = escape_ascii_preview(value, Some(MAX_FIELD_CHARS));
                let line = format!("  {key_escaped}={value_escaped}");
                let line_chars = line.chars().count() + 1;
                if used + line_chars > MAX_WARNING_CHARS {
                    lines.push(format!(
                        "  ... (warning truncated; {} more variable(s))",
                        total - index
                    ));
                    truncated = true;
                    break;
                }
                used += line_chars;
                lines.push(line);
            }
        }
        _ => lines.push("  (no matching variables present)".to_string()),
    }
    let _ = truncated;
    if lines.len() == 1 {
        Some(lines[0].clone())
    } else {
        Some(lines.join("\n"))
    }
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

    let name = fallback_gui_name()?;
    let argv = approval_tool_argv(&name, title, &text);
    let output = run_dialog(&argv, Some(title))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if is_display_error(&error) {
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
    let presentation = session.presentation();
    let tty = presentation.tty.or(presentation.ssh_tty);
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
    force_prompt: bool,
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
    if !force_prompt && session.approved(target) {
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
            if !force_prompt {
                session.remember(target);
            }
            session.log(&format!(
                "approved target={target} for 10 min (local broker)"
            ));
            return "approve".to_string();
        }
        session.log(&format!("{decision} target={target} (local broker)"));
        return decision;
    }
    let presentation = session.presentation();
    let has_display = presentation.display.is_some()
        || presentation.wayland_display.is_some()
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
        if !force_prompt {
            session.remember(target);
        }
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
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(script.as_bytes())?;
    file.set_permissions(fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn handle_connection(mut stream: UnixStream, request: Request, session: Arc<Session>) {
    if !ct_eq(&request.token, &session.info.token) {
        reply_error(&mut stream, "invalid session token");
        return;
    }
    session.refresh_presentation();
    let parsed = match parse_sudo_args(&request.args) {
        Ok(parsed) => parsed,
        Err(error) => {
            reply_error(&mut stream, &error);
            return;
        }
    };
    let target = match parsed.target.as_deref() {
        None | Some("root") => "root".to_string(),
        Some(name) if valid_target_user(name) => name.to_string(),
        Some(name) => {
            reply_error(&mut stream, &format!("invalid sudo target user: {name:?}"));
            return;
        }
    };
    if parsed.command.is_empty() {
        reply_error(&mut stream, "empty command");
        return;
    }
    if parsed
        .command
        .first()
        .map(|first| first.is_empty() || first.starts_with('-') || first.contains('='))
        .unwrap_or(true)
    {
        reply_error(
            &mut stream,
            "invalid command (commands starting with '-' or containing '=' are not supported)",
        );
        return;
    }
    let env_overrides = parsed.env_overrides(&request.env);
    let preserve_env = parsed.preserve_env;
    let (argv, _target, env) = match build_argv(
        &session,
        &target,
        &parsed.command,
        preserve_env,
        parsed.preserve_only.as_deref(),
        parsed.non_interactive,
        env_overrides.as_ref(),
    ) {
        Ok(value) => value,
        Err(error) => {
            reply_error(&mut stream, &error);
            return;
        }
    };
    let command_text = shell_join(&parsed.command);
    let command_display = escape_display(&command_text);
    let requested_cwd = parsed
        .chdir
        .clone()
        .unwrap_or_else(|| request.cwd.clone());
    let workdir = command_workdir(&requested_cwd, &session.info.user);
    let workdir_display = escape_display(&workdir.to_string_lossy());
    if requested_cwd.is_empty() || workdir != Path::new(&requested_cwd) {
        session.log(&format!(
            "using working directory {} (requested {})",
            workdir_display,
            escape_display(&requested_cwd)
        ));
    }
    let warning = approval_warning(preserve_env, env_overrides.as_ref());
    let mut extras: Vec<String> = vec![format!("workdir: {workdir_display}")];
    if let Some(prompt) = parsed.prompt.as_deref().filter(|value| !value.is_empty()) {
        extras.push(escape_display(prompt));
    }
    if let Some(warning) = &warning {
        extras.push(warning.clone());
        session.log(&format!("approval warning: {warning:?}"));
    }
    let combined_extra = extras.join("\n\n");
    let extra = Some(combined_extra.as_str());
    session.log(&format!(
        "request target={} workdir={} command={:?}",
        target,
        workdir_display,
        command_display
    ));
    let decision = ask(
        &session,
        &target,
        &command_display,
        extra,
        warning.is_some(),
        parsed.non_interactive,
        parsed.no_tty,
    );
    if decision != "approve" {
        session.log(&format!("denied target={target}"));
        reply_error(&mut stream, "denied by the launcher");
        return;
    }

    if parsed.background {
        match spawn_command(&argv, &env, &workdir, true) {
            Ok(_child) => {
                let _ = send_line(
                    &mut stream,
                    &Reply {
                        ok: true,
                        error: None,
                        background: Some(true),
                    },
                );
                session.log(&format!("started background command={command_display:?}"));
            }
            Err(error) => {
                session.log(&format!("spawn failed: {error}"));
                reply_error(&mut stream, &format!("cannot run command: {error}"));
            }
        }
        return;
    }

    let mut child = match spawn_command(&argv, &env, &workdir, false) {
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
    session.log(&format!("exit={code} command={command_display:?}"));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut launcher_file: Option<String> = None;
    let mut test_approve: Option<String> = None;
    let mut persist = false;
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
            "--persist" => {
                persist = true;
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
    let presentation = Presentation::from_info(&info);
    let session = Arc::new(Session {
        log_path: PathBuf::from(&info.session_dir).join("broker.log"),
        info,
        launcher_file: PathBuf::from(&launcher_file),
        presentation: Mutex::new(presentation),
        test_approve,
        llm_uid,
        askpass,
        approvals: Mutex::new(HashMap::new()),
    });

    if Path::new(&socket_path).exists() {
        if UnixStream::connect(&socket_path).is_ok() {
            eprintln!("broker: socket {socket_path} is already live; refusing to replace it");
            std::process::exit(1);
        }
        let _ = fs::remove_file(&socket_path);
    }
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
        if !persist && !Path::new(&format!("/proc/{}", session.info.launcher_pid)).exists() {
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
                    // The launcher user may probe the socket to check whether
                    // the persistent workspace broker is alive.
                    if peer == session.info.uid {
                        continue;
                    }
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
