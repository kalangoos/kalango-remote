//! Remote support for KalangoOS's agents, without a window and without ever handing out a secret
//! (docs/SUPORTE-REMOTO.md in the KalangoOS repository):
//!
//!   kalango-remote machines --json
//!       the saved SSH machines: id, name, host, port, user, group, whether the host key is known and the
//!       person's permission profile for agents (`nenhum` | `consultar` | `agir`). Never a key, a password
//!       or a token.
//!   kalango-remote ssh-run --machine ID --profile consult|act [--timeout SECS] [--max-output BYTES] -- CMD
//!       one command over SSH with the machine's stored credentials. The host key must already be known
//!       (an unknown or changed key is refused, never accepted), no TTY, no agent or port forwarding, a
//!       scrubbed environment, a hard timeout and an output cap. Answers one JSON object on stdout.
//!       Only `consult` runs, and only commands of the read-only allowlist: `act` is refused on every
//!       machine until KalangoOS has the approval screen for changes (its `remoto.executar` is not delivered).
//!   kalango-remote machine-profile ID nenhum|consultar|agir
//!       sets the profile, only when polkit says yes: KalangoOS's authentication dialog asks the person's
//!       password each time. A terminal proves nothing (an agent can open a pseudo-terminal and type `sim`).
//!
//! The credentials are read from the system vault in this process and reach only the `ssh` child (a 0600
//! file in the runtime directory that is deleted when the command ends); they are never printed.

