//! OpenCode launcher wrapper.
//!
//! - when invoked as `llm`, exec the real OpenCode binary (passthrough)
//! - when invoked by a member of group `llm`, start a per-session auth broker
//!   as the invoking user, then exec OpenCode as `llm` with launcher metadata.
use opencode_llm::*;
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn fail(msg: &str) -> ! {
    eprintln!("opencode: {msg}");
    std::process::exit(1);
}

fn executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn usable_session_helper(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| {
            let mode = meta.permissions().mode();
            meta.is_file() && meta.uid() == 0 && mode & 0o4000 != 0 && mode & 0o111 != 0
        })
        .unwrap_or(false)
}

fn find_real() -> PathBuf {
    let self_real = env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());
    let is_self = |candidate: &Path| {
        self_real
            .as_ref()
            .is_some_and(|me| fs::canonicalize(candidate).ok().as_ref() == Some(me))
    };
    if let Some(value) = env::var_os("OPENCODE_REAL_BIN") {
        let candidate = PathBuf::from(value);
        if executable(&candidate) && !is_self(&candidate) {
            return candidate;
        }
    }
    let system_opencode = Path::new("/usr/bin/opencode");
    if executable(system_opencode) && !is_self(system_opencode) {
        return system_opencode.to_path_buf();
    }
    if let Some(home) = home_for(LLM_USER) {
        let candidate = PathBuf::from(home).join(".opencode/bin/opencode");
        if executable(&candidate) && !is_self(&candidate) {
            return candidate;
        }
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join("opencode");
            if !executable(&candidate) {
                continue;
            }
            if is_self(&candidate) {
                continue;
            }
            return candidate;
        }
    }
    fail("cannot find the real opencode binary");
}

/// Return the canonical cwd when it is strictly below the launcher's home
/// (and not the home directory itself). Such sessions use the setuid session
/// helper to expose just that subtree via an ID-mapped mount.
fn session_mapped_cwd(user: &str, cwd: &Path) -> Option<PathBuf> {
    let home = fs::canonicalize(home_for(user)?).ok()?;
    if home == Path::new("/") {
        return None;
    }
    let cwd = fs::canonicalize(cwd).ok()?;
    if cwd == home || !cwd.starts_with(&home) || !cwd.is_dir() {
        return None;
    }
    Some(cwd)
}

struct WorkspacePaths {
    /// Transient broker runtime directory under /run.
    base: PathBuf,
    /// Persistent OpenCode state directory under the llm home.
    state: PathBuf,
    /// Persistent per-launcher shared state directory under llm home.
    shared: PathBuf,
}

fn workspace_state_root() -> Result<PathBuf, String> {
    if let Some(value) = env::var_os("OPENCODE_SESSIONS_DIR") {
        let path = PathBuf::from(value);
        if !path.is_absolute() {
            return Err("OPENCODE_SESSIONS_DIR must be an absolute path".to_string());
        }
        return Ok(path);
    }
    let home = home_for(LLM_USER)
        .filter(|home| !home.is_empty())
        .ok_or_else(|| format!("cannot resolve home directory for {LLM_USER}"))?;
    Ok(PathBuf::from(home).join("sessions"))
}

fn workspace_shared_root(user: &str) -> Result<PathBuf, String> {
    if user.is_empty()
        || user == "."
        || user == ".."
        || user.bytes().any(|byte| byte == b'/' || byte == 0)
    {
        return Err("launcher username is not a safe directory name".to_string());
    }
    // Workspace keys are 16 hex characters, so the reserved `shared/`
    // namespace cannot collide with a per-workspace state directory.
    Ok(workspace_state_root()?.join("shared").join(user))
}

