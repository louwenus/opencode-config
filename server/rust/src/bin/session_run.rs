//! Setuid-root session launcher for OpenCode.
//!
//! The unprivileged OpenCode wrapper invokes this helper when the launch
//! directory is strictly below the launcher's home. The helper:
//!
//! 1. validates the caller and the target directory using its real UID and
//!    passwd entry (never environment-supplied identities),
//! 2. creates an ID-mapped mount of the target directory where the launcher's
//!    UID/GID and `llm`'s UID/GID are swapped,
//! 3. hides the rest of the launcher's home inside a private mount namespace,
//!    reconstructing only the path components leading to the target directory,
//! 4. drops all privileges to `llm`, and execs `/usr/local/lib/opencode/run-opencode`.
//!
//! New files written through the ID-mapped mount are stored on disk with the
//! launcher's ownership; the OpenCode process still runs as `llm`.
use opencode_llm::*;
use std::env;
use std::ffi::{CString, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const RUN_OPENCODE: &str = "/usr/local/lib/opencode/run-opencode";

const AT_EMPTY_PATH: libc::c_uint = 0x1000;
const OPEN_TREE_CLONE: libc::c_uint = 1;
const OPEN_TREE_CLOEXEC: libc::c_uint = libc::O_CLOEXEC as libc::c_uint;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x0000_0004;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

fn die(message: &str) -> ! {
    eprintln!("opencode: {message}");
    std::process::exit(1);
}

fn os_error(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

fn c_path(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "path contains NUL byte".to_string())
}

struct Caller {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
    llm_name: String,
    llm_uid: u32,
    llm_gid: u32,
    llm_home: String,
    llm_shell: String,
}

fn validate_caller() -> Result<Caller, String> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("session-run must be installed setuid root".to_string());
    }
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        return Err("refusing to run session-run for uid 0".to_string());
    }
    let pw = passwd_by_uid(uid).ok_or_else(|| format!("unknown caller uid {uid}"))?;
    let llm_pw = passwd_by_name(LLM_USER)
        .ok_or_else(|| format!("unknown service account '{LLM_USER}'"))?;
    let (llm_uid, llm_gid) = llm_ids()
        .ok_or_else(|| format!("service account '{LLM_USER}' does not exist"))?;
    let llm_shell = if llm_pw.shell.is_empty() {
        "/bin/sh".to_string()
    } else {
        llm_pw.shell
    };
    if uid == llm_uid || pw.name == LLM_USER {
        return Err(format!("service account '{LLM_USER}' cannot invoke session-run"));
    }
    if !user_in_group(&pw.name, LLM_USER) {
        return Err(format!(
            "user {} is not in group '{LLM_USER}'",
            pw.name
        ));
    }
    Ok(Caller {
        name: pw.name,
        uid,
        gid: pw.gid,
        home: pw.home,
        llm_name: llm_pw.name,
        llm_uid,
        llm_gid,
        llm_home: llm_pw.home,
        llm_shell,
    })
}

struct ParsedArgs {
    cwd: PathBuf,
}

fn parse_args(args: &[OsString]) -> Result<ParsedArgs, String> {
    let mut launcher_file: Option<OsString> = None;
    let mut real: Option<OsString> = None;
    let mut cwd: Option<OsString> = None;
    let mut lib: Option<OsString> = None;
    let mut i = 0usize;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            return Err("non-UTF-8 option before --".to_string());
        };
        if arg == "--" {
            break;
        }
        let slot = match arg {
            "--launcher-file" => &mut launcher_file,
            "--real" => &mut real,
            "--cwd" => &mut cwd,
            "--lib" => &mut lib,
            other => return Err(format!("unexpected argument before --: {other}")),
        };
        if slot.is_some() {
            return Err(format!("duplicate option {arg}"));
        }
        let value = args
            .get(i + 1)
            .cloned()
            .ok_or_else(|| format!("{arg} needs a value"))?;
        *slot = Some(value);
        i += 2;
    }
    let launcher_file = launcher_file.ok_or_else(|| "missing --launcher-file".to_string())?;
    if launcher_file.is_empty() {
        return Err("empty --launcher-file".to_string());
    }
    let real = real.ok_or_else(|| "missing --real".to_string())?;
    if real.is_empty() {
        return Err("empty --real".to_string());
    }
    let cwd = cwd.ok_or_else(|| "missing --cwd".to_string())?;
    if cwd.is_empty() {
        return Err("empty --cwd".to_string());
    }
    if let Some(value) = &lib {
        if value.is_empty() {
            return Err("empty --lib".to_string());
        }
    }
    Ok(ParsedArgs {
        cwd: PathBuf::from(cwd),
    })
}

