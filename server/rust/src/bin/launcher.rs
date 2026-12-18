//! OpenCode launcher wrapper.
//!
//! - when invoked as `llm`, exec the real OpenCode binary (passthrough)
//! - when invoked by a member of group `llm`, start a per-session auth broker
//!   as the invoking user, then exec OpenCode as `llm` with launcher metadata.
use opencode_llm::*;
use std::env;
use std::ffi::CStr;
use std::fs;
use std::io::{self, IsTerminal};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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
    let suffix = random_hex(4).unwrap_or_else(|e| fail(&format!("cannot read random data: {e}")));
    let sdir = run_dir.join(format!("session-{}-{}", now_secs(), suffix));
    if let Err(error) = fs::create_dir(&sdir) {
        fail(&format!(
            "cannot create session directory {}: {error}\n\
             If you were just added to group '{LLM_USER}', log out and back in first.",
            sdir.display()
        ));
    }
    let _ = chmod_path(&sdir, 0o755);
    let _ = chown_path(&sdir, Some(uid), Some(llm_gid));

    let token = random_hex(32).unwrap_or_else(|e| fail(&format!("cannot read random data: {e}")));
    let socket = sdir.join("broker.sock").to_string_lossy().into_owned();
    let info = LauncherInfo {
        user: user.clone(),
        uid,
        gid,
        token,
        socket,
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
    let launcher_file = sdir.join("launcher.json");
    let json = serde_json::to_vec_pretty(&info)
        .unwrap_or_else(|e| fail(&format!("cannot encode launcher metadata: {e}")));
    if let Err(error) = fs::write(&launcher_file, json) {
        fail(&format!(
            "cannot write {}: {error}",
            launcher_file.display()
        ));
    }
    let _ = chmod_path(&launcher_file, 0o644);
    let _ = chown_path(&launcher_file, Some(uid), Some(llm_gid));

    let broker_log = sdir.join("broker.log");
    let log = match open_private_append(&broker_log) {
        Ok(file) => file,
        Err(error) => fail(&format!("cannot open {}: {error}", broker_log.display())),
    };

    // OPENCODE_LIB is an explicit test override; production uses LIB.
    let lib = env::var_os("OPENCODE_LIB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(LIB));
    let broker_path = lib.join("broker");
    let mut broker = Command::new(&broker_path);
    broker
        .arg("--launcher-file")
        .arg(&launcher_file)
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
    let mut child = broker
        .spawn()
        .unwrap_or_else(|e| fail(&format!("cannot start auth broker {}: {e}", broker_path.display())));

    let socket_path = Path::new(&info.socket);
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
            fail(&format!(
                "auth broker socket did not appear; see {}",
                broker_log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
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
                .arg("--")
                .args(&args);
            let error = cmd.exec();
            let _ = child.kill();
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
        .arg("--")
        .args(&args);
    let error = cmd.exec();
    let _ = child.kill();
    fail(&format!("cannot exec sudo: {error}"));
}
