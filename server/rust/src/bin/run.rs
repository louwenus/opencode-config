//! Run as `llm`: set the launcher environment and exec the real OpenCode.
use opencode_llm::*;
use serde_json::Value;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn service_port(registration: &Path) -> Option<(i32, u16)> {
    let data = fs::read(registration).ok()?;
    let value: Value = serde_json::from_slice(&data).ok()?;
    let pid = value.get("pid")?.as_i64()?;
    let pid = i32::try_from(pid).ok()?;
    let url = value.get("url")?.as_str()?;
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let (_, port) = rest.rsplit_once(':')?;
    let port = port.trim_end_matches('/').parse::<u16>().ok()?;
    Some((pid, port))
}

fn tcp_ready(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn service_healthy(registration: &Path) -> Option<i32> {
    let (pid, port) = service_port(registration)?;
    if pid_alive(pid) && tcp_ready(port) {
        Some(pid)
    } else {
        None
    }
}

fn lock_start_file(path: &Path) -> Result<fs::File, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let fd = file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("cannot lock {}: {error}", path.display()));
    }
}

fn launcher_fallback_dir(llm_home: &str, info: &LauncherInfo) -> Result<PathBuf, String> {
    let name = passwd_by_uid(info.uid)
        .map(|pw| pw.name)
        .filter(|name| {
            !name.is_empty()
                && name != "."
                && name != ".."
                && name.bytes().all(|byte| byte != b'/' && byte != 0)
        })
        .ok_or_else(|| format!("cannot resolve launcher username for uid {}", info.uid))?;
    let path = Path::new(llm_home).join(name);
    fs::create_dir_all(&path)
        .map_err(|error| format!("cannot create fallback directory {}: {error}", path.display()))?;
    Ok(path)
}

fn should_ensure_service(rest: &[String]) -> bool {
    if rest.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--help" | "-h" | "--version" | "--standalone" | "--server"
        ) || arg.starts_with("--server=")
    }) {
        return false;
    }
    let first = rest.iter().find(|arg| !arg.starts_with('-'));
    match first.map(|arg| arg.as_str()) {
        Some(
            "service"
            | "serve"
            | "auth"
            | "mcp"
            | "plugin"
            | "models"
            | "upgrade"
            | "update"
            | "uninstall"
            | "completions"
            | "machine"
            | "pair"
            | "acp"
            | "debug",
        ) => false,
        _ => true,
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{} is not owned by the current user", path.display()));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot set permissions on {}: {error}", path.display()))?;
    Ok(())
}

