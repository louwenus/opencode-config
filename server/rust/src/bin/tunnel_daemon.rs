//! Shared per-user OpenCode SSH tunnel daemon.
//!
//! The OpenCode plugin is now only a thin client: it writes a PID registration
//! file and starts this daemon if needed. One daemon supervises the llama.cpp
//! and SearXNG SSH forwards for all OpenCode servers of the same user, and
//! exits (killing its ssh children) once no registered OpenCode process is
//! alive anymore.
use serde_json::Value;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Clone)]
struct Config {
    enabled: bool,
    host: String,
    user: Option<String>,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
    search_local_port: u16,
    search_remote_port: u16,
    interval_ms: u64,
    connect_timeout_sec: u64,
    server_alive_interval_sec: u64,
    server_alive_count_max: u64,
    startup_timeout_ms: u64,
    required_fingerprint: Option<String>,
    log_file: PathBuf,
}

fn state_dir() -> PathBuf {
    if let Some(path) = env::var_os("OPENCODE_TUNNEL_STATE_DIR") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    home.join(".local").join("state").join("opencode")
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "deserts.mwaaa.fr".to_string(),
            user: None,
            local_port: 8080,
            remote_host: "127.0.0.1".to_string(),
            remote_port: 8080,
            search_local_port: 8888,
            search_remote_port: 8888,
            interval_ms: 10_000,
            connect_timeout_sec: 10,
            server_alive_interval_sec: 5,
            server_alive_count_max: 2,
            startup_timeout_ms: 10_000,
            required_fingerprint: Some(
                "SHA256:9aUpCfcpbQap4JnigGEgw6WjwmY8c5CUKoRRdlz4CAg".to_string(),
            ),
            log_file: state_dir().join("llm-tunnel.log"),
        }
    }
}

fn json_u16(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|n| u16::try_from(n).ok())
}

fn json_u64(value: &Value) -> Option<u64> {
    value.as_u64()
}

fn parse_u16_env(name: &str, target: &mut u16) {
    if let Ok(raw) = env::var(name) {
        if let Ok(value) = raw.parse::<u16>() {
            *target = value;
        } else {
            *target = 0;
        }
    }
}

fn parse_u64_env(name: &str, target: &mut u64) {
    if let Ok(raw) = env::var(name) {
        if let Ok(value) = raw.parse::<u64>() {
            *target = value;
        } else {
            *target = 0;
        }
    }
}

fn load_config() -> Config {
    let mut cfg = Config::default();
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let file = home.join(".config").join("opencode").join("llm-tunnel.json");
    if let Ok(text) = fs::read_to_string(&file) {
        match serde_json::from_str::<Value>(&text) {
            Ok(raw) => {
                if let Some(value) = raw.get("enabled").and_then(Value::as_bool) {
                    cfg.enabled = value;
                }
                if let Some(value) = raw.get("host").and_then(Value::as_str) {
                    cfg.host = value.to_string();
                }
                if let Some(value) = raw.get("user").and_then(Value::as_str) {
                    cfg.user = Some(value.to_string());
                }
                if let Some(value) = raw.get("localPort").and_then(json_u16) {
                    cfg.local_port = value;
                }
                if let Some(value) = raw.get("remoteHost").and_then(Value::as_str) {
                    cfg.remote_host = value.to_string();
                }
                if let Some(value) = raw.get("remotePort").and_then(json_u16) {
                    cfg.remote_port = value;
                }
                if let Some(value) = raw.get("searchLocalPort").and_then(json_u16) {
                    cfg.search_local_port = value;
                }
                if let Some(value) = raw.get("searchRemotePort").and_then(json_u16) {
                    cfg.search_remote_port = value;
                }
                if let Some(value) = raw.get("intervalMs").and_then(json_u64) {
                    cfg.interval_ms = value;
                }
                if let Some(value) = raw.get("connectTimeoutSec").and_then(json_u64) {
                    cfg.connect_timeout_sec = value;
                }
                if let Some(value) = raw.get("serverAliveIntervalSec").and_then(json_u64) {
                    cfg.server_alive_interval_sec = value;
                }
                if let Some(value) = raw.get("serverAliveCountMax").and_then(json_u64) {
                    cfg.server_alive_count_max = value;
                }
                if let Some(value) = raw.get("startupTimeoutMs").and_then(json_u64) {
                    cfg.startup_timeout_ms = value;
                }
                if let Some(value) = raw.get("requiredAgentKeyFingerprint") {
                    cfg.required_fingerprint = value.as_str().map(|s| s.to_string());
                }
                if let Some(value) = raw.get("logFile").and_then(Value::as_str) {
                    cfg.log_file = PathBuf::from(value);
                }
            }
            Err(error) => {
                cfg.enabled = false;
                log(&cfg, &format!("config error in {}: {error}", file.display()));
                return cfg;
            }
        }
    }

    if let Ok(value) = env::var("LLM_TUNNEL_DISABLED") {
        if value == "1" || value == "true" {
            cfg.enabled = false;
        }
    }
    if let Ok(value) = env::var("LLM_TUNNEL_HOST") {
        cfg.host = value;
    }
    if let Ok(value) = env::var("LLM_TUNNEL_USER") {
        if !value.is_empty() {
            cfg.user = Some(value);
        }
    }
    parse_u16_env("LLM_TUNNEL_LOCAL_PORT", &mut cfg.local_port);
    if let Ok(value) = env::var("LLM_TUNNEL_REMOTE_HOST") {
        cfg.remote_host = value;
    }
    parse_u16_env("LLM_TUNNEL_REMOTE_PORT", &mut cfg.remote_port);
    parse_u16_env("LLM_TUNNEL_SEARCH_LOCAL_PORT", &mut cfg.search_local_port);
    parse_u16_env("LLM_TUNNEL_SEARCH_REMOTE_PORT", &mut cfg.search_remote_port);
    parse_u64_env("LLM_TUNNEL_INTERVAL_MS", &mut cfg.interval_ms);
    parse_u64_env("LLM_TUNNEL_CONNECT_TIMEOUT_SEC", &mut cfg.connect_timeout_sec);
    parse_u64_env(
        "LLM_TUNNEL_SERVER_ALIVE_INTERVAL_SEC",
        &mut cfg.server_alive_interval_sec,
    );
    parse_u64_env(
        "LLM_TUNNEL_SERVER_ALIVE_COUNT_MAX",
        &mut cfg.server_alive_count_max,
    );
    parse_u64_env("LLM_TUNNEL_STARTUP_TIMEOUT_MS", &mut cfg.startup_timeout_ms);
    if let Ok(value) = env::var("LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT") {
        cfg.required_fingerprint = if value.is_empty() { None } else { Some(value) };
    }
    if let Ok(value) = env::var("LLM_TUNNEL_LOG") {
        cfg.log_file = PathBuf::from(value);
    }
    cfg
}