fn open_dir_nofollow(path: &Path) -> Result<OwnedFd, String> {
    let c = c_path(path)?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(os_error(&format!("cannot open {}", path.display())));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn walk_below(home_fd: RawFd, relative: &Path) -> Result<OwnedFd, String> {
    let mut current: Option<OwnedFd> = None;
    let mut dirfd = home_fd;
    let mut count = 0usize;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err("invalid component in --cwd".to_string());
        };
        if name.as_bytes() == b"." || name.as_bytes() == b".." {
            return Err("invalid component in --cwd".to_string());
        }
        let cname = CString::new(name.as_bytes())
            .map_err(|_| "path component contains NUL byte".to_string())?;
        let fd = unsafe {
            libc::openat(
                dirfd,
                cname.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(os_error("cannot open --cwd component"));
        }
        let next = unsafe { OwnedFd::from_raw_fd(fd) };
        dirfd = next.as_raw_fd();
        current = Some(next);
        count += 1;
    }
    if count == 0 {
        return Err("refusing to map the home directory itself".to_string());
    }
    Ok(current.expect("non-empty path"))
}

fn write_proc(path: &str, data: &str) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| format!("cannot open {path}: {error}"))?;
    file.write_all(data.as_bytes())
        .map_err(|error| format!("cannot write {path}: {error}"))
}

fn read_byte(fd: RawFd) -> Result<u8, String> {
    let mut byte = 0u8;
    loop {
        let rc = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if rc == 1 {
            return Ok(byte);
        }
        if rc == 0 {
            return Err("user namespace helper closed unexpectedly".to_string());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("cannot read user namespace helper: {error}"));
    }
}