fn open_dir_path(path: &Path) -> Result<OwnedFd, String> {
    let cpath = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| "path contains NUL byte".to_string())?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "cannot open {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_dir(parent: RawFd, name: &str) -> Result<OwnedFd, String> {
    let cname = CString::new(name).map_err(|_| "name contains NUL byte".to_string())?;
    let fd = unsafe {
        libc::openat(
            parent,
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "cannot open directory {name}: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn mkdirat_dir(parent: RawFd, name: &str, mode: u32) -> Result<(), String> {
    let cname = CString::new(name).map_err(|_| "name contains NUL byte".to_string())?;
    let rc = unsafe { libc::mkdirat(parent, cname.as_ptr(), mode as libc::mode_t) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EEXIST) {
        Ok(())
    } else {
        Err(format!("cannot create directory {name}: {error}"))
    }
}

fn fstat_fd(fd: RawFd) -> Result<libc::stat, String> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut stat) };
    if rc == 0 {
        Ok(stat)
    } else {
        Err(format!("fstat failed: {}", io::Error::last_os_error()))
    }
}

fn fchmod_fd(fd: RawFd, mode: u32) -> Result<(), String> {
    let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("fchmod failed: {}", io::Error::last_os_error()))
    }
}

fn fchown_fd(fd: RawFd, uid: u32, gid: u32) -> Result<(), String> {
    let rc = unsafe { libc::fchown(fd, uid as libc::uid_t, gid as libc::gid_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("fchown failed: {}", io::Error::last_os_error()))
    }
}

fn ensure_sticky_dir(fd: RawFd, expected_uid: u32, uid: u32, llm_gid: u32, label: &str) -> Result<(), String> {
    let stat = fstat_fd(fd)?;
    if stat.st_uid == expected_uid {
        fchown_fd(fd, uid, llm_gid)?;
        fchmod_fd(fd, 0o3770)?;
        return Ok(());
    }
    if stat.st_uid == 0 {
        let mode = stat.st_mode & 0o7777;
        if mode & 0o1000 == 0 || mode & 0o002 != 0 || mode & 0o020 == 0 {
            return Err(format!(
                "{label} must be sticky root:llm (3770); re-run server/install-server.sh"
            ));
        }
        return Ok(());
    }
    Err(format!("{label} is not owned by the launcher or root"))
}

fn prepare_workspace_paths(
    run_dir: &Path,
    uid: u32,
    llm_gid: u32,
    cwd: &Path,
    user: &str,
) -> Result<WorkspacePaths, String> {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let key = workspace_key(uid, &canonical);
    let run_fd = open_dir_path(run_dir).map_err(|e| format!("{e}; run server/install-server.sh"))?;
    ensure_sticky_dir(run_fd.as_raw_fd(), uid, uid, llm_gid, &run_dir.display().to_string())?;
    mkdirat_dir(run_fd.as_raw_fd(), "workspaces", 0o3770)?;
    let ws_fd = openat_dir(run_fd.as_raw_fd(), "workspaces")?;
    ensure_sticky_dir(
        ws_fd.as_raw_fd(),
        uid,
        uid,
        llm_gid,
        &run_dir.join("workspaces").display().to_string(),
    )?;
    mkdirat_dir(ws_fd.as_raw_fd(), &key, 0o750)?;
    let base_fd = openat_dir(ws_fd.as_raw_fd(), &key)?;
    let base_stat = fstat_fd(base_fd.as_raw_fd())?;
    if base_stat.st_uid != uid {
        return Err(format!(
            "workspace directory {} is not owned by the launcher",
            run_dir.join("workspaces").join(&key).display()
        ));
    }
    fchown_fd(base_fd.as_raw_fd(), uid, llm_gid)?;
    fchmod_fd(base_fd.as_raw_fd(), 0o750)?;
    let base = run_dir.join("workspaces").join(&key);
    let state = workspace_state_root()?.join(&key);
    let shared = workspace_shared_root(user)?;
    Ok(WorkspacePaths { base, state, shared })
}