use std::{
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;

use super::{
    model::{AgentProfile, Host, HostsFile, IdentityKind},
    openssh, ops,
};

pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_MAX_OUTPUT: usize = 64 * 1024;
pub const MAX_MAX_OUTPUT: usize = 256 * 1024;
pub const MAX_COMMAND_LEN: usize = 2048;

/// What the caller says it is doing. `Consult` also needs a command without shell syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunProfile {
    Consult,
    Act,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunError {
    pub code: &'static str,
    pub message: String,
}

fn err(code: &'static str, message: impl Into<String>) -> RunError {
    RunError {
        code,
        message: message.into(),
    }
}

#[derive(Debug, Serialize)]
pub struct RunResult {
    pub ok: bool,
    pub machine: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub error: Option<RunError>,
}

impl RunResult {
    fn failed(machine: &str, e: RunError) -> RunResult {
        RunResult {
            ok: false,
            machine: machine.to_owned(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            timed_out: false,
            duration_ms: 0,
            error: Some(e),
        }
    }
}

// ---------------------------------------------------------------- machines

fn profile_name(p: AgentProfile) -> &'static str {
    match p {
        AgentProfile::None => "nenhum",
        AgentProfile::Consult => "consultar",
        AgentProfile::Act => "agir",
    }
}

fn key_known(known: &[openssh::KnownHost], h: &Host) -> bool {
    let name = openssh::host_pattern(&h.address, h.port);
    known
        .iter()
        .any(|k| !k.revoked && k.hosts.iter().any(|p| p == &name))
}

/// The list agents see. The fields are written one by one so that a field added to `Host` later cannot
/// leak by accident.
pub fn machines(f: &HostsFile, known: &[openssh::KnownHost]) -> serde_json::Value {
    let list: Vec<serde_json::Value> = f
        .hosts
        .iter()
        .map(|h| {
            let group = h
                .group
                .as_deref()
                .and_then(|g| f.group(g))
                .map(|g| g.name.clone());
            serde_json::json!({
                "id": h.id,
                "name": h.name,
                "host": h.address,
                "port": h.port,
                "user": f.effective(h).user.0,
                "group": group,
                "fingerprint_known": key_known(known, h),
                "profile": profile_name(h.agent_profile),
            })
        })
        .collect();
    serde_json::json!({ "machines": list })
}

// ---------------------------------------------------------------- checks

pub fn authorize(h: &Host, p: RunProfile) -> Result<(), RunError> {
    match (h.agent_profile, p) {
        (AgentProfile::None, _) => Err(err(
            "profile_denied",
            "the profile of this machine is nenhum: agents may not use it",
        )),
        (AgentProfile::Consult, RunProfile::Act) => Err(err(
            "profile_denied",
            "the profile of this machine is consultar: agents may only read",
        )),
        (AgentProfile::Act, RunProfile::Act) => Err(err(
            "profile_denied",
            "changing a machine is not available yet: agents may only read",
        )),
        _ => Ok(()),
    }
}

/// What a read-only call may not contain: the remote shell would turn these into more than one command, a
/// redirect, a substitution, a glob or another quoting level.
const SHELL_SYNTAX: &str = ";&|<>$`\\\"'(){}[]*?!#~%^=,\n\r";

/// A last line of defence behind kalangod's allowlist: whoever calls `ssh-run --profile consult` gets
/// no shell syntax, only printable ASCII.
pub fn check_command(cmd: &str, p: RunProfile) -> Result<(), RunError> {
    if cmd.trim().is_empty() {
        return Err(err("bad_command", "empty command"));
    }
    if cmd.len() > MAX_COMMAND_LEN {
        return Err(err("bad_command", "command too long"));
    }
    if cmd.chars().any(|c| c.is_control()) {
        return Err(err("bad_command", "control characters in the command"));
    }
    if cmd.starts_with(char::is_whitespace) || cmd.starts_with('-') {
        return Err(err(
            "bad_command",
            "the command must start with a program name",
        ));
    }
    if p == RunProfile::Consult {
        if !cmd.is_ascii() {
            return Err(err(
                "bad_command",
                "non-ASCII characters in a read-only command",
            ));
        }
        if let Some(c) = cmd.chars().find(|c| SHELL_SYNTAX.contains(*c)) {
            return Err(err(
                "bad_command",
                format!("shell syntax ({c:?}) in a read-only command"),
            ));
        }
        super::allowlist::check(cmd)
            .map_err(|why| err("profile_denied", format!("not a read-only command: {why}")))?;
    }
    Ok(())
}

fn safe_word(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.len() <= 255
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-:@".contains(c))
}

// ---------------------------------------------------------------- the ssh command line

/// Options in front of everything else (ssh keeps the first value it sees for an option).
const HARDENING: &[&str] = &[
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "VerifyHostKeyDNS=no",
    "UpdateHostKeys=no",
    "ClearAllForwardings=yes",
    "ForwardAgent=no",
    "ForwardX11=no",
    "RequestTTY=no",
    "PermitLocalCommand=no",
    "ControlMaster=no",
    "ControlPath=none",
    "IdentitiesOnly=yes",
    "NumberOfPasswordPrompts=0",
    "LogLevel=ERROR",
    "ServerAliveInterval=5",
    "ServerAliveCountMax=3",
];

pub struct Prepared {
    pub argv: Vec<String>,
    pub key_files: Vec<PathBuf>,
    pub agent_socket: bool,
}

/// The `ssh` line for `cmd` on `h`, or why it must not run. Materialises the vault key (see `ops`).
pub fn prepare(
    f: &HostsFile,
    h: &Host,
    cmd: &str,
    timeout_secs: u64,
) -> Result<Prepared, RunError> {
    let mut chain: Vec<&Host> = f.jump_chain(h);
    chain.push(h);
    let mut agent_socket = false;
    for x in &chain {
        let e = f.effective(x);
        if !safe_word(&x.address) || !safe_word(&e.user.0) {
            return Err(err(
                "bad_machine",
                format!("the address or user of {} has unusual characters", x.id),
            ));
        }
        if e.forward_agent.0 {
            return Err(err(
                "bad_machine",
                format!("{} forwards the ssh agent: not allowed for agents", x.id),
            ));
        }
        let Some(idn) = e.identity.0.as_deref() else {
            return Err(err(
                "no_identity",
                format!("{} has no identity configured", x.id),
            ));
        };
        match f.identities.iter().find(|i| i.id == idn).map(|i| &i.kind) {
            Some(IdentityKind::VaultKey) => {}
            Some(IdentityKind::Agent) => agent_socket = true,
            Some(IdentityKind::VaultPassword) => {
                return Err(err(
                    "unsupported_identity",
                    "password identities are not available to agents",
                ))
            }
            None => return Err(err("no_identity", format!("identity {idn} does not exist"))),
        }
        if !safe_word(idn) {
            return Err(err("bad_machine", "identity id with unusual characters"));
        }
    }
    let known = ops::known_hosts();
    for x in &chain {
        if !key_known(&known, x) {
            return Err(err("host_key_unknown", format!("the host key of {} is not known: confirm its fingerprint in Kalango Remote first", x.name)));
        }
    }
    let mut argv: Vec<String> = vec![
        "ssh".into(),
        "-T".into(),
        "-a".into(),
        "-x".into(),
        "-n".into(),
    ];
    for o in HARDENING {
        argv.extend(["-o".into(), (*o).to_owned()]);
    }
    argv.extend([
        "-o".into(),
        format!("ConnectTimeout={}", timeout_secs.clamp(1, 10)),
    ]);
    let opts = ops::host_opts(f, h, true, true).map_err(|e| err("no_identity", e))?;
    let key_files: Vec<PathBuf> = chain
        .iter()
        .filter_map(|x| f.effective(x).identity.0)
        .map(|id| ops::runtime_dir().join("keys").join(id))
        .collect();
    // host_opts could add -A for a machine that forwards the agent; those were refused above
    argv.extend(opts.into_iter().filter(|a| a != "-A"));
    argv.extend([
        "-p".into(),
        h.port.to_string(),
        "--".into(),
        format!("{}@{}", f.effective(h).user.0, h.address),
        cmd.to_owned(),
    ]);
    Ok(Prepared {
        argv,
        key_files,
        agent_socket,
    })
}

// ---------------------------------------------------------------- running it

/// The search path `ssh` and the `ssh` of a jump's ProxyCommand run with: the system folders only. They are found
/// by name, so `/usr/local/bin` (filled by installers and `make install`, and a folder an agent would aim at) or a
/// folder of the person would let a program planted there run in place of `ssh`, with the person's keys.
const SSH_PATH: &str = "/usr/bin:/bin";

/// The `ssh` child for `prepared`: a clean environment (the system `PATH`, the C locale, the ssh agent's socket
/// only for an agent identity), no stdin, its own process group.
fn ssh_command(prepared: &Prepared) -> Command {
    let mut c = Command::new(&prepared.argv[0]);
    c.args(&prepared.argv[1..])
        .env_clear()
        .env("PATH", SSH_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if prepared.agent_socket {
        if let Some(s) = std::env::var_os("SSH_AUTH_SOCK") {
            c.env("SSH_AUTH_SOCK", s);
        }
    }
    c
}

#[derive(Debug, Default)]
pub struct Captured {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub timed_out: bool,
}

fn pump(
    mut r: impl Read + Send + 'static,
    buf: Arc<Mutex<Vec<u8>>>,
    used: Arc<AtomicUsize>,
    cap: usize,
    over: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            let n = match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let before = used.fetch_add(n, Ordering::SeqCst);
            let allowed = cap.saturating_sub(before).min(n);
            if let Ok(mut b) = buf.lock() {
                b.extend_from_slice(&chunk[..allowed]);
            }
            if allowed < n {
                over.store(true, Ordering::SeqCst);
                break;
            }
        }
    })
}