fn wait_child(pid: libc::pid_t) {
    loop {
        let rc = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        if rc == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

/// Build a user-namespace ID map that swaps `a` and `b` and leaves all other
/// IDs (up to a generous range) unchanged. The kernel interprets a uid_map line
/// as `id_in_userns id_outside_userns count`; for an ID-mapped mount the
/// "inside" ID is the ID shown in the mount and the "outside" ID is on disk.
fn swapped_id_map(a: u32, b: u32) -> String {
    let limit: u64 = (1u64 << 20)
        .max(a as u64 + 65_536)
        .max(b as u64 + 65_536)
        .min(4_294_967_295);
    let mut entries: Vec<(u64, u64, u64)> = Vec::new();
    if a == b {
        entries.push((0, 0, limit));
    } else {
        let mut swaps = vec![(a as u64, b as u64), (b as u64, a as u64)];
        swaps.sort_by_key(|item| item.0);
        let mut cursor = 0u64;
        for (inside, outside) in swaps {
            if inside > cursor {
                entries.push((cursor, cursor, inside - cursor));
            }
            entries.push((inside, outside, 1));
            cursor = inside + 1;
        }
        if cursor < limit {
            entries.push((cursor, cursor, limit - cursor));
        }
    }
    let mut out = String::new();
    for (inside, outside, count) in entries {
        out.push_str(&format!("{inside} {outside} {count}\n"));
    }
    out
}

fn create_idmap_userns(uid_map: &str, gid_map: &str) -> Result<OwnedFd, String> {
    let mut ready = [-1 as libc::c_int; 2];
    let mut ack = [-1 as libc::c_int; 2];
    if unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(os_error("pipe2(ready)"));
    }
    if unsafe { libc::pipe2(ack.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        let error = os_error("pipe2(ack)");
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        return Err(error);
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let error = os_error("fork");
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
            libc::close(ack[0]);
            libc::close(ack[1]);
        }
        return Err(error);
    }
    if pid == 0 {
        unsafe {
            libc::close(ready[0]);
            libc::close(ack[1]);
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                let b = b'E';
                let _ = libc::write(ready[1], &b as *const u8 as *const libc::c_void, 1);
                libc::_exit(1);
            }
            let b = b'R';
            if libc::write(ready[1], &b as *const u8 as *const libc::c_void, 1) != 1 {
                libc::_exit(1);
            }
            let mut byte = 0u8;
            let _ = libc::read(
                ack[0],
                &mut byte as *mut u8 as *mut libc::c_void,
                1,
            );
            libc::_exit(0);
        }
    }

    unsafe {
        libc::close(ready[1]);
        libc::close(ack[0]);
    }
    let result = (|| -> Result<OwnedFd, String> {
        let marker = read_byte(ready[0])?;
        if marker != b'R' {
            return Err("user namespace helper failed to unshare".to_string());
        }
        let proc_base = format!("/proc/{pid}");
        let _ = write_proc(&format!("{proc_base}/setgroups"), "deny");
        write_proc(&format!("{proc_base}/uid_map"), uid_map)?;
        write_proc(&format!("{proc_base}/gid_map"), gid_map)?;
        let ns_path = CString::new(format!("{proc_base}/ns/user"))
            .map_err(|_| "invalid proc path".to_string())?;
        let fd = unsafe { libc::open(ns_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(os_error("open user namespace fd"));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    })();

    if result.is_ok() {
        let b = b'x';
        unsafe {
            let _ = libc::write(ack[1], &b as *const u8 as *const libc::c_void, 1);
        }
    }
    unsafe {
        libc::close(ready[0]);
        libc::close(ack[1]);
    }
    wait_child(pid);
    result
}

struct Target {
    home: PathBuf,
    relative: PathBuf,
}

enum PreflightError {
    /// The caller supplied an invalid/forbidden path; do not launch.
    Invalid(String),
    /// The mapping is unavailable on this system; keep the old behavior.
    Unavailable(String),
}

fn expected_home(caller: &Caller) -> Result<PathBuf, PreflightError> {
    let home = fs::canonicalize(&caller.home).map_err(|error| {
        PreflightError::Unavailable(format!(
            "cannot resolve home {}: {error}",
            caller.home
        ))
    })?;
    let metadata = fs::metadata(&home).map_err(|error| {
        PreflightError::Invalid(format!("cannot stat home {}: {error}", home.display()))
    })?;
    if !metadata.is_dir() || home == Path::new("/") {
        return Err(PreflightError::Invalid(
            "invalid home directory".to_string(),
        ));
    }
    Ok(home)
}

fn validate_target(caller: &Caller, requested_cwd: &Path) -> Result<Target, PreflightError> {
    if !requested_cwd.is_absolute() {
        return Err(PreflightError::Invalid(
            "--cwd must be absolute".to_string(),
        ));
    }
    let home = expected_home(caller)?;
    let canonical_cwd = fs::canonicalize(requested_cwd).map_err(|error| {
        PreflightError::Invalid(format!(
            "cannot resolve --cwd {}: {error}",
            requested_cwd.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical_cwd).map_err(|error| {
        PreflightError::Invalid(format!(
            "cannot stat --cwd {}: {error}",
            canonical_cwd.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(PreflightError::Invalid(
            "--cwd is not a directory".to_string(),
        ));
    }
    let relative = canonical_cwd.strip_prefix(&home).map_err(|_| {
        PreflightError::Invalid("--cwd is not under the launcher home".to_string())
    })?;
    if relative.as_os_str().is_empty() {
        return Err(PreflightError::Invalid(
            "refusing to map the home directory itself".to_string(),
        ));
    }
    Ok(Target {
        home,
        relative: relative.to_path_buf(),
    })
}

fn open_target_fd(target: &Target) -> Result<OwnedFd, String> {
    let home_fd = open_dir_nofollow(&target.home)?;
    walk_below(home_fd.as_raw_fd(), &target.relative)
}

fn setup_private_mount_namespace() -> Result<(), String> {
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(os_error("unshare(CLONE_NEWNS)"));
    }
    let slash = CString::new("/").expect("slash");
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            slash.as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(os_error("make mount namespace private"));
    }
    Ok(())
}

fn create_idmapped_tree(caller: &Caller, project_fd: RawFd) -> Result<OwnedFd, String> {
    let uid_map = swapped_id_map(caller.uid, caller.llm_uid);
    let gid_map = swapped_id_map(caller.gid, caller.llm_gid);
    let userns_fd = create_idmap_userns(&uid_map, &gid_map)?;
    let empty = CString::new("").expect("empty string");
    let flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | AT_EMPTY_PATH;
    let tree_ret = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            project_fd as libc::c_int,
            empty.as_ptr(),
            flags,
        )
    };
    if tree_ret < 0 {
        return Err(os_error("open_tree"));
    }
    let tree_fd = unsafe { OwnedFd::from_raw_fd(tree_ret as RawFd) };
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP,
        attr_clr: 0,
        propagation: 0,
        userns_fd: userns_fd.as_raw_fd() as u64,
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree_fd.as_raw_fd() as libc::c_int,
            empty.as_ptr(),
            AT_EMPTY_PATH,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if rc < 0 {
        return Err(os_error("mount_setattr(IDMAP)"));
    }
    Ok(tree_fd)
}

fn attach_mount(target: &Target, tree_fd: OwnedFd) -> Result<(), String> {
    let source = CString::new("tmpfs").expect("tmpfs");
    let fstype = CString::new("tmpfs").expect("tmpfs");
    let options = CString::new("mode=0755,size=1m").expect("tmpfs options");
    let home_c = c_path(&target.home)?;
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            home_c.as_ptr(),
            fstype.as_ptr(),
            flags,
            options.as_ptr() as *const libc::c_void,
        )
    };
    if rc != 0 {
        return Err(os_error("mount tmpfs over home"));
    }

    let mut mountpoint = target.home.clone();
    for component in target.relative.components() {
        let Component::Normal(name) = component else {
            return Err("invalid component in relative path".to_string());
        };
        mountpoint.push(name);
        match fs::create_dir(&mountpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!(
                    "cannot create mount path {}: {error}",
                    mountpoint.display()
                ));
            }
        }
        fs::set_permissions(&mountpoint, fs::Permissions::from_mode(0o755))
            .map_err(|error| {
                format!("cannot chmod mount path {}: {error}", mountpoint.display())
            })?;
    }

    let empty = CString::new("").expect("empty string");
    let target_c = c_path(&mountpoint)?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree_fd.as_raw_fd() as libc::c_int,
            empty.as_ptr(),
            libc::AT_FDCWD as libc::c_int,
            target_c.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH,
        )
    };
    if rc < 0 {
        return Err(os_error("move_mount"));
    }
    drop(tree_fd);
    Ok(())
}