fn lock_broker_start(path: &Path) -> Result<fs::File, String> {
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

fn reusable_broker(
    launcher_file: &Path,
    socket: &str,
    user: &str,
    uid: u32,
    sdir: &Path,
) -> Option<LauncherInfo> {
    let path = launcher_file.to_str()?;
    let info = load_launcher(path).ok()?;
    if info.user != user
        || info.uid != uid
        || info.session_dir != sdir.to_string_lossy()
        || info.socket != socket
    {
        return None;
    }
    if !Path::new(&info.socket).exists() {
        return None;
    }
    UnixStream::connect(&info.socket).ok().map(|_| info)
}

fn write_launcher_file(
    path: &Path,
    info: &LauncherInfo,
    uid: u32,
    llm_gid: u32,
) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(info)
        .map_err(|e| format!("cannot encode launcher metadata: {e}"))?;
    let suffix = random_hex(4).map_err(|e| format!("cannot read random data: {e}"))?;
    let tmp = path.with_file_name(format!(
        ".launcher.{}.{}.tmp",
        std::process::id(),
        suffix
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    if let Err(error) = file.write_all(&json).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {error}", tmp.display()));
    }
    drop(file);
    if let Err(error) = chmod_path(&tmp, 0o644) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot chmod {}: {error}", tmp.display()));
    }
    if let Err(error) = chown_path(&tmp, Some(uid), Some(llm_gid)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot chown {}: {error}", tmp.display()));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot install {}: {error}", path.display()));
    }
    Ok(())
}