fn log(cfg: &Config, message: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("{stamp} [llm-tunnel] {message}\n");
    if let Some(parent) = cfg.log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&cfg.log_file)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn system_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        return String::from_utf8_lossy(&buf[..end]).into_owned();
    }
    fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default()
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | ':' | '-'))
}

fn probe_port(port: u16, path: &str) -> bool {
    if port == 0 {
        return false;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_secs(4);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    matches!(stream.read(&mut byte), Ok(n) if n > 0)
}

fn agent_has_key(fingerprint: &str) -> Option<bool> {
    let mut child = Command::new("ssh-add")
        .arg("-l")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut pipe) = stdout.take() {
        let _ = pipe.read_to_string(&mut out);
    }
    if let Some(mut pipe) = stderr.take() {
        let _ = pipe.read_to_string(&mut err);
    }
    let text = format!("{out}\n{err}");
    if status.code() == Some(0) {
        return Some(text.contains(fingerprint));
    }
    let lower = text.to_lowercase();
    if status.code() == Some(1)
        && (lower.contains("no identities") || lower.contains("the agent has no identities"))
    {
        return Some(false);
    }
    None
}

fn lock_daemon(state: &Path) -> Option<OwnedFd> {
    let _ = fs::create_dir_all(state);
    let path = state.join("llm-tunnel-daemon.lock");
    for attempt in 0..10 {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        let fd = file.into_raw_fd();
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Some(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        unsafe {
            libc::close(fd);
        }
        if attempt < 9 {
            thread::sleep(Duration::from_millis(100));
        }
    }
    None
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn live_clients(dir: &Path, cfg: &Config) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut live = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let pid = fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        match pid {
            Some(pid) if pid_alive(pid) => live += 1,
            _ => {
                let _ = fs::remove_file(&path);
                log(cfg, &format!("removed stale client {}", path.display()));
            }
        }
    }
    live
}

struct Forward {
    name: &'static str,
    local_port: u16,
    remote_port: u16,
    probe_path: &'static str,
    child: Option<Child>,
    attempts: u32,
    failures: u32,
    started_at: Option<Instant>,
    startup_healthy: bool,
    external_healthy_logged: bool,
    next_attempt: Instant,
    next_check: Instant,
}