fn kill_group(child: &Child) {
    // the child leads its own process group (see `process_group(0)`): this takes a ProxyCommand with it
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
}

/// Waits for `child` (stdout and stderr piped) until it ends, the deadline passes or more than `cap`
/// bytes came out (both streams together); in the last two cases the process group is killed.
pub fn capture(mut child: Child, timeout: Duration, cap: usize) -> Captured {
    let used = Arc::new(AtomicUsize::new(0));
    let over = Arc::new(AtomicBool::new(false));
    let (out, err_buf) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut threads = Vec::new();
    if let Some(o) = child.stdout.take() {
        threads.push(pump(o, out.clone(), used.clone(), cap, over.clone()));
    }
    if let Some(e) = child.stderr.take() {
        threads.push(pump(e, err_buf.clone(), used.clone(), cap, over.clone()));
    }
    let deadline = Instant::now() + timeout;
    let mut c = Captured::default();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                c.status = st.code();
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        if over.load(Ordering::SeqCst) {
            kill_group(&child);
            let _ = child.wait();
            break;
        }
        if Instant::now() >= deadline {
            c.timed_out = true;
            kill_group(&child);
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    // anything the command left running in the group must not keep the pipes open
    kill_group(&child);
    for t in threads {
        let _ = t.join();
    }
    c.truncated = over.load(Ordering::SeqCst);
    c.stdout = out.lock().map(|b| b.clone()).unwrap_or_default();
    c.stderr = err_buf.lock().map(|b| b.clone()).unwrap_or_default();
    c
}

/// Output for a model or a log: lossy UTF-8 without terminal control sequences.
pub fn sanitize(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

fn classify(stderr: &str) -> RunError {
    let low = stderr.to_lowercase();
    let msg = stderr
        .trim()
        .lines()
        .last()
        .unwrap_or("ssh failed")
        .to_owned();
    if low.contains("host key verification failed")
        || low.contains("remote host identification has changed")
    {
        err(
            "host_key_changed",
            "the host key does not match the one on record: refused",
        )
    } else if low.contains("permission denied") {
        err("auth_failed", "the server refused the stored credentials")
    } else if low.contains("could not resolve")
        || low.contains("connection refused")
        || low.contains("timed out")
        || low.contains("no route")
    {
        err("unreachable", msg)
    } else {
        err("ssh_error", msg)
    }
}

pub fn run(
    f: &HostsFile,
    machine: &str,
    p: RunProfile,
    cmd: &str,
    timeout: Duration,
    cap: usize,
) -> RunResult {
    let Some(h) = f.host(machine) else {
        return RunResult::failed(
            machine,
            err("unknown_machine", "no saved machine with this id"),
        );
    };
    if let Err(e) = authorize(h, p).and_then(|_| check_command(cmd, p)) {
        return RunResult::failed(machine, e);
    }
    let prepared = match prepare(f, h, cmd, timeout.as_secs()) {
        Ok(x) => x,
        Err(e) => return RunResult::failed(machine, e),
    };
    let started = Instant::now();
    let spawned = ssh_command(&prepared).spawn();
    let result = match spawned {
        Ok(child) => {
            let cap_out = capture(child, timeout, cap);
            let stderr = sanitize(&cap_out.stderr);
            let error = if cap_out.timed_out {
                Some(err(
                    "timeout",
                    format!(
                        "the command did not finish in {} s and was killed",
                        timeout.as_secs()
                    ),
                ))
            } else if cap_out.status == Some(255) {
                Some(classify(&stderr))
            } else if cap_out.status.is_none() && !cap_out.truncated {
                Some(err("ssh_error", "ssh ended without an exit code"))
            } else {
                None
            };
            RunResult {
                ok: error.is_none() && cap_out.status == Some(0),
                machine: machine.to_owned(),
                exit_code: cap_out.status,
                stdout: sanitize(&cap_out.stdout),
                stderr,
                truncated: cap_out.truncated,
                timed_out: cap_out.timed_out,
                duration_ms: started.elapsed().as_millis(),
                error,
            }
        }
        Err(e) => RunResult::failed(
            machine,
            err("ssh_error", format!("could not start ssh: {e}")),
        ),
    };
    for k in &prepared.key_files {
        let _ = std::fs::remove_file(k);
    }
    result
}

// ---------------------------------------------------------------- the command line

fn usage() -> i32 {
    eprintln!("usage: kalango-remote machines --json\n       kalango-remote ssh-run --machine ID --profile consult|act [--timeout SECS] [--max-output BYTES] -- COMMAND\n       kalango-remote machine-profile ID nenhum|consultar|agir");
    2
}

/// Handles `machines`, `ssh-run` and `machine-profile`; `None` when `args` is something else.
pub fn cli(args: &[String]) -> Option<i32> {
    match args.first().map(String::as_str)? {
        "machines" => {
            let f = HostsFile::load();
            println!("{}", machines(&f, &ops::known_hosts()));
            Some(0)
        }
        "ssh-run" => Some(cli_run(&args[1..])),
        "machine-profile" => Some(cli_profile(&args[1..])),
        _ => None,
    }
}

fn cli_run(args: &[String]) -> i32 {
    let (mut machine, mut profile, mut timeout, mut cap) =
        (None, None, DEFAULT_TIMEOUT_SECS, DEFAULT_MAX_OUTPUT);
    let mut it = args.iter();
    let mut cmd: Vec<&String> = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                cmd.extend(it.by_ref());
                break;
            }
            "--machine" => machine = it.next().cloned(),
            "--profile" => {
                profile = match it.next().map(String::as_str) {
                    Some("consult") => Some(RunProfile::Consult),
                    Some("act") => Some(RunProfile::Act),
                    _ => return usage(),
                }
            }
            "--timeout" => match it.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(v) if v >= 1 => timeout = v.min(MAX_TIMEOUT_SECS),
                _ => return usage(),
            },
            "--max-output" => match it.next().and_then(|v| v.parse::<usize>().ok()) {
                Some(v) if v >= 1 => cap = v.min(MAX_MAX_OUTPUT),
                _ => return usage(),
            },
            _ => return usage(),
        }
    }
    let (Some(machine), Some(profile)) = (machine, profile) else {
        return usage();
    };
    if cmd.is_empty() {
        return usage();
    }
    let line = cmd.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
    let f = HostsFile::load();
    let r = run(
        &f,
        &machine,
        profile,
        &line,
        Duration::from_secs(timeout),
        cap,
    );
    println!(
        "{}",
        serde_json::to_string(&r).unwrap_or_else(|_| "{\"ok\":false}".into())
    );
    i32::from(!r.ok && r.error.is_some() && r.exit_code.is_none())
}