fn tty_name() -> Option<String> {
    if !io::stdin().is_terminal() {
        return None;
    }
    let ptr = unsafe { libc::ttyname(libc::STDIN_FILENO) };
    if ptr.is_null() {
        None
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .ok()
            .map(|s| s.to_string())
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let user = current_username().unwrap_or_else(|| fail("cannot determine current user"));
    let real = find_real();

    if user == LLM_USER {
        let err = Command::new(&real).args(&args).exec();
        fail(&format!("cannot exec {}: {err}", real.display()));
    }

    if !user_in_group(&user, LLM_USER) {
        fail(&format!(
            "user {user} is not in group '{LLM_USER}' (ask the admin to add it)"
        ));
    }
    let Some((_llm_uid, llm_gid)) = llm_ids() else {
        fail(&format!("group '{LLM_USER}' does not exist"));
    };
    // OPENCODE_RUN_DIR is an explicit test override; production uses /run/opencode.
    let run_dir = env::var_os("OPENCODE_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(RUN));
    if !run_dir.is_dir() {
        fail(&format!(
            "{} is missing; run the one-time server setup (see server/README.md)",
            run_dir.display()
        ));
    }

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let workspace = prepare_workspace_paths(&run_dir, uid, llm_gid, &cwd, &user)
        .unwrap_or_else(|e| fail(&format!("cannot prepare workspace paths: {e}")));
    let sdir = workspace.base.clone();
    let state_dir = workspace.state.clone();
    let shared_dir = workspace.shared.clone();
    let _broker_lock = lock_broker_start(&sdir.join("broker.lock"))
        .unwrap_or_else(|e| fail(&format!("cannot serialize workspace broker startup: {e}")));

    let socket_path = sdir.join("broker.sock");
    let socket = socket_path.to_string_lossy().into_owned();
    let launcher_file = sdir.join("launcher.json");

    // OPENCODE_LIB is an explicit test override; production uses LIB.
    let lib = env::var_os("OPENCODE_LIB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(LIB));
    let broker_path = lib.join("broker");

    let mut broker_child: Option<std::process::Child> = None;
    let info = if let Some(mut existing) =
        reusable_broker(&launcher_file, &socket, &user, uid, &sdir)
    {
        existing.tty = tty_name();
        existing.display = env::var("DISPLAY").ok();
        existing.xauthority = env::var("XAUTHORITY").ok();
        existing.wayland_display = env::var("WAYLAND_DISPLAY").ok();
        existing.ssh_connection = env::var("SSH_CONNECTION").ok();
        existing.ssh_tty = env::var("SSH_TTY").ok();
        existing.xdg_session_type = env::var("XDG_SESSION_TYPE").ok();
        existing.launcher_pid = std::process::id() as i32;
        if let Err(error) = write_launcher_file(&launcher_file, &existing, uid, llm_gid) {
            fail(&format!("cannot refresh launcher metadata: {error}"));
        }
        existing
    } else {
        if UnixStream::connect(&socket).is_ok() {
            fail(&format!(
                "workspace broker socket {} is live but its metadata is invalid; remove the stale socket after stopping the old broker",
                socket_path.display()
            ));
        }
        let _ = fs::remove_file(&socket_path);
        let token =
            random_hex(32).unwrap_or_else(|e| fail(&format!("cannot read random data: {e}")));
        let info = LauncherInfo {
            user: user.clone(),
            uid,
            gid,
            token,
            socket: socket.clone(),
            session_dir: sdir.to_string_lossy().into_owned(),
            launcher_pid: std::process::id() as i32,
            tty: tty_name(),
            display: env::var("DISPLAY").ok(),
            xauthority: env::var("XAUTHORITY").ok(),
            wayland_display: env::var("WAYLAND_DISPLAY").ok(),
            ssh_connection: env::var("SSH_CONNECTION").ok(),
            ssh_tty: env::var("SSH_TTY").ok(),
            xdg_session_type: env::var("XDG_SESSION_TYPE").ok(),
            created: now_secs(),
        };
        write_launcher_file(&launcher_file, &info, uid, llm_gid)
            .unwrap_or_else(|e| fail(&e));

        let broker_log = sdir.join("broker.log");
        let log = match open_private_append(&broker_log) {
            Ok(file) => file,
            Err(error) => fail(&format!("cannot open {}: {error}", broker_log.display())),
        };
        let mut broker = Command::new(&broker_path);
        broker
            .arg("--launcher-file")
            .arg(&launcher_file)
            .arg("--persist")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap_or_else(|e| {
                fail(&format!("cannot duplicate broker log: {e}"))
            })))
            .stderr(Stdio::from(log));
        if let Ok(test) = env::var("OPENCODE_BROKER_TEST_APPROVE") {
            broker.arg("--test-approve").arg(test);
        }
        unsafe {
            broker.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = broker.spawn().unwrap_or_else(|e| {
            fail(&format!(
                "cannot start auth broker {}: {e}",
                broker_path.display()
            ))
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if socket_path.exists() {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                fail(&format!(
                    "auth broker failed to start ({status}); see {}",
                    broker_log.display()
                ));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                fail(&format!(
                    "auth broker socket did not appear; see {}",
                    broker_log.display()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        broker_child = Some(child);
        info
    };
    let _ = &info;
    drop(_broker_lock);
    let run = lib.join("run-opencode");

    let helper = env::var_os("OPENCODE_SESSION_HELPER")
        .map(PathBuf::from)
        .unwrap_or_else(|| lib.join("session-run"));
    if usable_session_helper(&helper) {
        if let Some(mapped_cwd) = session_mapped_cwd(&user, &cwd) {
            let mut cmd = Command::new(&helper);
            // Helper arguments are separated from the verbatim run-opencode
            // argument list by "--".
            cmd.arg("--cwd")
                .arg(&mapped_cwd)
                .arg("--")
                .arg("--launcher-file")
                .arg(&launcher_file)
                .arg("--real")
                .arg(&real)
                .arg("--cwd")
                .arg(&mapped_cwd)
                .arg("--lib")
                .arg(&lib)
                .arg("--state-dir")
                .arg(&state_dir)
                .arg("--shared-dir")
                .arg(&shared_dir)
                .arg("--")
                .args(&args);
            let error = cmd.exec();
            if let Some(child) = broker_child.as_mut() {
                let _ = child.kill();
            }
            fail(&format!(
                "cannot exec session helper {}: {error}",
                helper.display()
            ));
        }
    }

    let sudo = env::var_os("OPENCODE_SUDO_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if Path::new(SUDO_BIN).is_file() {
                PathBuf::from(SUDO_BIN)
            } else {
                PathBuf::from("sudo")
            }
        });
    let mut cmd = Command::new(sudo);
    cmd.arg("-H")
        .arg("-u")
        .arg(LLM_USER)
        .arg(&run)
        .arg("--launcher-file")
        .arg(&launcher_file)
        .arg("--real")
        .arg(&real)
        .arg("--cwd")
        .arg(&cwd)
        .arg("--lib")
        .arg(&lib)
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--shared-dir")
        .arg(&shared_dir)
        .arg("--")
        .args(&args);
    let error = cmd.exec();
    if let Some(child) = broker_child.as_mut() {
        let _ = child.kill();
    }
    fail(&format!("cannot exec sudo: {error}"));
}
