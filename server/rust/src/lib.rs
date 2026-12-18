//! Shared helpers for the OpenCode llm launcher/broker/sudo shim.
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LIB: &str = "/usr/local/lib/opencode";
pub const RUN: &str = "/run/opencode";
pub const LLM_USER: &str = "llm";
pub const ASKPASS: &str = "/usr/local/lib/opencode/askpass.sh";
pub const SUDO_BIN: &str = "/usr/bin/sudo";
pub const CACHE_SECONDS: u64 = 600;
pub const PROMPT_TIMEOUT: u64 = 120;

fn default_request_kind() -> String {
    "approval".to_string()
}

/// Candidate local broker sockets, in preference order:
/// 1. explicit OPENCODE_LOCAL_BROKER_SOCKET override
/// 2. the local broker daemon on this machine
/// 3. the reverse-forwarded socket exposed by SSH on the distant host
pub fn local_broker_sockets(user: &str) -> Vec<PathBuf> {
    if let Some(path) = env::var_os("OPENCODE_LOCAL_BROKER_SOCKET") {
        if !path.is_empty() {
            return vec![PathBuf::from(path)];
        }
    }
    if let Some(home) = home_for(user) {
        let state = PathBuf::from(home).join(".local/state/opencode");
        return vec![
            state.join("local-broker.sock"),
            state.join("local-broker-remote.sock"),
        ];
    }
    vec![PathBuf::from(format!(
        "/run/user/{}/opencode-local-broker.sock",
        passwd_by_name(user).map(|p| p.uid).unwrap_or(0)
    ))]
}

pub fn local_broker_disabled() -> bool {
    matches!(
        env::var("OPENCODE_LOCAL_BROKER_DISABLED").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        "unknown".to_string()
    }
}

/// Hard-wrap long text lines so dialogs don't become absurdly wide (which also
/// pushes OK/Cancel buttons far away from the list content).
pub fn wrap_text_lines(input: &str, width: usize) -> String {
    let width = width.max(20);
    let mut out = String::new();
    for (line_no, line) in input.split('\n').enumerate() {
        if line_no > 0 {
            out.push('\n');
        }
        let mut col = 0usize;
        for ch in line.chars() {
            if col >= width {
                out.push('\n');
                col = 0;
            }
            out.push(ch);
            col += 1;
        }
    }
    out
}