impl Forward {
    fn new(
        name: &'static str,
        local_port: u16,
        remote_port: u16,
        probe_path: &'static str,
    ) -> Self {
        let now = Instant::now();
        Self {
            name,
            local_port,
            remote_port,
            probe_path,
            child: None,
            attempts: 0,
            failures: 0,
            started_at: None,
            startup_healthy: false,
            external_healthy_logged: false,
            next_attempt: now,
            next_check: now,
        }
    }

    fn ssh_args(&self, cfg: &Config) -> Vec<String> {
        let mut args = vec![
            "-N".to_string(),
            "-T".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ControlMaster=no".to_string(),
            "-o".to_string(),
            "ControlPath=none".to_string(),
            "-o".to_string(),
            "ExitOnForwardFailure=yes".to_string(),
            "-o".to_string(),
            format!("ServerAliveInterval={}", cfg.server_alive_interval_sec),
            "-o".to_string(),
            format!("ServerAliveCountMax={}", cfg.server_alive_count_max),
            "-o".to_string(),
            "TCPKeepAlive=yes".to_string(),
            "-o".to_string(),
            format!("ConnectTimeout={}", cfg.connect_timeout_sec),
            "-L".to_string(),
            format!(
                "127.0.0.1:{}:{}:{}",
                self.local_port, cfg.remote_host, self.remote_port
            ),
        ];
        if let Some(user) = &cfg.user {
            args.push("-l".to_string());
            args.push(user.clone());
        }
        args.push(cfg.host.clone());
        args
    }