/// Set up the ID-mapped view. `Ok(false)` means the setup was unavailable and
/// the caller should continue with the normal (unmapped) llm launch.
fn mount_session_view(caller: &Caller, requested_cwd: &Path) -> Result<bool, String> {
    let target = match validate_target(caller, requested_cwd) {
        Ok(target) => target,
        Err(PreflightError::Invalid(message)) => return Err(message),
        Err(PreflightError::Unavailable(message)) => {
            eprintln!(
                "opencode: per-session directory mapping unavailable: {message}; continuing without it"
            );
            return Ok(false);
        }
    };
    if let Err(error) = setup_private_mount_namespace() {
        eprintln!(
            "opencode: per-session directory mapping unavailable: {error}; continuing without it"
        );
        return Ok(false);
    }
    // Open the target directory after entering the private mount namespace:
    // an fd opened before unshare() refers to the old namespace's mount and
    // open_tree() rejects it with EINVAL.
    let project_fd = match open_target_fd(&target) {
        Ok(fd) => fd,
        Err(error) => {
            eprintln!(
                "opencode: per-session directory mapping unavailable: {error}; continuing without it"
            );
            return Ok(false);
        }
    };
    let tree_fd = match create_idmapped_tree(caller, project_fd.as_raw_fd()) {
        Ok(tree_fd) => tree_fd,
        Err(error) => {
            eprintln!(
                "opencode: per-session directory mapping unavailable: {error}; continuing without it"
            );
            return Ok(false);
        }
    };
    drop(project_fd);
    attach_mount(&target, tree_fd)?;
    Ok(true)
}

fn drop_to_llm(caller: &Caller) -> Result<(), String> {
    let llm_user = CString::new(caller.llm_name.clone())
        .map_err(|_| "invalid llm username".to_string())?;
    let rc = unsafe { libc::initgroups(llm_user.as_ptr(), caller.llm_gid) };
    if rc != 0 {
        return Err(os_error("initgroups(llm)"));
    }
    let rc = unsafe {
        libc::setresgid(caller.llm_gid, caller.llm_gid, caller.llm_gid)
    };
    if rc != 0 {
        return Err(os_error("setresgid(llm)"));
    }
    let rc = unsafe {
        libc::setresuid(caller.llm_uid, caller.llm_uid, caller.llm_uid)
    };
    if rc != 0 {
        return Err(os_error("setresuid(llm)"));
    }
    let mut ruid = 0;
    let mut euid = 0;
    let mut suid = 0;
    let mut rgid = 0;
    let mut egid = 0;
    let mut sgid = 0;
    unsafe {
        libc::getresuid(&mut ruid, &mut euid, &mut suid);
        libc::getresgid(&mut rgid, &mut egid, &mut sgid);
    }
    if ruid != caller.llm_uid
        || euid != caller.llm_uid
        || suid != caller.llm_uid
        || rgid != caller.llm_gid
        || egid != caller.llm_gid
        || sgid != caller.llm_gid
    {
        return Err("privilege drop did not stick".to_string());
    }
    Ok(())
}