/// On sway/Wayland, background dialogs can open unfocused or on another
/// workspace. Best-effort: wait briefly for the dialog window by title, float
/// it, move it to the current workspace, and focus it.
pub fn popup_sway_window(title: &str) {
    let title = title.to_string();
    thread::spawn(move || {
        let mut sock = env::var("SWAYSOCK").ok().filter(|s| !s.is_empty());
        if sock.is_none() {
            let uid = unsafe { libc::getuid() };
            let runtime = env::var("XDG_RUNTIME_DIR")
                .unwrap_or_else(|_| format!("/run/user/{uid}"));
            if let Ok(entries) = fs::read_dir(&runtime) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with("sway-ipc.") && name.ends_with(".sock") {
                        sock = Some(entry.path().to_string_lossy().into_owned());
                        break;
                    }
                }
            }
        }
        let Some(sock) = sock else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(4);
        let needle = format!("\"{}\"", title.replace('"', "\\\""));
        while Instant::now() < deadline {
            let tree = Command::new("swaymsg")
                .args(["-s", &sock, "-t", "get_tree"])
                .output();
            if let Ok(out) = tree {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.contains(&needle) {
                    let esc = title.replace('\\', "\\\\").replace('"', "\\\"");
                    let crit = format!("[title=\"{esc}\"]");
                    for cmd in [
                        format!("{crit} floating enable"),
                        format!("{crit} move container to workspace current"),
                        format!("{crit} focus"),
                    ] {
                        let _ = Command::new("swaymsg")
                            .args(["-s", &sock, "-q", &cmd])
                            .status();
                    }
                    return;
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    });
}

/// Request sent from a distant/session broker (or the askpass helper) to the
/// launcher's local broker over a private Unix socket forwarded by SSH.
/// `kind` is "approval" (default) or "askpass".
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LocalApprovalRequest {
    #[serde(default = "default_request_kind")]
    pub kind: String,
    #[serde(default)]
    pub launcher: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub extra: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LocalApprovalReply {
    #[serde(default)]
    pub decision: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LauncherInfo {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    pub token: String,
    pub socket: String,
    pub session_dir: String,
    pub launcher_pid: i32,
    #[serde(default)]
    pub tty: Option<String>,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub xauthority: Option<String>,
    #[serde(default)]
    pub wayland_display: Option<String>,
    #[serde(default)]
    pub ssh_connection: Option<String>,
    #[serde(default)]
    pub ssh_tty: Option<String>,
    #[serde(default)]
    pub xdg_session_type: Option<String>,
    pub created: u64,
}

#[derive(Clone, Debug)]
pub struct Passwd {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        out.push_str(&format!("{:02x}", b));
    }
    Ok(out)
}

fn copy_c_string(ptr: *const libc::c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

pub fn passwd_by_name(name: &str) -> Option<Passwd> {
    let cname = CString::new(name).ok()?;
    let mut size = 16 * 1024usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0 as libc::c_char; size];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                cname.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && size < 1024 * 1024 {
            size *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        return Some(Passwd {
            name: copy_c_string(pwd.pw_name),
            uid: pwd.pw_uid,
            gid: pwd.pw_gid,
            home: copy_c_string(pwd.pw_dir),
            shell: copy_c_string(pwd.pw_shell),
        });
    }
}

pub fn passwd_by_uid(uid: u32) -> Option<Passwd> {
    let mut size = 16 * 1024usize;
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buf = vec![0 as libc::c_char; size];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && size < 1024 * 1024 {
            size *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        return Some(Passwd {
            name: copy_c_string(pwd.pw_name),
            uid: pwd.pw_uid,
            gid: pwd.pw_gid,
            home: copy_c_string(pwd.pw_dir),
            shell: copy_c_string(pwd.pw_shell),
        });
    }
}

pub fn group_by_name(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut size = 16 * 1024usize;
    loop {
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut buf = vec![0 as libc::c_char; size];
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrnam_r(
                cname.as_ptr(),
                &mut grp,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && size < 1024 * 1024 {
            size *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        return Some(grp.gr_gid);
    }
}

pub fn user_in_group(user: &str, group: &str) -> bool {
    if user == "root" {
        return true;
    }
    let Some(pw) = passwd_by_name(user) else {
        return false;
    };
    let Some(want_gid) = group_by_name(group) else {
        return false;
    };
    if pw.gid == want_gid {
        return true;
    }
    let Ok(cuser) = CString::new(user) else {
        return false;
    };
    let mut cap: usize = 32;
    loop {
        let mut groups = vec![0 as libc::gid_t; cap];
        let mut ngroups = cap as libc::c_int;
        let rc = unsafe {
            libc::getgrouplist(
                cuser.as_ptr(),
                pw.gid,
                groups.as_mut_ptr(),
                &mut ngroups,
            )
        };
        if rc >= 0 {
            let n = (ngroups.max(0) as usize).min(groups.len());
            groups.truncate(n);
            return groups.contains(&want_gid);
        }
        if ngroups <= cap as libc::c_int || cap > 1024 * 1024 {
            return false;
        }
        cap = ngroups as usize;
    }
}

pub fn current_username() -> Option<String> {
    let uid = unsafe { libc::getuid() };
    passwd_by_uid(uid).map(|p| p.name)
}

/// Syntactically valid sudo target user name. The broker additionally checks
/// that the account exists; names starting with `-` are rejected so a target
/// can never be mistaken for an option.
pub fn valid_target_user(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with('-')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'$')
        })
}

pub fn llm_ids() -> Option<(u32, u32)> {
    let pw = passwd_by_name(LLM_USER)?;
    let gid = group_by_name(LLM_USER).unwrap_or(pw.gid);
    Some((pw.uid, gid))
}

/// Stable runtime directory key for a launcher user's workspace. Uses a
/// deterministic FNV-1a hash so new launches for the same canonical cwd
/// reconnect to the same workspace broker and shared OpenCode service.
pub fn workspace_key(uid: u32, canonical_cwd: &Path) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    mix(&uid.to_le_bytes());
    if let Ok(meta) = fs::metadata(canonical_cwd) {
        mix(&meta.dev().to_le_bytes());
        mix(&meta.ino().to_le_bytes());
    }
    mix(canonical_cwd.as_os_str().as_bytes());
    format!("{hash:016x}")
}

pub fn home_for(user: &str) -> Option<String> {
    passwd_by_name(user).map(|p| p.home)
}

