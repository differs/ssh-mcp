use serde_json::{json, Value};
use ssh2::Session;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "ssh-mcp";
const SERVER_VERSION: &str = "0.3.1";
const READ_LIMIT: usize = 1_000_000;
const OUT_LIMIT: usize = 200_000;

#[derive(Clone)]
struct HostConfig {
    name: String,
    host: String,
    user: String,
    key: PathBuf,
    port: u16,
}

#[derive(Clone)]
struct Config {
    hosts: Vec<HostConfig>,
    connect_timeout: u64,
    default_timeout: u64,
    agent: bool,
    agent_sock: Option<String>,
}

fn agent_alive(sock: &str) -> bool {
    #[cfg(unix)]
    {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let Ok(mut s) = UnixStream::connect(sock) else { return false };
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
        let req = [0u8, 0, 0, 5, 11, 0, 0, 0, 0];
        if s.write_all(&req).is_err() {
            return false;
        }
        let mut buf = [0u8; 8];
        s.read_exact(&mut buf).is_ok()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn expand_tilde(p: &str) -> PathBuf {    let home = env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    if p == "~" {
        return PathBuf::from(home);
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

fn parse_hosts(raw: &str) -> Result<Vec<HostConfig>, String> {
    let mut hosts = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (name, spec) = entry
            .split_once('=')
            .ok_or_else(|| format!("invalid host entry (expected name=host:user:key[:port]): {entry}"))?;
        let parts: Vec<&str> = spec.split(':').collect();
        if parts.len() < 3 || parts.len() > 4 {
            return Err(format!("invalid host spec for '{name}' (expected host:user:key[:port]): {spec}"));
        }
        let port = if parts.len() == 4 {
            parts[3]
                .parse::<u16>()
                .map_err(|e| format!("invalid port in '{name}': {e}"))?
        } else {
            22
        };
        hosts.push(HostConfig {
            name: name.to_string(),
            host: parts[0].to_string(),
            user: parts[1].to_string(),
            key: expand_tilde(parts[2]),
            port,
        });
    }
    if hosts.is_empty() {
        return Err("no hosts parsed from SSH_MCP_HOSTS".to_string());
    }
    Ok(hosts)
}

impl Config {
    fn from_env() -> Result<Config, String> {
        let hosts = match env::var("SSH_MCP_HOSTS") {
            Ok(raw) => parse_hosts(&raw)?,
            Err(_) => {
                let host = env::var("SSH_MCP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
                let user = env::var("SSH_MCP_USER").unwrap_or_else(|_| "root".to_string());
                let key = expand_tilde(&env::var("SSH_MCP_KEY").unwrap_or_else(|_| "~/.ssh/id_rsa".to_string()));
                let port = env::var("SSH_MCP_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(22);
                vec![HostConfig { name: "default".to_string(), host, user, key, port }]
            }
        };
        let connect_timeout = env::var("SSH_MCP_CONNECT_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(15);
        let default_timeout = env::var("SSH_MCP_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        let agent = match env::var("SSH_MCP_AGENT") {
            Ok(v) => v != "0",
            Err(_) => env::var("SSH_AUTH_SOCK").is_ok() || env::var("SSH_MCP_AGENT_SOCK").is_ok(),
        };
        let agent_sock = env::var("SSH_MCP_AGENT_SOCK").ok();
        Ok(Config { hosts, connect_timeout, default_timeout, agent, agent_sock })
    }
}

struct Forward {
    id: u64,
    label: String,
    stop: Arc<AtomicBool>,
}

struct ShellSession {
    #[allow(dead_code)]
    sess: Session,
    chan: Option<ssh2::Channel>,
    seq: u64,
}

struct SessionSlot {
    sess: Session,
    method: String,
}

struct Ctx {
    cfg: Config,
    sessions: Mutex<HashMap<String, Arc<Mutex<Option<SessionSlot>>>>>,
    forwards: Arc<Mutex<Vec<Forward>>>,
    shells: Mutex<HashMap<String, Arc<Mutex<Option<ShellSession>>>>>,
    next_id: AtomicU64,
}

fn resolve_host(cfg: &Config, name: Option<&str>) -> Result<HostConfig, String> {
    let names = || {
        let n: Vec<&str> = cfg.hosts.iter().map(|h| h.name.as_str()).collect();
        n.join(", ")
    };
    match name {
        None | Some("") => {
            if cfg.hosts.len() == 1 {
                Ok(cfg.hosts[0].clone())
            } else {
                Err(format!(
                    "multiple hosts configured; pass the 'host' argument (available: {})",
                    names()
                ))
            }
        }
        Some(n) => cfg
            .hosts
            .iter()
            .find(|h| h.name == n)
            .cloned()
            .ok_or_else(|| format!("unknown host '{n}' (available: {})", names())),
    }
}

fn agent_socket(cfg: &Config) -> Option<String> {
    cfg.agent_sock
        .clone()
        .or_else(|| env::var("SSH_AUTH_SOCK").ok())
}

fn authenticate(sess: &mut Session, hc: &HostConfig, cfg: &Config) -> Result<&'static str, String> {
    let agent_ok = cfg.agent
        && agent_socket(cfg)
            .map(|s| agent_alive(&s))
            .unwrap_or(false);
    if agent_ok {
        if sess.userauth_agent(&hc.user).is_ok() {
            return Ok("agent");
        }
    }
    if !hc.key.as_os_str().is_empty() && hc.key.exists() {
        sess.userauth_pubkey_file(&hc.user, None, &hc.key, None)
            .map_err(|e| format!("auth as {} with key {}: {e}", hc.user, hc.key.display()))?;
        if !sess.authenticated() {
            return Err("key authentication failed".to_string());
        }
        return Ok("keyfile");
    }
    if sess.authenticated() {
        return Ok("none");
    }
    Err("no usable authentication method (no agent, key file missing)".to_string())
}

fn connect(hc: &HostConfig, cfg: &Config) -> Result<(Session, &'static str), String> {
    let addr = format!("{}:{}", hc.host, hc.port);
    let tcp = TcpStream::connect(&addr).map_err(|e| format!("connect {addr}: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(cfg.connect_timeout)))
        .map_err(|e| format!("set read timeout: {e}"))?;
    tcp.set_write_timeout(Some(Duration::from_secs(cfg.connect_timeout)))
        .map_err(|e| format!("set write timeout: {e}"))?;
    let mut sess = Session::new().map_err(|e| format!("create session: {e}"))?;
    sess.set_tcp_stream(tcp);
    sess.handshake().map_err(|e| format!("handshake: {e}"))?;
    let method = authenticate(&mut sess, hc, cfg)?;
    Ok((sess, method))
}

fn is_fatal_err(e: &str) -> bool {
    let lower = e.to_lowercase();
    [
        "socket", "disconnect", "broken pipe", "connection reset", "channel open",
        "channel is closed", "session failure", "eof while", "timed out while",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn with_session<F, T>(ctx: &Ctx, host_name: &str, f: F) -> Result<T, String>
where
    F: FnOnce(&mut Session) -> Result<T, String>,
{
    let hc = resolve_host(&ctx.cfg, if host_name.is_empty() { None } else { Some(host_name) })?;
    let slot = {
        let mut map = ctx.sessions.lock().unwrap();
        map.entry(hc.name.clone())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    };
    let mut guard = slot.lock().unwrap();
    if guard.is_none() {
        let (sess, method) = connect(&hc, &ctx.cfg)?;
        *guard = Some(SessionSlot { sess, method: method.to_string() });
    }
    let slot_inner = guard.as_mut().unwrap();
    let res = f(&mut slot_inner.sess);
    if let Err(e) = &res {
        if is_fatal_err(e) {
            *guard = None;
        }
    }
    res
}

struct ExecResult {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

fn exec(sess: &mut Session, command: &str, timeout: u64) -> Result<ExecResult, String> {
    let mut channel = sess
        .channel_session()
        .map_err(|e| format!("open channel: {e}"))?;
    channel
        .exec(command)
        .map_err(|e| format!("exec `{command}`: {e}"))?;

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdout = channel.stream(0);
        let mut stderr = channel.stderr();
        let (t2, r2) = mpsc::channel();
        let h1 = std::thread::spawn({
            let t2 = t2.clone();
            move || {
                let mut s = String::new();
                let _ = stdout.read_to_string(&mut s);
                let _ = t2.send(("out", s));
            }
        });
        let h2 = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            let _ = t2.send(("err", s));
        });
        let _ = h1.join();
        let _ = h2.join();
        let mut out = String::new();
        let mut err = String::new();
        while let Ok((kind, s)) = r2.recv() {
            match kind {
                "out" => out = s,
                _ => err = s,
            }
        }
        let _ = channel.wait_close();
        let exit_code = channel.exit_status().unwrap_or(-1);
        let _ = tx.send(ExecResult { stdout: out, stderr: err, exit_code });
    });

    match rx.recv_timeout(Duration::from_secs(timeout.max(1))) {
        Ok(r) => Ok(r),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("command timed out after {timeout}s (still running on server): {command}"))
        }
        Err(_) => Err(format!("command channel closed unexpectedly: {command}")),
    }
}

fn cap(s: &mut String, limit: usize) {
    if s.len() > limit {
        let keep = s.split_off(s.len() - limit);
        *s = format!("... [output truncated] ...\n{keep}");
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn b64_encode(data: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    STANDARD.encode(data)
}

fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    STANDARD.decode(s).map_err(|e| format!("invalid base64: {e}"))
}

fn mtime_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------- port forward ----------

fn relay_conn(hc: HostConfig, cfg: Config, stream: TcpStream, remote_host: &str, remote_port: u16) {
    let _ = stream.set_nonblocking(true);
    let (sess, _method) = match connect(&hc, &cfg) {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut chan = match sess.channel_direct_tcpip(remote_host, remote_port, None) {
        Ok(c) => c,
        Err(_) => return,
    };
    let _ = sess.set_blocking(false);
    let mut tcp = stream;
    let mut buf = [0u8; 8192];
    let mut buf2 = [0u8; 8192];
    loop {
        match tcp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut off = 0;
                while off < n {
                    match chan.write(&buf[off..n]) {
                        Ok(w) => off += w,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
                if off < n {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        match chan.read(&mut buf2) {
            Ok(0) => break,
            Ok(n) => {
                let mut off = 0;
                while off < n {
                    match tcp.write(&buf2[off..n]) {
                        Ok(w) => off += w,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
                if off < n {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn start_forward(ctx: &Ctx, host_name: &str, local_port: u16, remote_host: &str, remote_port: u16) -> Result<u64, String> {
    let hc = resolve_host(&ctx.cfg, if host_name.is_empty() { None } else { Some(host_name) })?;
    let listener = TcpListener::bind(("127.0.0.1", local_port))
        .map_err(|e| format!("bind 127.0.0.1:{local_port}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set nonblocking: {e}"))?;
    let id = ctx.next_id.fetch_add(1, Ordering::SeqCst);
    let label = format!("{} [{local_port}:{remote_host}:{remote_port}]", hc.name);
    let stop = Arc::new(AtomicBool::new(false));
    ctx.forwards
        .lock()
        .unwrap()
        .push(Forward { id, label: label.clone(), stop: stop.clone() });
    let cfg = ctx.cfg.clone();
    let rh = remote_host.to_string();
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let cfg = cfg.clone();
                    let hc = hc.clone();
                    let rh = rh.clone();
                    std::thread::spawn(move || relay_conn(hc, cfg, stream, &rh, remote_port));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(id)
}

fn stop_forward(ctx: &Ctx, id: u64) -> Result<(), String> {
    let mut guards = ctx.forwards.lock().unwrap();
    let idx = guards.iter().position(|f| f.id == id).ok_or("forward id not found")?;
    guards[idx].stop.store(true, Ordering::SeqCst);
    guards.remove(idx);
    Ok(())
}

// ---------- persistent shell ----------

fn shell_start(ctx: &Ctx, host_name: &str) -> Result<String, String> {
    let hc = resolve_host(&ctx.cfg, if host_name.is_empty() { None } else { Some(host_name) })?;
    let slot = {
        let mut map = ctx.shells.lock().unwrap();
        map.entry(hc.name.clone())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    };
    let mut guard = slot.lock().unwrap();
    if let Some(ss) = guard.as_ref() {
        if ss.chan.is_some() {
            return Err(format!("a shell is already running on '{}'; close it first with ssh_shell close", hc.name));
        }
    }
    let (sess, _method) = connect(&hc, &ctx.cfg)?;
    let mut chan = sess
        .channel_session()
        .map_err(|e| format!("open channel: {e}"))?;
    chan.exec("bash")
        .map_err(|e| format!("start bash: {e}"))?;
    *guard = Some(ShellSession { sess, chan: Some(chan), seq: 1 });
    Ok(serde_json::to_string_pretty(&json!({"status": "started", "host": hc.name})).unwrap_or_default())
}

fn shell_send(ctx: &Ctx, host_name: &str, command: &str, timeout: u64) -> Result<String, String> {
    let hc = resolve_host(&ctx.cfg, if host_name.is_empty() { None } else { Some(host_name) })?;
    let slot = {
        let map = ctx.shells.lock().unwrap();
        map.get(&hc.name).cloned()
    }
    .ok_or_else(|| format!("no shell running on '{}'; start one with ssh_shell start", hc.name))?;
    let mut guard = slot.lock().unwrap();
    let ss = guard.as_mut().ok_or("no shell running; start one with ssh_shell start")?;
    let mut chan = ss.chan.take().ok_or("shell is busy with a previous command (timeout?); close and restart")?;
    let marker = format!("__SSH_MCP_DONE_{}__", ss.seq);
    ss.seq += 1;
    chan.write_all(format!("{command}\necho '{}'\n", marker).as_bytes())
        .map_err(|e| format!("write to shell: {e}"))?;

    let (tx, rx) = mpsc::channel();
    let marker_c = marker.clone();
    std::thread::spawn(move || {
        let mut stdout = chan.stream(0);
        let mut out = String::new();
        let mut buf = [0u8; 8192];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if out.contains(&marker_c) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send((out, chan));
    });

    match rx.recv_timeout(Duration::from_secs(timeout.max(1))) {
        Ok((out, chan)) => {
            ss.chan = Some(chan);
            let cut = out.find(&marker).unwrap_or(out.len());
            let result = out[..cut].trim_end().to_string();
            Ok(serde_json::to_string_pretty(&json!({"host": hc.name, "output": result})).unwrap_or_default())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            ss.chan = None;
            Err(format!("shell command timed out after {timeout}s; shell on '{}' is now stuck, use ssh_shell close then ssh_shell start", hc.name))
        }
        Err(_) => Err("shell channel closed unexpectedly".to_string()),
    }
}

fn shell_close(ctx: &Ctx, host_name: &str) -> Result<String, String> {
    let hc = resolve_host(&ctx.cfg, if host_name.is_empty() { None } else { Some(host_name) })?;
    if let Some(slot) = ctx.shells.lock().unwrap().get(&hc.name).cloned() {
        slot.lock().unwrap().take();
    }
    Ok(serde_json::to_string_pretty(&json!({"status": "closed", "host": hc.name})).unwrap_or_default())
}

// ---------- directory sync ----------

struct SyncStats {
    transferred: u64,
    skipped: u64,
    dirs: u64,
}

fn sync_up(sftp: &ssh2::Sftp, local_root: &Path, remote_root: &str, stats: &mut SyncStats) -> Result<(), String> {
    let mut stack = vec![(local_root.to_path_buf(), remote_root.to_string())];
    while let Some((local_dir, _remote_dir)) = stack.pop() {
        for entry in fs::read_dir(&local_dir).map_err(|e| format!("read_dir {}: {e}", local_dir.display()))? {
            let entry = entry.map_err(|e| format!("entry: {e}"))?;
            let path = entry.path();
            let ft = entry.file_type().map_err(|e| format!("file_type: {e}"))?;
            let rel = path
                .strip_prefix(local_root)
                .map_err(|e| format!("strip_prefix: {e}"))?
                .display()
                .to_string();
            let remote_path = format!("{remote_root}/{rel}");
            if ft.is_dir() {
                if sftp.stat(Path::new(&remote_path)).is_err() {
                    sftp.mkdir(Path::new(&remote_path), 0o755)
                        .map_err(|e| format!("mkdir {remote_path}: {e}"))?;
                    stats.dirs += 1;
                }
                stack.push((path, remote_path));
            } else if ft.is_file() {
                let local_meta = fs::metadata(&path).map_err(|e| format!("metadata: {e}"))?;
                let remote_stat = sftp.stat(Path::new(&remote_path)).ok();
                let same = match remote_stat {
                    Some(rs) => {
                        rs.size == Some(local_meta.len())
                            && rs.mtime.map(|m| m as u64) == Some(mtime_secs(local_meta.modified().unwrap_or(UNIX_EPOCH)))
                    }
                    None => false,
                };
                if same {
                    stats.skipped += 1;
                    continue;
                }
                let mut src = fs::File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
                let mut dst = sftp
                    .create(Path::new(&remote_path))
                    .map_err(|e| format!("create {remote_path}: {e}"))?;
                std::io::copy(&mut src, &mut dst).map_err(|e| format!("copy: {e}"))?;
                dst.close().map_err(|e| format!("close {remote_path}: {e}"))?;
                let mtime = mtime_secs(local_meta.modified().unwrap_or(UNIX_EPOCH));
                let st = ssh2::FileStat { size: None, uid: None, gid: None, perm: None, atime: None, mtime: Some(mtime) };
                let _ = sftp.setstat(Path::new(&remote_path), st);
                stats.transferred += 1;
            }
        }
    }
    Ok(())
}

fn sync_down(sftp: &ssh2::Sftp, local_root: &Path, remote_root: &str, stats: &mut SyncStats) -> Result<(), String> {
    let mut stack = vec![(remote_root.to_string(), local_root.to_path_buf())];
    while let Some((remote_dir, local_dir)) = stack.pop() {
        let entries = sftp
            .readdir(Path::new(&remote_dir))
            .map_err(|e| format!("readdir {remote_dir}: {e}"))?;
        for (name, stat) in entries {
            let local_path = local_dir.join(name.file_name().unwrap_or(name.as_os_str()));
            let remote_path = format!("{remote_dir}/{}", name.file_name().unwrap_or(name.as_os_str()).to_string_lossy());
            if stat.is_dir() {
                if !local_path.exists() {
                    fs::create_dir_all(&local_path).map_err(|e| format!("mkdir: {e}"))?;
                    stats.dirs += 1;
                }
                stack.push((remote_path, local_path));
            } else if stat.is_file() {
                let same = match fs::metadata(&local_path) {
                    Ok(meta) => {
                        meta.len() == stat.size.unwrap_or(0)
                            && mtime_secs(meta.modified().unwrap_or(UNIX_EPOCH)) == stat.mtime.unwrap_or(0)
                    }
                    Err(_) => false,
                };
                if same {
                    stats.skipped += 1;
                    continue;
                }
                let mut src = sftp
                    .open(Path::new(&remote_path))
                    .map_err(|e| format!("open {remote_path}: {e}"))?;
                let mut dst = fs::File::create(&local_path).map_err(|e| format!("create {}: {e}", local_path.display()))?;
                std::io::copy(&mut src, &mut dst).map_err(|e| format!("copy: {e}"))?;
                if let Some(mtime) = stat.mtime {
                    let _ = fs::File::open(&local_path)
                        .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(mtime)));
                }
                stats.transferred += 1;
            }
        }
    }
    Ok(())
}

// ---------- tools ----------

fn host_arg(args: &Value) -> String {
    args.get("host").and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn tool_run(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: command".to_string())?
        .to_string();
    let timeout = args
        .get("timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(ctx.cfg.default_timeout)
        .min(600);
    let res = with_session(ctx, &host, |sess| exec(sess, &command, timeout))?;
    let mut out = res.stdout;
    let mut err = res.stderr;
    cap(&mut out, OUT_LIMIT);
    cap(&mut err, OUT_LIMIT);
    Ok(serde_json::to_string_pretty(&json!({
        "host": host, "exit_code": res.exit_code, "stdout": out, "stderr": err,
    }))
    .unwrap_or_default())
}

fn tool_read_file(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: path".to_string())?
        .to_string();
    let encoding = args.get("encoding").and_then(|v| v.as_str()).unwrap_or("text").to_string();
    with_session(ctx, &host, |sess| read_remote_file(sess, &path, &encoding, &host))
}

fn read_remote_file(sess: &mut Session, path: &str, encoding: &str, host: &str) -> Result<String, String> {
    let sftp = sess.sftp().map_err(|e| format!("sftp init: {e}"))?;
    let f = sftp
        .open(Path::new(path))
        .map_err(|e| format!("open {path}: {e}"))?;
    let mut data = Vec::new();
    let mut limited = f.take((READ_LIMIT + 1) as u64);
    limited
        .read_to_end(&mut data)
        .map_err(|e| format!("read {path}: {e}"))?;
    let truncated = data.len() > READ_LIMIT;
    data.truncate(READ_LIMIT);
    if encoding == "base64" {
        return Ok(serde_json::to_string_pretty(&json!({
            "host": host, "path": path, "truncated": truncated, "encoding": "base64", "content": b64_encode(&data)
        }))
        .unwrap_or_default());
    }
    match String::from_utf8(data) {
        Ok(content) => Ok(serde_json::to_string_pretty(&json!({
            "host": host, "path": path, "truncated": truncated, "encoding": "text", "content": content
        }))
        .unwrap_or_default()),
        Err(_) => Err("file is not valid UTF-8 text, retry with encoding=base64".to_string()),
    }
}

fn tool_write_file(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: path".to_string())?
        .to_string();
    let content = args
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: content".to_string())?
        .to_string();
    let encoding = args.get("encoding").and_then(|v| v.as_str()).unwrap_or("text").to_string();
    let data = if encoding == "base64" {
        b64_decode(&content)?
    } else {
        content.into_bytes()
    };
    let n = with_session(ctx, &host, |sess| write_remote_file(sess, &path, &data))?;
    Ok(serde_json::to_string_pretty(&json!({"host": host, "path": path, "bytes_written": n})).unwrap_or_default())
}

fn write_remote_file(sess: &mut Session, path: &str, data: &[u8]) -> Result<usize, String> {
    let sftp = sess.sftp().map_err(|e| format!("sftp init: {e}"))?;
    let mut f = sftp
        .create(Path::new(path))
        .map_err(|e| format!("create {path}: {e}"))?;
    f.write_all(data).map_err(|e| format!("write {path}: {e}"))?;
    f.close().map_err(|e| format!("close {path}: {e}"))?;
    Ok(data.len())
}

fn tool_list_dir(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
    let command = format!("ls -laF --color=never {}", shell_quote(path));
    let res = with_session(ctx, &host, |sess| exec(sess, &command, ctx.cfg.default_timeout))?;
    let mut out = res.stdout;
    cap(&mut out, OUT_LIMIT);
    Ok(serde_json::to_string_pretty(&json!({
        "host": host, "path": path, "exit_code": res.exit_code, "listing": out, "stderr": res.stderr
    }))
    .unwrap_or_default())
}

fn tool_info(ctx: &Ctx) -> Result<String, String> {
    let sessions = ctx.sessions.lock().unwrap();
    let mut hosts_info = Vec::new();
    for hc in &ctx.cfg.hosts {
        let slot = sessions.get(&hc.name).cloned();
        let (connected, auth_method) = match slot {
            Some(s) => {
                let g = s.lock().unwrap();
                match g.as_ref() {
                    Some(slot) => (true, Some(slot.method.clone())),
                    None => (false, None),
                }
            }
            None => (false, None),
        };
        let uname = if connected {
            with_session(ctx, &hc.name, |sess| exec(sess, "uname -a", ctx.cfg.default_timeout))
                .map(|r| r.stdout.trim().to_string())
                .unwrap_or_else(|e| format!("(uname failed: {e})"))
        } else {
            "(not connected yet)".to_string()
        };
        let shell = ctx
            .shells
            .lock()
            .unwrap()
            .get(&hc.name)
            .and_then(|s| s.lock().unwrap().as_ref().map(|ss| ss.chan.is_some()))
            .unwrap_or(false);
        hosts_info.push(json!({
            "name": hc.name,
            "host": hc.host,
            "user": hc.user,
            "port": hc.port,
            "key": hc.key.display().to_string(),
            "connected": connected,
            "auth_method": auth_method,
            "remote": uname,
            "shell_running": shell,
        }));
    }
    drop(sessions);
    let forwards = ctx
        .forwards
        .lock()
        .unwrap()
        .iter()
        .map(|f| json!({"id": f.id, "label": f.label}))
        .collect::<Vec<_>>();
    Ok(serde_json::to_string_pretty(&json!({
        "hosts": hosts_info,
        "active_forwards": forwards,
    }))
    .unwrap_or_default())
}

fn tool_forward(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("add").to_string();
    match action.as_str() {
        "add" => {
            let local_port = args
                .get("local_port")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing required argument: local_port".to_string())? as u16;
            let remote_host = args
                .get("remote_host")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: remote_host".to_string())?
                .to_string();
            let remote_port = args
                .get("remote_port")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing required argument: remote_port".to_string())? as u16;
            let host = host_arg(args);
            let id = start_forward(ctx, &host, local_port, &remote_host, remote_port)?;
            let hc = resolve_host(&ctx.cfg, if host.is_empty() { None } else { Some(&host) })?;
            Ok(serde_json::to_string_pretty(&json!({
                "id": id, "host": hc.name,
                "label": format!("{} [{local_port}:{remote_host}:{remote_port}]", hc.name),
                "listen": format!("127.0.0.1:{local_port}"),
                "note": "connections to this local port tunnel through the server to remote_host:remote_port"
            }))
            .unwrap_or_default())
        }
        "list" => {
            let forwards = ctx
                .forwards
                .lock()
                .unwrap()
                .iter()
                .map(|f| json!({"id": f.id, "label": f.label}))
                .collect::<Vec<_>>();
            Ok(serde_json::to_string_pretty(&json!({"forwards": forwards})).unwrap_or_default())
        }
        "stop" => {
            let id = args
                .get("id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing required argument: id".to_string())?;
            stop_forward(ctx, id)?;
            Ok(serde_json::to_string_pretty(&json!({"status": "stopped", "id": id})).unwrap_or_default())
        }
        other => Err(format!("unknown action: {other} (use add|list|stop)")),
    }
}

fn tool_shell(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("start").to_string();
    let host = host_arg(args);
    match action.as_str() {
        "start" => shell_start(ctx, &host),
        "send" => {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required argument: command".to_string())?
                .to_string();
            let timeout = args
                .get("timeout")
                .and_then(|v| v.as_u64())
                .unwrap_or(ctx.cfg.default_timeout)
                .min(600);
            shell_send(ctx, &host, &command, timeout)
        }
        "close" => shell_close(ctx, &host),
        other => Err(format!("unknown action: {other} (use start|send|close)")),
    }
}

fn tool_sync(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: direction (up|down)".to_string())?;
    let local = args
        .get("local")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: local path".to_string())?;
    let remote = args
        .get("remote")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: remote path".to_string())?;
    let local_path = expand_tilde(local);
    let mut stats = SyncStats { transferred: 0, skipped: 0, dirs: 0 };
    with_session(ctx, &host, |sess| {
        let sftp = sess.sftp().map_err(|e| format!("sftp init: {e}"))?;
        if direction == "up" {
            if !local_path.is_dir() {
                return Err("local path is not a directory".to_string());
            }
            if sftp.stat(Path::new(remote)).is_err() {
                sftp.mkdir(Path::new(remote), 0o755)
                    .map_err(|e| format!("mkdir {remote}: {e}"))?;
                stats.dirs += 1;
            }
            sync_up(&sftp, &local_path, remote, &mut stats)?;
        } else if direction == "down" {
            if sftp.stat(Path::new(remote)).map(|s| !s.is_dir()).unwrap_or(true) {
                return Err("remote path is not a directory".to_string());
            }
            fs::create_dir_all(&local_path).map_err(|e| format!("mkdir local: {e}"))?;
            sync_down(&sftp, &local_path, remote, &mut stats)?;
        } else {
            return Err("direction must be up or down".to_string());
        }
        Ok(())
    })?;
    Ok(serde_json::to_string_pretty(&json!({
        "host": host, "direction": direction,
        "local": local_path.display().to_string(),
        "remote": remote,
        "transferred": stats.transferred,
        "skipped": stats.skipped,
        "dirs_created": stats.dirs,
    }))
    .unwrap_or_default())
}

fn tool_docker(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: action (ps|logs|start|stop|restart)".to_string())?;
    let container = args.get("container").and_then(|v| v.as_str());
    let lines = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(50);
    let cmd = match action {
        "ps" => "docker ps -a --format '{{.ID}} {{.Names}} | {{.Status}} | {{.Image}}'".to_string(),
        "logs" => {
            let c = container.ok_or_else(|| "missing required argument: container".to_string())?;
            format!("docker logs --tail {lines} {}", shell_quote(c))
        }
        "start" | "stop" | "restart" => {
            let c = container.ok_or_else(|| "missing required argument: container".to_string())?;
            format!("docker {action} {}", shell_quote(c))
        }
        other => return Err(format!("unknown action: {other} (use ps|logs|start|stop|restart)")),
    };
    let res = with_session(ctx, &host, |sess| exec(sess, &cmd, ctx.cfg.default_timeout))?;
    let mut out = res.stdout;
    cap(&mut out, OUT_LIMIT);
    Ok(serde_json::to_string_pretty(&json!({
        "host": host, "action": action, "exit_code": res.exit_code, "output": out, "stderr": res.stderr
    }))
    .unwrap_or_default())
}

fn tool_service(ctx: &Ctx, args: &Value) -> Result<String, String> {
    let host = host_arg(args);
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: action".to_string())?
        .to_string();
    let service = args
        .get("service")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing required argument: service".to_string())?;
    let valid = ["status", "start", "stop", "restart", "enable", "disable", "daemon-reload"];
    if !valid.contains(&action.as_str()) {
        return Err(format!("unknown action: {action} (use {})", valid.join("|")));
    }
    let cmd = if action == "status" {
        format!("systemctl status {} --no-pager", shell_quote(service))
    } else {
        format!("systemctl {} {}", shell_quote(&action), shell_quote(service))
    };
    let res = with_session(ctx, &host, |sess| exec(sess, &cmd, ctx.cfg.default_timeout))?;
    let mut out = res.stdout;
    cap(&mut out, OUT_LIMIT);
    Ok(serde_json::to_string_pretty(&json!({
        "host": host, "action": action, "service": service, "exit_code": res.exit_code,
        "output": out, "stderr": res.stderr
    }))
    .unwrap_or_default())
}

// ---------- MCP protocol ----------

fn read_message(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if let Some(rest) = line.strip_prefix("Content-Length:") {
        let len: usize = rest.trim().parse().unwrap_or(0);
        loop {
            let mut l = String::new();
            let n = reader.read_line(&mut l)?;
            if n == 0 {
                return Ok(None);
            }
            if l.trim().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    } else {
        Ok(Some(line))
    }
}

fn send(resp: &Value) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{resp}");
    let _ = out.flush();
}

fn error_response(id: Option<Value>, code: i64, message: String) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn result_response(id: Option<Value>, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION}
    })
}

fn tools_list() -> Value {
    let host_schema = json!({"type": "string", "description": "Host name from SSH_MCP_HOSTS; omit when only one host is configured (see ssh_info)"});
    json!({"tools": [
        {
            "name": "ssh_run",
            "description": "Run a shell command on a remote server over SSH and return stdout, stderr and exit code. Prefer quoting paths with single quotes.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "command": {"type": "string", "description": "Shell command to run"},
                "timeout": {"type": "number", "description": "Timeout in seconds (default 120, max 600)"}
            }, "required": ["command"]}
        },
        {
            "name": "ssh_read_file",
            "description": "Read a file from the remote server over SFTP. Use encoding=base64 for binary files.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "path": {"type": "string", "description": "Absolute remote path"},
                "encoding": {"type": "string", "enum": ["text", "base64"], "description": "Default text"}
            }, "required": ["path"]}
        },
        {
            "name": "ssh_write_file",
            "description": "Write content to a file on the remote server over SFTP (overwrites).",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "path": {"type": "string", "description": "Absolute remote path"},
                "content": {"type": "string", "description": "File content"},
                "encoding": {"type": "string", "enum": ["text", "base64"], "description": "Default text"}
            }, "required": ["path", "content"]}
        },
        {
            "name": "ssh_list_dir",
            "description": "List a directory on the remote server (ls -laF).",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "path": {"type": "string", "description": "Remote directory, default ."}
            }, "required": []}
        },
        {
            "name": "ssh_info",
            "description": "Show all configured hosts, auth method, remote OS, active forwards and shell state.",
            "inputSchema": {"type": "object", "properties": {}, "required": []}
        },
        {
            "name": "ssh_forward",
            "description": "Local port forwarding (like ssh -L): listen on 127.0.0.1:local_port, tunnel connections through the server to remote_host:remote_port. Actions: add (start a forward), list (show active), stop (id from list).",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "action": {"type": "string", "enum": ["add", "list", "stop"], "description": "Default add"},
                "local_port": {"type": "number", "description": "Local port to listen on (for action=add)"},
                "remote_host": {"type": "string", "description": "Target host reachable from the server (for action=add)"},
                "remote_port": {"type": "number", "description": "Target port (for action=add)"},
                "id": {"type": "number", "description": "Forward id to stop (for action=stop)"}
            }, "required": []}
        },
        {
            "name": "ssh_shell",
            "description": "Persistent interactive bash on a server. Actions: start (spawn shell), send (run command, keep state like cd), close. One shell per host.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "action": {"type": "string", "enum": ["start", "send", "close"], "description": "Default start"},
                "command": {"type": "string", "description": "Command to run in the shell (for action=send)"},
                "timeout": {"type": "number", "description": "Timeout seconds (default 120, max 600)"}
            }, "required": []}
        },
        {
            "name": "ssh_sync",
            "description": "Sync a directory between local machine and a server over SFTP. direction=up uploads local->remote, down downloads remote->local. Only changed files (size/mtime) are transferred.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "direction": {"type": "string", "enum": ["up", "down"]},
                "local": {"type": "string", "description": "Local directory path"},
                "remote": {"type": "string", "description": "Remote directory path"}
            }, "required": ["direction", "local", "remote"]}
        },
        {
            "name": "ssh_docker",
            "description": "Docker container management on a server. Actions: ps (list all), logs (container, lines), start, stop, restart.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "action": {"type": "string", "enum": ["ps", "logs", "start", "stop", "restart"]},
                "container": {"type": "string", "description": "Container name or id (required except ps)"},
                "lines": {"type": "number", "description": "Log tail lines, default 50"}
            }, "required": ["action"]}
        },
        {
            "name": "ssh_service",
            "description": "systemd service management on a server. Actions: status, start, stop, restart, enable, disable, daemon-reload.",
            "inputSchema": {"type": "object", "properties": {
                "host": host_schema.clone(),
                "action": {"type": "string", "enum": ["status", "start", "stop", "restart", "enable", "disable", "daemon-reload"]},
                "service": {"type": "string", "description": "Service name, e.g. AdGuardHome"}
            }, "required": ["action", "service"]}
        }
    ]})
}