    fn schedule_backoff(&mut self, cfg: &Config, uptime: Option<Duration>) {
        self.child = None;
        self.started_at = None;
        self.startup_healthy = false;
        self.failures = 0;
        if let Some(uptime) = uptime {
            if uptime > Duration::from_secs(60) {
                self.attempts = 0;
            }
        }
        self.attempts = (self.attempts + 1).min(5);
        let base = (1000u64.saturating_mul(1u64 << (self.attempts - 1))).min(30_000);
        let jitter = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| (d.subsec_nanos() as u64) % 1000)
            .unwrap_or(0);
        let delay_ms = (base + jitter).min(31_000);
        self.next_attempt = Instant::now() + Duration::from_millis(delay_ms);
        self.next_check = self.next_attempt;
        log(
            cfg,
            &format!(
                "{}: ssh exited; retrying in {:.1}s",
                self.name,
                delay_ms as f64 / 1000.0
            ),
        );
    }

    fn kill_and_retry(&mut self, cfg: &Config, log_message: Option<&str>) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let uptime = self
            .started_at
            .map(|started| Instant::now().saturating_duration_since(started));
        if let Some(message) = log_message {
            log(cfg, message);
        }
        self.schedule_backoff(cfg, uptime);
    }

    fn check(&mut self, cfg: &Config) {
        let now = Instant::now();
        let interval = Duration::from_millis(cfg.interval_ms.max(5000));
        self.next_check = now + interval;

        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_status)) => {
                    let uptime = self
                        .started_at
                        .map(|started| now.saturating_duration_since(started));
                    self.schedule_backoff(cfg, uptime);
                    return;
                }
                Ok(None) => {}
                Err(_) => {
                    self.kill_and_retry(cfg, Some(&format!("{}: wait failed; recycling ssh", self.name)));
                    return;
                }
            }
            if probe_port(self.local_port, self.probe_path) {
                self.failures = 0;
                if !self.startup_healthy {
                    self.startup_healthy = true;
                    self.attempts = 0;
                    self.failures = 0;
                    log(cfg, &format!("{}: tunnel healthy", self.name));
                }
                return;
            }
            if !self.startup_healthy {
                let elapsed = self
                    .started_at
                    .map(|started| now.saturating_duration_since(started))
                    .unwrap_or_default();
                if elapsed >= Duration::from_millis(cfg.startup_timeout_ms) {
                    self.kill_and_retry(
                        cfg,
                        Some(&format!(
                            "{}: ssh startup exceeded {}ms; killing hung session",
                            self.name, cfg.startup_timeout_ms
                        )),
                    );
                }
                return;
            }
            self.failures += 1;
            log(
                cfg,
                &format!(
                    "{}: health check failed ({}/2)",
                    self.name, self.failures
                ),
            );
            if self.failures >= 2 {
                self.failures = 0;
                self.kill_and_retry(
                    cfg,
                    Some(&format!("{}: tunnel hung; recycling ssh", self.name)),
                );
            }
            return;
        }

        if now < self.next_attempt {
            self.next_check = self.next_attempt;
            return;
        }
        if probe_port(self.local_port, self.probe_path) {
            self.failures = 0;
            self.attempts = 0;
            if !self.external_healthy_logged {
                log(
                    cfg,
                    &format!(
                        "{}: 127.0.0.1:{} already healthy; not starting ssh",
                        self.name, self.local_port
                    ),
                );
                self.external_healthy_logged = true;
            }
            return;
        }
        self.external_healthy_logged = false;
        if let Some(fingerprint) = &cfg.required_fingerprint {
            match agent_has_key(fingerprint) {
                Some(true) => {}
                Some(false) => {
                    log(
                        cfg,
                        &format!(
                            "{}: waiting for ssh-agent key {}; not attempting auth",
                            self.name, fingerprint
                        ),
                    );
                    self.next_attempt =
                        now + Duration::from_millis(cfg.interval_ms.max(5000));
                    self.next_check = self.next_attempt;
                    return;
                }
                None => {
                    log(
                        cfg,
                        &format!(
                            "{}: ssh-agent state unknown for {}; will retry",
                            self.name, fingerprint
                        ),
                    );
                    self.next_attempt =
                        now + Duration::from_millis(cfg.interval_ms.max(5000));
                    self.next_check = self.next_attempt;
                    return;
                }
            }
        }

        log(
            cfg,
            &format!(
                "{}: connecting {} 127.0.0.1:{} -> {}:{}",
                self.name,
                cfg.host,
                self.local_port,
                cfg.remote_host,
                self.remote_port
            ),
        );
        let args = self.ssh_args(cfg);
        let mut command = Command::new("ssh");
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        match command.spawn() {
            Ok(mut child) => {
                if let Some(stderr) = child.stderr.take() {
                    let cfg_clone = cfg.clone();
                    let name = self.name;
                    thread::spawn(move || {
                        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
                            let preview: String = collapsed.chars().take(400).collect();
                            log(&cfg_clone, &format!("{name} ssh: {preview}"));
                        }
                    });
                }
                self.child = Some(child);
                self.started_at = Some(now);
                self.startup_healthy = false;
                self.failures = 0;
                // Probe shortly after spawn so healthy tunnels are noticed
                // quickly, then continue with the regular interval.
                self.next_check = now + Duration::from_millis(1500);
            }
            Err(error) => {
                log(cfg, &format!("{}: ssh spawn failed: {error}", self.name));
                self.next_attempt = now + Duration::from_millis(cfg.interval_ms.max(5000));
                self.next_check = self.next_attempt;
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn main() {
    let cfg = load_config();
    if !cfg.enabled {
        log(&cfg, "disabled");
        return;
    }
    let target = cfg.host.trim().to_lowercase();
    let host = system_hostname().trim().trim_end_matches('.').to_lowercase();
    if !target.is_empty() && !host.is_empty() && target == host {
        log(&cfg, &format!("running on {}; no tunnel needed", cfg.host));
        return;
    }
    if !valid_token(&cfg.host) || cfg.user.as_deref().is_some_and(|u| !valid_token(u)) {
        log(
            &cfg,
            &format!(
                "refusing unsafe host/user value: {}",
                serde_json::json!({"host": cfg.host, "user": cfg.user})
            ),
        );
        return;
    }
    if cfg.local_port == 0
        || cfg.search_local_port == 0
        || cfg.remote_port == 0
        || cfg.search_remote_port == 0
    {
        log(
            &cfg,
            &format!(
                "invalid port configuration localPort={} searchLocalPort={}",
                cfg.local_port, cfg.search_local_port
            ),
        );
        return;
    }

    let state = state_dir();
    let Some(_lock) = lock_daemon(&state) else {
        // Another daemon already supervises this user's tunnels.
        return;
    };
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handle_signal as *const () as libc::sighandler_t);
    }
    let clients = state.join("llm-tunnel-clients");
    log(&cfg, "daemon starting");

    let mut forwards = vec![
        Forward::new("llm", cfg.local_port, cfg.remote_port, "/health"),
        Forward::new(
            "search",
            cfg.search_local_port,
            cfg.search_remote_port,
            "/",
        ),
    ];
    let mut initial_checks = 0u32;
    let mut seen_client = false;
    loop {
        if STOP.load(Ordering::SeqCst) {
            log(&cfg, "received stop signal; exiting");
            break;
        }
        if live_clients(&clients, &cfg) == 0 {
            // Allow a newly spawned daemon a short moment in case its plugin
            // is still registering (normally the file exists first).
            if !seen_client && initial_checks < 5 {
                initial_checks += 1;
                thread::sleep(Duration::from_millis(200));
                continue;
            }
            log(&cfg, "no active OpenCode clients; exiting");
            break;
        }
        seen_client = true;
        let now = Instant::now();
        for forward in &mut forwards {
            if now >= forward.next_check {
                forward.check(&cfg);
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    for forward in &mut forwards {
        forward.stop();
    }
    log(&cfg, "stopped");
}