pub fn chown_path(path: &Path, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let rc = unsafe {
        libc::chown(
            cpath.as_ptr(),
            uid.unwrap_or(u32::MAX),
            gid.unwrap_or(u32::MAX),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn chmod_path(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Locate our own native dialog helper (eframe/egui; Wayland/X11, no GTK).
pub fn gui_binary() -> Option<PathBuf> {
    if let Some(value) = env::var_os("OPENCODE_GUI_BIN") {
        let path = PathBuf::from(value);
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("opencode-gui");
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    let lib_path = PathBuf::from(LIB).join("opencode-gui");
    if is_executable_file(&lib_path) {
        return Some(lib_path);
    }
    which("opencode-gui")
}

/// True when a graphical display is available for the dialog helpers.
pub fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
}

pub enum DialogOutcome {
    Output(Output),
    /// The requester closed its socket while the dialog was open.
    Cancelled,
    /// The dialog could not start, timed out, or failed to wait.
    Failed,
}

/// True when the process on the other end of the socket has closed it.
pub fn peer_disconnected(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    let rc = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            &mut byte as *mut u8 as *mut libc::c_void,
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if rc == 0 {
        return true;
    }
    if rc < 0 {
        let code = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if code == libc::EAGAIN || code == libc::EINTR {
            return false;
        }
        return true;
    }
    false
}

/// Run a dialog command, capturing stdout/stderr and killing it after
/// PROMPT_TIMEOUT. When `peer` is given, the dialog is also killed as soon as
/// the requesting connection closes (for example when sudo authenticated via
/// fingerprint and no longer needs the password prompt).
pub fn run_dialog_cancellable(
    argv: &[String],
    title: Option<&str>,
    peer: Option<&UnixStream>,
) -> DialogOutcome {
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return DialogOutcome::Failed,
    };
    if let Some(title) = title {
        popup_sway_window(title);
    }
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return DialogOutcome::Failed;
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return DialogOutcome::Failed;
    };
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
    let start = Instant::now();
    let status = loop {
        if let Some(peer) = peer {
            if peer_disconnected(peer) {
                let _ = child.kill();
                let _ = child.wait();
                return DialogOutcome::Cancelled;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(PROMPT_TIMEOUT) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return DialogOutcome::Failed;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return DialogOutcome::Failed;
            }
        }
    };
    let Ok(stdout) = out_thread.join() else {
        return DialogOutcome::Failed;
    };
    let Ok(stderr) = err_thread.join() else {
        return DialogOutcome::Failed;
    };
    DialogOutcome::Output(Output {
        status,
        stdout,
        stderr,
    })
}

/// Run a dialog command, capturing stdout/stderr and killing it after
/// PROMPT_TIMEOUT. Used by both brokers for the native and fallback dialogs.
pub fn run_dialog(argv: &[String], title: Option<&str>) -> Option<Output> {
    match run_dialog_cancellable(argv, title, None) {
        DialogOutcome::Output(output) => Some(output),
        _ => None,
    }
}

/// True when a directory exists and the current (broker) user may chdir into it.
pub fn is_enterable_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

/// Resolve the directory in which a broker command should run. A request
/// coming from the llm session often carries `/home/llm` as its cwd, which the
/// launcher user cannot enter; fall back to the launcher's home (or `/`).
pub fn command_workdir(requested: &str, launcher: &str) -> PathBuf {
    if !requested.is_empty() {
        let path = Path::new(requested);
        if is_enterable_dir(path) {
            return path.to_path_buf();
        }
    }
    if let Some(home) = home_for(launcher) {
        let path = PathBuf::from(home);
        if is_enterable_dir(&path) {
            return path;
        }
    }
    PathBuf::from("/")
}

/// Return the uid of the process on the other end of a Unix socket.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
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

/// Name of the first available GTK fallback dialog tool.
pub fn fallback_gui_name() -> Option<String> {
    let path = which("zenity")
        .or_else(|| which("kdialog"))
        .or_else(|| which("yad"))?;
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// Build argv for the fallback approval dialog (zenity/kdialog/yad).
pub fn approval_tool_argv(name: &str, title: &str, text: &str) -> Vec<String> {
    let wrapped = wrap_text_lines(text, 100);
    if name == "zenity" {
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
            text.into(),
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
    }
}

/// Build argv for the fallback password dialog (zenity/kdialog/yad).
pub fn password_tool_argv(name: &str, title: &str, prompt: &str) -> Vec<String> {
    if name == "zenity" {
        vec![
            "zenity".into(),
            "--password".into(),
            "--title".into(),
            title.into(),
            "--text".into(),
            prompt.into(),
            "--modal".into(),
        ]
    } else if name == "kdialog" {
        vec![
            "kdialog".into(),
            "--title".into(),
            title.into(),
            "--password".into(),
            prompt.into(),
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
    }
}

/// Errors meaning a dialog tool could not open its display rather than the
/// user closing/cancelling the dialog.
pub fn is_display_error(error: &str) -> bool {
    let error = error.to_lowercase();
    error.contains("cannot open display")
        || error.contains("failed to open display")
        || error.contains("gtk-warning")
        || error.contains("wayland")
}

/// Strip the single trailing newline (and CR) added by dialog tools.
pub fn trim_dialog_password(output: &str) -> String {
    let mut password = output.to_string();
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    password
}

pub fn parse_gui_choice(answer: &str) -> String {
    let normalized = answer.trim().to_lowercase();
    if normalized == "approve once" || normalized == "approve" || normalized == "ok" {
        "approve".to_string()
    } else if normalized == "accept for 10 min" || normalized == "accept10" {
        "accept10".to_string()
    } else {
        "deny".to_string()
    }
}

pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub fn load_launcher(path: &str) -> Result<LauncherInfo, String> {
    let data = fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    serde_json::from_slice(&data).map_err(|e| format!("cannot parse {path}: {e}"))
}

/// Open a file mode 0600 when creating it, without changing an existing mode.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let _ = chmod_path(path, 0o600);
    Ok(file)
}