fn close_inherited_fds() {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            0u32,
        )
    };
    if rc != 0 {
        for fd in 3..4096 {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

fn build_env(caller: &Caller) -> Vec<(OsString, OsString)> {
    let mut envs: Vec<(OsString, OsString)> = Vec::new();
    for (key, value) in env::vars_os() {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        let keep = matches!(
            key_str,
            "TERM"
                | "COLORTERM"
                | "LANG"
                | "DISPLAY"
                | "XAUTHORITY"
                | "WAYLAND_DISPLAY"
                | "XDG_CURRENT_DESKTOP"
                | "XDG_SESSION_TYPE"
                | "SSH_AUTH_SOCK"
                | "SSH_CONNECTION"
                | "SSH_TTY"
        ) || key_str.starts_with("LC_");
        if keep {
            envs.push((key, value));
        }
    }
    envs.push(("HOME".into(), caller.llm_home.clone().into()));
    envs.push(("USER".into(), caller.llm_name.clone().into()));
    envs.push(("LOGNAME".into(), caller.llm_name.clone().into()));
    envs.push(("SHELL".into(), caller.llm_shell.clone().into()));
    envs.push(("MAIL".into(), format!("/var/mail/{}", caller.llm_name).into()));
    envs.push((
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/bin".into(),
    ));
    envs.push(("SUDO_USER".into(), caller.name.clone().into()));
    envs.push(("SUDO_UID".into(), caller.uid.to_string().into()));
    envs.push(("SUDO_GID".into(), caller.gid.to_string().into()));
    envs.push(("SUDO_HOME".into(), caller.home.clone().into()));
    envs
}

fn main() {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let caller = validate_caller().unwrap_or_else(|error| die(&error));
    let parsed = parse_args(&args).unwrap_or_else(|error| die(&error));

    if let Err(error) = mount_session_view(&caller, &parsed.cwd) {
        die(&format!("cannot set up per-session mount: {error}"));
    }

    let envs = build_env(&caller);
    drop_to_llm(&caller).unwrap_or_else(|error| die(&error));
    close_inherited_fds();

    let mut command = Command::new(RUN_OPENCODE);
    command.args(&args).env_clear().envs(envs);
    let error = command.exec();
    die(&format!("cannot exec {RUN_OPENCODE}: {error}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapped_map_swaps_only_requested_ids() {
        let map = swapped_id_map(1000, 1001);
        let lines: Vec<(u64, u64, u64)> = map
            .lines()
            .map(|line| {
                let mut parts = line.split_whitespace().map(|p| p.parse::<u64>().unwrap());
                (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap())
            })
            .collect();
        assert_eq!(lines[0], (0, 0, 1000));
        assert_eq!(lines[1], (1000, 1001, 1));
        assert_eq!(lines[2], (1001, 1000, 1));
        assert_eq!(lines[3].0, 1002);
        assert_eq!(lines[3].1, 1002);
        // The map is a bijection over its range.
        let total: u64 = lines.iter().map(|(_, _, count)| *count).sum();
        let limit = lines.last().unwrap().0 + lines.last().unwrap().2;
        assert_eq!(total, limit);
    }

    #[test]
    fn validate_target_rejects_home_and_outside_paths() {
        let base = std::env::temp_dir().join(format!(
            "opencode-session-run-test-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let project = home.join("project");
        let outside = base.join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let caller = Caller {
            name: "tester".to_string(),
            uid: 1234,
            gid: 1234,
            home: home.to_string_lossy().into_owned(),
            llm_name: "llm".to_string(),
            llm_uid: 1235,
            llm_gid: 1235,
            llm_home: "/home/llm".to_string(),
            llm_shell: "/bin/sh".to_string(),
        };
        assert!(matches!(
            validate_target(&caller, &home),
            Err(PreflightError::Invalid(_))
        ));
        assert!(matches!(
            validate_target(&caller, &outside),
            Err(PreflightError::Invalid(_))
        ));
        let target = validate_target(&caller, &project).ok().unwrap();
        assert_eq!(target.relative, PathBuf::from("project"));
        drop(target);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_rejects_trailing_unknown_option() {
        let args = vec![
            "--launcher-file".into(),
            "/tmp/l.json".into(),
            "--real".into(),
            "/usr/bin/opencode".into(),
            "--cwd".into(),
            "/home/mwa/project".into(),
            "--bogus".into(),
        ];
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn parse_accepts_normal_launcher_arguments() {
        let args = vec![
            "--launcher-file".into(),
            "/tmp/l.json".into(),
            "--real".into(),
            "/usr/bin/opencode".into(),
            "--cwd".into(),
            "/home/mwa/project".into(),
            "--lib".into(),
            "/usr/local/lib/opencode".into(),
            "--".into(),
            "run".into(),
        ];
        let parsed = parse_args(&args).unwrap();
        assert_eq!(parsed.cwd, PathBuf::from("/home/mwa/project"));
    }
}