fn handle(ctx: &Ctx, raw: &str) -> Option<Value> {
    let req: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return Some(error_response(None, -32700, format!("Parse error: {e}"))),
    };
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let is_notification = id.is_none() || id.as_ref().map(Value::is_null).unwrap_or(false);
    match method.as_str() {
        "initialize" => Some(result_response(id, initialize_result())),
        "ping" => Some(result_response(id, json!({}))),
        "tools/list" => Some(result_response(id, tools_list())),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = match name.as_str() {
                "ssh_run" => tool_run(ctx, &args),
                "ssh_read_file" => tool_read_file(ctx, &args),
                "ssh_write_file" => tool_write_file(ctx, &args),
                "ssh_list_dir" => tool_list_dir(ctx, &args),
                "ssh_info" => tool_info(ctx),
                "ssh_forward" => tool_forward(ctx, &args),
                "ssh_shell" => tool_shell(ctx, &args),
                "ssh_sync" => tool_sync(ctx, &args),
                "ssh_docker" => tool_docker(ctx, &args),
                "ssh_service" => tool_service(ctx, &args),
                _ => Err(format!("unknown tool: {name}")),
            };
            let text = match &res {
                Ok(t) => t.clone(),
                Err(e) => format!("ERROR: {e}"),
            };
            Some(json!({"jsonrpc": "2.0", "id": id, "result": {
                "content": [{"type": "text", "text": text}],
                "isError": res.is_err()
            }}))
        }
        "notifications/initialized" | "notifications/cancelled" | "initialized" => None,
        "" => {
            if is_notification {
                None
            } else {
                Some(error_response(id, -32600, "Invalid Request".to_string()))
            }
        }
        _ => {
            if is_notification {
                None
            } else {
                Some(error_response(id, -32601, format!("Method not found: {method}")))
            }
        }
    }
}

fn main() {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ssh-mcp config error: {e}");
            std::process::exit(1);
        }
    };
    if cfg.agent {
        match agent_socket(&cfg) {
            Some(sock) => {
                if !agent_alive(&sock) {
                    eprintln!("ssh-mcp: warning: ssh-agent at {sock} is unresponsive; agent auth will fail until it recovers");
                } else if cfg.agent_sock.is_some() {
                    env::set_var("SSH_AUTH_SOCK", &sock);
                }
            }
            None => eprintln!("ssh-mcp: warning: no ssh-agent socket configured (SSH_MCP_AGENT_SOCK or SSH_AUTH_SOCK); agent auth unavailable"),
        }
    }
    let ctx = Ctx {
        cfg,
        sessions: Mutex::new(HashMap::new()),
        forwards: Arc::new(Mutex::new(Vec::new())),
        shells: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
    };
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    loop {
        match read_message(&mut reader) {
            Ok(Some(raw)) => {
                if let Some(resp) = handle(&ctx, &raw) {
                    send(&resp);
                }
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("ssh-mcp stdin error: {e}");
                break;
            }
        }
    }
}