fn cli_profile(args: &[String]) -> i32 {
    let mut f = HostsFile::load();
    if let Err(code) = change_profile(&mut f, args, Path::new(PKCHECK)) {
        return code;
    }
    match f.save() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("kalango-remote: {e}");
            1
        }
    }
}

/// The polkit action a profile change needs. KalangoOS installs it
/// (`/usr/share/polkit-1/actions/os.kalango.remote.policy`) as `auth_self` without keeping: the person's own password,
/// every time. Without it, or without a yes, nothing changes.
pub const PROFILE_ACTION: &str = "os.kalango.remote.agent-profile";
const PKCHECK: &str = "/usr/bin/pkcheck";

/// Sets the profile of machine `args[0]` to `args[1]` in `f` (the caller saves) once `pkcheck` authorizes this process;
/// otherwise the exit code.
fn change_profile(f: &mut HostsFile, args: &[String], pkcheck: &Path) -> Result<(), i32> {
    let [id, value] = args else {
        return Err(usage());
    };
    let profile = match value.as_str() {
        "nenhum" => AgentProfile::None,
        "consultar" => AgentProfile::Consult,
        "agir" => AgentProfile::Act,
        _ => return Err(usage()),
    };
    if f.host(id).is_none() {
        eprintln!("kalango-remote: unknown machine {id:?}");
        return Err(2);
    }
    if let Err(e) = person_confirms(pkcheck) {
        eprintln!("kalango-remote: not changed: {e}");
        return Err(1);
    }
    if let Some(h) = f.hosts.iter_mut().find(|h| &h.id == id) {
        h.agent_profile = profile;
    }
    Ok(())
}