fn ensure_workspace_service(real: &str, state_dir: &Path) -> Result<(), String> {
    if !state_dir.is_dir() {
        return Err(format!("workspace state directory {} is missing", state_dir.display()));
    }
    let _lock = lock_start_file(&state_dir.join("service-start.lock"))?;
    let registration = state_dir.join("opencode").join("service.json");
    if service_healthy(&registration).is_some() {
        return Ok(());
    }
    if let Some(parent) = registration.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(&registration);
    let log_path = state_dir.join("service.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&log_path)
        .map_err(|e| format!("cannot open {}: {e}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("cannot duplicate {}: {e}", log_path.display()))?;
    let mut command = Command::new(real);
    command
        .args(["serve", "--service", "--port", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start workspace service: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let child_pid = child.id() as i32;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("workspace service exited during startup: {status}"));
        }
        if let Some((pid, port)) = service_port(&registration) {
            if pid == child_pid && pid_alive(pid) && tcp_ready(port) {
                // Dropping the Child handle keeps the detached service alive; it
                // is reparented when the OpenCode client process exits.
                drop(child);
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "workspace service did not become healthy within 12s; see {}",
                log_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(75));
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut launcher_file: Option<String> = None;
    let mut real: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut state_dir: Option<String> = None;
    let mut shared_dir: Option<String> = None;
    let mut lib = PathBuf::from(LIB);
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--launcher-file" => {
                i += 1;
                launcher_file = args.get(i).cloned();
            }
            "--real" => {
                i += 1;
                real = args.get(i).cloned();
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).cloned();
            }
            "--lib" => {
                i += 1;
                if let Some(value) = args.get(i) {
                    lib = PathBuf::from(value);
                }
            }
            "--state-dir" => {
                i += 1;
                state_dir = args.get(i).cloned();
            }
            "--shared-dir" => {
                i += 1;
                shared_dir = args.get(i).cloned();
            }
            "--" => {
                rest.extend_from_slice(&args[i + 1..]);
                break;
            }
            other => rest.push(other.to_string()),
        }
        i += 1;
    }

    let Some(launcher_file) = launcher_file else {
        eprintln!("opencode: missing --launcher-file");
        std::process::exit(1);
    };
    let Some(real) = real else {
        eprintln!("opencode: missing --real");
        std::process::exit(1);
    };
    let info = load_launcher(&launcher_file).unwrap_or_else(|e| {
        eprintln!("opencode: cannot read launcher metadata: {e}");
        std::process::exit(1);
    });

    let requested = cwd.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string())
    });
    let llm_home = home_for(LLM_USER).unwrap_or_else(|| "/home/llm".to_string());
    let workspace_state: Option<PathBuf> = state_dir.map(PathBuf::from);
    let fallback_dir = || -> PathBuf {
        match launcher_fallback_dir(&llm_home, &info) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("opencode: {error}");
                std::process::exit(1);
            }
        }
    };
    if env::var_os("OPENCODE_SESSION_MAPPING_FAILED").is_some() {
        env::remove_var("OPENCODE_SESSION_MAPPING_FAILED");
        let fallback = fallback_dir();
        if let Err(error) = env::set_current_dir(&fallback) {
            eprintln!(
                "opencode: cannot change to {}: {error}",
                fallback.display()
            );
            std::process::exit(1);
        }
    } else {
        let started_in = PathBuf::from(&requested);
        if env::set_current_dir(&started_in).is_err() {
            let fallback = fallback_dir();
            eprintln!(
                "opencode: warning: cannot enter {}; starting in {}.",
                started_in.display(),
                fallback.display()
            );
            if let Err(error) = env::set_current_dir(&fallback) {
                eprintln!(
                    "opencode: cannot change to {}: {error}",
                    fallback.display()
                );
                std::process::exit(1);
            }
        } else {
            let readable = CString::new(".")
                .ok()
                .map(|c| unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::X_OK) } == 0)
                .unwrap_or(false);
            if !readable {
                let fallback = fallback_dir();
                eprintln!(
                    "opencode: warning: {} is not readable by llm; starting in {}.\n\
                     opencode: use 'sudo -u {}' for files owned by the launcher.",
                    started_in.display(),
                    fallback.display(),
                    info.user
                );
                if let Err(error) = env::set_current_dir(&fallback) {
                    eprintln!(
                        "opencode: cannot change to {}: {error}",
                        fallback.display()
                    );
                    std::process::exit(1);
                }
            }
        }
    }

    env::set_var("OPENCODE_LAUNCHER_FILE", &launcher_file);
    env::set_var("OPENCODE_LAUNCHER_USER", &info.user);
    env::set_var("OPENCODE_LAUNCHER_UID", info.uid.to_string());
    env::set_var("OPENCODE_SESSION_DIR", &info.session_dir);
    if let Some(state) = &workspace_state {
        if let Err(error) = ensure_private_dir(state) {
            eprintln!("opencode: cannot prepare workspace state directory: {error}");
            std::process::exit(1);
        }
        env::set_var("XDG_STATE_HOME", state);
        let data_home = state.join("data");
        if let Err(error) = ensure_private_dir(&data_home) {
            eprintln!("opencode: cannot prepare workspace data directory: {error}");
            std::process::exit(1);
        }
        env::set_var("XDG_DATA_HOME", &data_home);
        env::remove_var("OPENCODE_DB");
        let shared_home = match shared_dir.as_deref() {
            Some(value) => PathBuf::from(value),
            None => {
                let valid_user = !info.user.is_empty()
                    && info.user != "."
                    && info.user != ".."
                    && info.user
                        .bytes()
                        .all(|byte| byte != b'/' && byte != 0);
                if !valid_user {
                    eprintln!("opencode: cannot derive shared state directory from launcher username");
                    std::process::exit(1);
                }
                state
                    .parent()
                    .unwrap_or(state)
                    .join("shared")
                    .join(&info.user)
            }
        };
        if let Err(error) = ensure_private_dir(&shared_home) {
            eprintln!("opencode: cannot prepare shared state directory: {error}");
            std::process::exit(1);
        }
        env::set_var("OPENCODE_SHARED_STATE_DIR", &shared_home);
    }
    let path = env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
    env::set_var("PATH", format!("{}/bin:{path}", lib.display()));
    if let Some(display) = &info.display {
        if env::var_os("DISPLAY").is_none() {
            env::set_var("DISPLAY", display);
        }
    }
    if let Some(xauthority) = &info.xauthority {
        if env::var_os("XAUTHORITY").is_none() {
            env::set_var("XAUTHORITY", xauthority);
        }
    }
    if let Some(wayland_display) = &info.wayland_display {
        if env::var_os("WAYLAND_DISPLAY").is_none() {
            env::set_var("WAYLAND_DISPLAY", wayland_display);
        }
    }

    if let Some(state) = &workspace_state {
        if should_ensure_service(&rest) {
            if let Err(error) = ensure_workspace_service(&real, state) {
                eprintln!("opencode: warning: workspace service unavailable: {error}");
            }
        }
    }

    let error = Command::new(&real).args(&rest).exec();
    eprintln!("opencode: cannot exec {}: {error}", real);
    std::process::exit(1);
}
