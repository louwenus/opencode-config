//! Run as `llm`: set the launcher environment and exec the real OpenCode.
use opencode_llm::*;
use std::env;
use std::ffi::CString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut launcher_file: Option<String> = None;
    let mut real: Option<String> = None;
    let mut cwd: Option<String> = None;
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
    if env::var_os("OPENCODE_SESSION_MAPPING_FAILED").is_some() {
        env::remove_var("OPENCODE_SESSION_MAPPING_FAILED");
        let fallback = PathBuf::from(&llm_home);
        if let Err(error) = env::set_current_dir(&fallback) {
            eprintln!(
                "opencode: cannot change to {}: {error}",
                fallback.display()
            );
            std::process::exit(1);
        }
    } else {
        let mut started_in = PathBuf::from(&requested);
        if env::set_current_dir(&started_in).is_err() {
            started_in = PathBuf::from(&llm_home);
            if let Err(error) = env::set_current_dir(&started_in) {
                eprintln!(
                    "opencode: cannot change to {}: {error}",
                    started_in.display()
                );
                std::process::exit(1);
            }
        }
        let readable = CString::new(".")
            .ok()
            .map(|c| unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::X_OK) } == 0)
            .unwrap_or(false);
        if !readable {
            eprintln!(
                "opencode: warning: {} is not readable by llm; starting in {}.\n\
                 opencode: use 'sudo -u {}' for files owned by the launcher.",
                started_in.display(),
                llm_home,
                info.user
            );
            let _ = env::set_current_dir(&llm_home);
        }
    }

    env::set_var("OPENCODE_LAUNCHER_FILE", &launcher_file);
    env::set_var("OPENCODE_LAUNCHER_USER", &info.user);
    env::set_var("OPENCODE_LAUNCHER_UID", info.uid.to_string());
    env::set_var("OPENCODE_SESSION_DIR", &info.session_dir);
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
    if let Some(wayland) = &info.wayland_display {
        if env::var_os("WAYLAND_DISPLAY").is_none() {
            env::set_var("WAYLAND_DISPLAY", wayland);
        }
    }

    let error = Command::new(&real).args(&rest).exec();
    eprintln!("opencode: cannot exec {}: {error}", real);
    std::process::exit(1);
}