/// `pid,start-time,uid` of this process: the subject polkit decides about (the start time closes the pid-reuse race).
fn polkit_subject() -> Option<String> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // after the command name (which may hold spaces and parentheses) come the fields from the 3rd on: the 22nd is the
    // start time
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let start = rest.split(' ').nth(19)?;
    // SAFETY: getuid only reads this process's real user id.
    let uid = unsafe { libc::getuid() };
    Some(format!("{},{start},{uid}", std::process::id()))
}

/// Asks polkit whether this process may change an agent profile, letting it ask the person through the session's
/// authentication agent (KalangoOS's shell). Never polkit's own text agent on this terminal: whatever runs the terminal
/// would be the one answering.
fn person_confirms(pkcheck: &Path) -> Result<(), String> {
    let subject = polkit_subject().ok_or("could not identify this process for polkit")?;
    let status = Command::new(pkcheck)
        .args([
            "--action-id",
            PROFILE_ACTION,
            "--process",
            &subject,
            "--allow-user-interaction",
        ])
        .env_clear()
        .env("PATH", SSH_PATH)
        .env(
            "LANG",
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("could not ask polkit: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("polkit did not authorize it (the person's password was not confirmed)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::model::{Identity, Settings};

    fn host(profile: AgentProfile) -> Host {
        Host {
            id: "web".into(),
            name: "Web 1".into(),
            address: "192.0.2.10".into(),
            port: 2222,
            agent_profile: profile,
            own: Settings {
                user: Some("ops".into()),
                identity: Some("k1".into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn file(profile: AgentProfile) -> HostsFile {
        let mut f = HostsFile::default();
        f.hosts.push(host(profile));
        f.identities.push(Identity {
            id: "k1".into(),
            ..Default::default()
        });
        f
    }

    /// A stand-in for pkcheck that writes down its arguments and answers `code`.
    fn fake_pkcheck(name: &str, code: i32) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "kalango-remote-pkcheck-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, log) = (dir.join("pkcheck"), dir.join("args"));
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit {code}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (exe, log)
    }

    fn profile_args(id: &str, value: &str) -> Vec<String> {
        vec![id.into(), value.into()]
    }

    /// No terminal and no typed `sim` decide a profile: only polkit's yes (the person's password) does.
    #[test]
    fn the_profile_changes_only_when_polkit_says_yes() {
        let (no, _) = fake_pkcheck("no", 1);
        let (dismissed, _) = fake_pkcheck("dismissed", 3);
        for refuse in [&no, &dismissed, &PathBuf::from("/nonexistent/pkcheck")] {
            let mut f = file(AgentProfile::None);
            assert_eq!(
                change_profile(&mut f, &profile_args("web", "agir"), refuse),
                Err(1),
                "{refuse:?}"
            );
            assert_eq!(f.hosts[0].agent_profile, AgentProfile::None, "{refuse:?}");
        }
        let (yes, log) = fake_pkcheck("yes", 0);
        let mut f = file(AgentProfile::None);
        assert_eq!(
            change_profile(&mut f, &profile_args("web", "consultar"), &yes),
            Ok(())
        );
        assert_eq!(f.hosts[0].agent_profile, AgentProfile::Consult);
        // the question is about this very process, may ask the person, and never through polkit's text agent here
        let asked: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        let subject = asked
            .iter()
            .position(|a| a == "--process")
            .map(|i| asked[i + 1].clone())
            .unwrap();
        assert!(
            subject.starts_with(&format!("{},", std::process::id()))
                && subject.split(',').count() == 3,
            "{asked:?}"
        );
        assert!(
            asked
                .windows(2)
                .any(|w| w == ["--action-id", PROFILE_ACTION]),
            "{asked:?}"
        );
        assert!(
            asked.iter().any(|a| a == "--allow-user-interaction"),
            "{asked:?}"
        );
        assert!(
            !asked.iter().any(|a| a == "--enable-internal-agent"),
            "{asked:?}"
        );
        // an unknown machine or profile is refused before polkit is asked
        assert_eq!(
            change_profile(&mut f, &profile_args("nope", "agir"), &yes),
            Err(2)
        );
        assert_eq!(
            change_profile(&mut f, &profile_args("web", "root"), &yes),
            Err(2)
        );
        assert_eq!(f.hosts[0].agent_profile, AgentProfile::Consult);
    }

    /// The action KalangoOS installs: the person's own password every time, nothing without an active session.
    #[test]
    fn the_polkit_action_asks_the_password_every_time() {
        let policy = include_str!("../../../polkit/os.kalango.remote.policy");
        assert!(policy.contains(&format!("<action id=\"{PROFILE_ACTION}\">")));
        assert_eq!(policy.matches("<action ").count(), 1);
        for line in [
            "<allow_any>no</allow_any>",
            "<allow_inactive>no</allow_inactive>",
            "<allow_active>auth_self</allow_active>",
        ] {
            assert!(policy.contains(line), "{line}");
        }
    }

    #[test]
    fn profile_default_is_none_and_old_files_load() {
        let h: Host = serde_json::from_str(r#"{"id":"a","name":"A","address":"x"}"#).unwrap();
        assert_eq!(h.agent_profile, AgentProfile::None);
        let h: Host =
            serde_json::from_str(r#"{"id":"a","name":"A","address":"x","agent_profile":"agir"}"#)
                .unwrap();
        assert_eq!(h.agent_profile, AgentProfile::Act);
        assert!(serde_json::from_str::<Host>(r#"{"agent_profile":"root"}"#).is_err());
    }

    #[test]
    fn profile_enforcement() {
        assert_eq!(
            authorize(&host(AgentProfile::None), RunProfile::Consult)
                .unwrap_err()
                .code,
            "profile_denied"
        );
        assert_eq!(
            authorize(&host(AgentProfile::None), RunProfile::Act)
                .unwrap_err()
                .code,
            "profile_denied"
        );
        assert!(authorize(&host(AgentProfile::Consult), RunProfile::Consult).is_ok());
        assert_eq!(
            authorize(&host(AgentProfile::Consult), RunProfile::Act)
                .unwrap_err()
                .code,
            "profile_denied"
        );
        assert!(authorize(&host(AgentProfile::Act), RunProfile::Consult).is_ok());
        // changing a machine waits for KalangoOS's approval screen: `act` is refused even where the profile is agir
        assert_eq!(
            authorize(&host(AgentProfile::Act), RunProfile::Act)
                .unwrap_err()
                .code,
            "profile_denied"
        );
        let r = run(
            &file(AgentProfile::Act),
            "web",
            RunProfile::Act,
            "hostname",
            Duration::from_secs(5),
            100,
        );
        assert!(!r.ok && r.exit_code.is_none() && r.error.unwrap().code == "profile_denied");
        let r = run(
            &file(AgentProfile::Consult),
            "web",
            RunProfile::Act,
            "uptime",
            Duration::from_secs(5),
            100,
        );
        assert!(!r.ok && r.error.unwrap().code == "profile_denied");
        let r = run(
            &file(AgentProfile::None),
            "web",
            RunProfile::Consult,
            "uptime",
            Duration::from_secs(5),
            100,
        );
        assert_eq!(r.error.unwrap().code, "profile_denied");
        let r = run(
            &file(AgentProfile::Act),
            "nope",
            RunProfile::Consult,
            "uptime",
            Duration::from_secs(5),
            100,
        );
        assert_eq!(r.error.unwrap().code, "unknown_machine");
    }

    #[test]
    fn consult_commands_have_no_shell_syntax() {
        for ok in [
            "uptime",
            "df -h",
            "systemctl status nginx.service",
            "journalctl -u nginx -n 50 --no-pager",
        ] {
            assert!(check_command(ok, RunProfile::Consult).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "   ",
            "uptime; reboot",
            "uptime && reboot",
            "uptime | sh",
            "uptime > /etc/x",
            "cat < /etc/passwd",
            "echo $(id)",
            "echo `id`",
            "echo ${HOME}",
            "ls *",
            "ls ?",
            "ls [a]",
            "ls 'x'",
            "ls \"x\"",
            "ls \\x",
            "ls ~",
            "a\nb",
            "a\rb",
            "a\0b",
            "uptime\x1b[2J",
            "ls é",
            "ls \u{202e}",
            "ls \u{ff1b}x",
            "-o ProxyCommand=x",
            " uptime",
            "ls !x",
            "ls #",
            "ls a=b",
            "ls %",
            "a{b,c}",
        ] {
            assert!(
                check_command(bad, RunProfile::Consult).is_err(),
                "{bad:?} should be refused"
            );
        }
        assert!(check_command(&"a".repeat(MAX_COMMAND_LEN + 1), RunProfile::Consult).is_err());
    }

    #[test]
    fn consult_refuses_everything_outside_the_read_only_allowlist() {
        for bad in [
            "rm -rf /tmp/x",
            "find / -delete",
            "systemctl restart nginx",
            "curl http://198.51.100.7/x",
            "sh",
            "touch /tmp/x",
            "kill 1",
            "cat /etc/shadow",
            "ls -la -- -rf",
            "journalctl -u nginx -n 5 --vacuum-time 1s",
        ] {
            let e = check_command(bad, RunProfile::Consult).unwrap_err();
            assert_eq!(e.code, "profile_denied", "{bad}");
        }
        let r = run(
            &file(AgentProfile::Consult),
            "web",
            RunProfile::Consult,
            "rm -rf /tmp/x",
            Duration::from_secs(5),
            100,
        );
        assert_eq!(r.error.unwrap().code, "profile_denied");
        // the allowlist is the consult gate; an `act` line is refused earlier, by `authorize`
        assert!(check_command("rm -rf /tmp/x", RunProfile::Act).is_ok());
    }

    #[test]
    fn act_commands_allow_syntax_but_not_control_characters() {
        assert!(check_command("systemctl restart nginx", RunProfile::Act).is_ok());
        assert!(check_command("echo 'a b'", RunProfile::Act).is_ok());
        for bad in ["", "ls\nreboot", "ls\0", "ls\x1b[1m", "-oProxyCommand=x"] {
            assert!(check_command(bad, RunProfile::Act).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn machines_list_has_no_secrets() {
        let mut f = file(AgentProfile::Consult);
        f.identities[0].public_key = "ssh-ed25519 AAAA-public".into();
        f.identities[0].fingerprint = "SHA256:abc".into();
        let known = openssh::parse_known_hosts("[192.0.2.10]:2222 ssh-ed25519 AAAA\n");
        let v = machines(&f, &known);
        let m = &v["machines"][0];
        let mut keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "fingerprint_known",
                "group",
                "host",
                "id",
                "name",
                "port",
                "profile",
                "user"
            ]
        );
        assert_eq!(m["fingerprint_known"], true);
        assert_eq!(m["profile"], "consultar");
        assert_eq!(m["user"], "ops");
        let text = v.to_string();
        for forbidden in ["AAAA-public", "SHA256", "k1", "identity", "password"] {
            assert!(!text.contains(forbidden), "{forbidden} leaked");
        }
        assert_eq!(machines(&f, &[])["machines"][0]["fingerprint_known"], false);
    }

    #[test]
    fn unusual_machines_are_refused() {
        for (addr, user) in [
            ("-oProxyCommand=x", "ops"),
            ("a b", "ops"),
            ("host", "-oFoo"),
            ("host", "a;b"),
            ("", "ops"),
        ] {
            let mut f = file(AgentProfile::Act);
            f.hosts[0].address = addr.into();
            f.hosts[0].own.user = Some(user.into());
            let h = f.hosts[0].clone();
            assert_eq!(
                prepare(&f, &h, "uptime", 5).map(|_| ()).unwrap_err().code,
                "bad_machine",
                "{addr:?} {user:?}"
            );
        }
        let mut f = file(AgentProfile::Act);
        f.hosts[0].own.forward_agent = Some(true);
        let h = f.hosts[0].clone();
        assert_eq!(
            prepare(&f, &h, "uptime", 5).map(|_| ()).unwrap_err().code,
            "bad_machine"
        );
        let mut f = file(AgentProfile::Act);
        f.hosts[0].own.identity = None;
        let h = f.hosts[0].clone();
        assert_eq!(
            prepare(&f, &h, "uptime", 5).map(|_| ()).unwrap_err().code,
            "no_identity"
        );
        let mut f = file(AgentProfile::Act);
        f.identities[0].kind = IdentityKind::VaultPassword;
        let h = f.hosts[0].clone();
        assert_eq!(
            prepare(&f, &h, "uptime", 5).map(|_| ()).unwrap_err().code,
            "unsupported_identity"
        );
    }

    fn sh(script: &str) -> Child {
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    /// `ssh` (and a jump's ProxyCommand ssh) is found by name: only in the system folders, never in /usr/local/bin
    /// or a folder of the person, and nothing else of this process's environment goes along.
    #[test]
    fn ssh_runs_with_the_system_path_only() {
        use std::os::unix::fs::MetadataExt;
        for d in SSH_PATH.split(':') {
            assert!(
                d.starts_with('/') && !d.starts_with("/usr/local") && !d.contains("/home/"),
                "{d}"
            );
            let m = std::fs::metadata(d).unwrap();
            assert!(
                m.uid() == 0 && m.mode() & 0o022 == 0,
                "{d} must be root's and writable by nobody else"
            );
        }
        let script = r#"printf '%s|%s|%s' "$PATH" "${HOME-unset}" "$(command -v ssh)""#;
        let prepared = Prepared {
            argv: vec!["sh".into(), "-c".into(), script.into()],
            key_files: Vec::new(),
            agent_socket: false,
        };
        let c = capture(
            ssh_command(&prepared).spawn().unwrap(),
            Duration::from_secs(10),
            4096,
        );
        let out = sanitize(&c.stdout);
        let parts: Vec<&str> = out.split('|').collect();
        let [path, home, ssh] = parts[..] else {
            panic!("{out:?}")
        };
        assert_eq!((path, home), ("/usr/bin:/bin", "unset"), "{out:?}");
        assert!(
            ssh.is_empty()
                || SSH_PATH
                    .split(':')
                    .any(|d| std::path::Path::new(ssh).parent() == Some(std::path::Path::new(d))),
            "{out:?}"
        );
    }

    #[test]
    fn output_is_capped_and_the_process_killed() {
        let started = Instant::now();
        let c = capture(
            sh("yes aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Duration::from_secs(20),
            1000,
        );
        assert!(c.truncated && !c.timed_out);
        assert_eq!(c.stdout.len() + c.stderr.len(), 1000);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stderr_counts_against_the_same_cap() {
        let c = capture(sh("yes bbbbbbbbbb >&2"), Duration::from_secs(20), 500);
        assert!(c.truncated);
        assert_eq!(c.stdout.len() + c.stderr.len(), 500);
    }

    #[test]
    fn a_slow_command_is_killed_at_the_deadline() {
        let started = Instant::now();
        let c = capture(sh("sleep 30; echo late"), Duration::from_millis(400), 1000);
        assert!(c.timed_out && c.status.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(c.stdout.is_empty());
    }

    #[test]
    fn a_background_child_does_not_hold_the_pipes_open() {
        let started = Instant::now();
        let c = capture(sh("sleep 30 & echo done"), Duration::from_secs(10), 1000);
        assert_eq!(c.status, Some(0));
        assert_eq!(String::from_utf8_lossy(&c.stdout).trim(), "done");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn exit_code_and_both_streams_are_returned() {
        let c = capture(
            sh("echo out; echo err >&2; exit 3"),
            Duration::from_secs(10),
            1000,
        );
        assert_eq!(
            (c.status, c.truncated, c.timed_out),
            (Some(3), false, false)
        );
        assert_eq!(sanitize(&c.stdout), "out\n");
        assert_eq!(sanitize(&c.stderr), "err\n");
    }

    #[test]
    fn output_loses_terminal_control_sequences() {
        assert_eq!(
            sanitize(b"a\x1b[31mred\x1b[0m\tb\nc\x07\x00"),
            "a[31mred[0m\tb\nc"
        );
        assert_eq!(sanitize(&[0xff, b'x']), "\u{fffd}x");
    }

    #[test]
    fn ssh_failures_are_classified() {
        assert_eq!(
            classify("Host key verification failed.").code,
            "host_key_changed"
        );
        assert_eq!(
            classify("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@").code,
            "host_key_changed"
        );
        assert_eq!(
            classify("x@y: Permission denied (publickey).").code,
            "auth_failed"
        );
        assert_eq!(
            classify("ssh: connect to host y port 22: Connection refused").code,
            "unreachable"
        );
        assert_eq!(classify("boom").code, "ssh_error");
    }
}
