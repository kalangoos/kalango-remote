//! The read-only command allowlist for agents' `consult` calls. An ALLOWLIST of command shapes, not a
//! deny-list: a command is accepted only when it parses into one of the shapes below, word by word.
//!
//! This file is byte-for-byte the same as `crates/kalangod/src/tools/suporte_remoto_allowlist.rs` in the
//! KalangoOS repository (it uses only `std`), and both run the same `allowlist-cases.json`; a test in
//! KalangoOS compares the two files when `KALANGO_REMOTE_REPO` points at this repository. Change both.
//!
//! What it does not do: it cannot know what a path is on the other machine (a symlink under /var/log can
//! point anywhere). The server-side option is a restricted user or an SSH forced command
//! (docs/SUPORTE-REMOTO.md).

/// Longest N accepted for `-n N`.
pub const MAX_LINES: u32 = 500;

const FORBIDDEN_CHARS: &str = ";&|<>$`\\\"'(){}[]*?!#~%^=,:\n\r\t\0";

/// `Ok(())` when `cmd` is one of the allowed shapes; otherwise why not (a short English reason).
pub fn check(cmd: &str) -> Result<(), String> {
    if cmd.is_empty() || cmd.len() > 512 {
        return Err("empty or too long".into());
    }
    if !cmd.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err("only printable ASCII is allowed".into());
    }
    if let Some(c) = cmd.chars().find(|c| FORBIDDEN_CHARS.contains(*c)) {
        return Err(format!("character {c:?} is not allowed"));
    }
    if cmd.starts_with(' ') || cmd.ends_with(' ') || cmd.contains("  ") {
        return Err("words must be separated by single spaces".into());
    }
    let words: Vec<&str> = cmd.split(' ').collect();
    let args = &words[1..];
    let ok = match words[0] {
        "uptime" | "lsblk" | "hostname" | "whoami" | "id" | "date" => args.is_empty(),
        "df" => matches!(args, [] | ["-h"] | ["-hT"] | ["-i"]),
        "free" => matches!(args, [] | ["-m"] | ["-h"]),
        "uname" => matches!(args, ["-a"] | ["-r"] | []),
        "ip" => matches!(args, ["-br", "addr"] | ["-br", "link"]),
        "ss" => matches!(args, ["-tulpn"] | ["-tuln"]),
        "cat" => matches!(args, ["/etc/os-release"] | ["/etc/hostname"]),
        "apt" => matches!(args, ["list", "--upgradable"]),
        "systemctl" => systemctl(args),
        "journalctl" => journalctl(args),
        "du" => matches!(args, ["-sh", p] if du_path_ok(p)),
        "ls" => ls(args),
        "tail" => matches!(args, ["-n", n, f] if lines_ok(n) && log_file_ok(f)),
        _ => return Err("the command is not in the read-only allowlist".into()),
    };
    if ok {
        Ok(())
    } else {
        Err(format!("the arguments of {} are not in the read-only allowlist", words[0]))
    }
}

/// The services whose journal and status an agent may READ: common maintenance services, without the ones that log other
/// programs' command lines or login sessions (`cron`/`crond` log the commands of every job, `rsyslog` relays everyone's
/// lines). `ssh`, `sshd`, `systemd-logind`, `sudo`, `auditd` and session scopes are not in it. Nor, as for `tail`, the
/// services whose journal and status carry people's data: database statements and the passwords in them (`postgresql`,
/// `mysql`, `mariadb`, `mongod`), the documents and users of the print queue (`cups`), the users, failed logins and file
/// names of the shares (`smbd`, `nmbd`).
pub const LOG_SERVICES: &[&str] = &[
    "nginx",
    "apache2",
    "httpd",
    "caddy",
    "php-fpm",
    "redis-server",
    "redis",
    "memcached",
    "docker",
    "containerd",
    "bluetooth",
    "unattended-upgrades",
    "chrony",
    "ntp",
];

fn unit_in(list: &[&str], u: &str) -> bool {
    list.contains(&u.strip_suffix(".service").unwrap_or(u))
}

/// `NAME` or `NAME.service` of one of `LOG_SERVICES` (to read).
pub fn log_service_ok(u: &str) -> bool {
    unit_in(LOG_SERVICES, u)
}

fn unit_ok(u: &str) -> bool {
    !u.is_empty()
        && u.len() <= 64
        && !u.starts_with(['-', '.'])
        && u.chars().all(|c| c.is_ascii_alphanumeric() || "_.@-".contains(c))
        && !u.contains("..")
}

fn lines_ok(n: &str) -> bool {
    n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok_and(|v| (1..=MAX_LINES).contains(&v))
}

fn systemctl(args: &[&str]) -> bool {
    match args {
        // (is-active and is-enabled print one word, no log lines: any unit)
        ["is-active" | "is-enabled", u] => unit_ok(u),
        // (`status` prints the last lines of the unit's journal: only the closed list of services)
        ["status", u] | ["status", u, "--no-pager"] => log_service_ok(u),
        ["--failed", "--no-pager"] | ["list-units", "--failed", "--no-pager"] => true,
        _ => false,
    }
}

fn journalctl(args: &[&str]) -> bool {
    let (mut unit, mut lines, mut pager, mut prio) = (false, false, false, false);
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-u" if !unit && args.get(i + 1).is_some_and(|u| log_service_ok(u)) => {
                unit = true;
                i += 2;
            }
            "-n" if !lines && args.get(i + 1).is_some_and(|n| lines_ok(n)) => {
                lines = true;
                i += 2;
            }
            "-p" if !prio && args.get(i + 1).is_some_and(|p| ["emerg", "alert", "crit", "err", "warning", "notice", "info", "debug"].contains(p)) => {
                prio = true;
                i += 2;
            }
            "--no-pager" if !pager => {
                pager = true;
                i += 1;
            }
            _ => return false,
        }
    }
    // a unit is required: the whole journal holds what other programs logged, secrets typed on a command line included
    unit && lines
}

fn ls(args: &[&str]) -> bool {
    let (flags, path) = match args {
        [] => return true,
        [f] if f.starts_with('-') => (*f, None),
        [f, p] if f.starts_with('-') => (*f, Some(*p)),
        [p] => ("", Some(*p)),
        _ => return false,
    };
    let flags_ok = flags.is_empty() || ["-l", "-a", "-la", "-al", "-lh", "-lah", "-alh", "-1"].contains(&flags);
    flags_ok && path.is_none_or(path_ok)
}

/// `du` walks a whole tree: not the root, `/dev` or `/sys` (huge, and the walk itself is the cost).
fn du_path_ok(p: &str) -> bool {
    let first = p.trim_start_matches('/').split('/').next().unwrap_or("");
    path_ok(p) && !first.is_empty() && !matches!(first, "dev" | "sys")
}

/// An absolute, already normalised path that is not one of the places that hold secrets.
pub fn path_ok(p: &str) -> bool {
    if !p.starts_with('/') || p.len() > 200 || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b)) {
        return false;
    }
    if p == "/" {
        return true;
    }
    let parts: Vec<&str> = p[1..].trim_end_matches('/').split('/').collect();
    if parts.iter().any(|c| c.is_empty() || *c == "." || *c == ".." || c.starts_with('-')) {
        return false;
    }
    let lower: Vec<String> = parts.iter().map(|c| c.to_ascii_lowercase()).collect();
    let secret_dir = |c: &str| {
        matches!(
            c,
            ".ssh"
                | ".gnupg"
                | ".aws"
                | ".kube"
                | ".docker"
                | ".config"
                | "secrets"
                | "private"
                | ".password-store"
                | "keyrings"
                | ".gnome2"
                | "gnome-keyring"
                | ".mozilla"
                | ".thunderbird"
        )
    };
    let secret_file = |c: &str| {
        c.starts_with("id_")
            || c.starts_with(".env")
            || c.starts_with("shadow")
            || c.starts_with("gshadow")
            || c.starts_with("sudoers")
            || c.starts_with("ssh_host_")
            || c.starts_with("authorized_keys")
            || [".netrc", ".pgpass", ".bash_history", ".zsh_history", ".git-credentials", ".npmrc", ".pypirc"].contains(&c)
            || [".key", ".pem", ".p12", ".pfx", ".kdbx", ".gpg", ".asc"].iter().any(|e| c.ends_with(e))
    };
    if lower.iter().any(|c| secret_dir(c) || secret_file(c)) {
        return false;
    }
    match lower[0].as_str() {
        "root" | "proc" | "boot" => false,
        "etc" => {
            !matches!(
                lower.get(1).map(String::as_str),
                Some("ssh" | "ssl" | "sudoers.d" | "polkit-1" | "security" | "letsencrypt" | "wireguard" | "openvpn" | "krb5.keytab")
            ) && !(lower.get(1).map(String::as_str) == Some("networkmanager") && lower.get(2).map(String::as_str) == Some("system-connections"))
        }
        "var" => {
            !matches!(lower.get(1).map(String::as_str), Some("lib") if matches!(lower.get(2).map(String::as_str), Some("docker" | "kubelet" | "private" | "secrets" | "mysql" | "mariadb" | "postgresql" | "redis" | "mongodb")))
                && !(lower.get(1).map(String::as_str) == Some("spool") && lower.get(2).map(String::as_str) == Some("cron"))
        }
        _ => true,
    }
}

/// Logs of logins and of what people type (usernames with passwords by mistake, sudo lines, audit records).
fn log_holds_secrets(f: &str) -> bool {
    let lower = f.to_ascii_lowercase();
    lower.split('/').any(|c| {
        [
            "auth.log",
            "secure",
            "btmp",
            "wtmp",
            "lastlog",
            "faillog",
            "sudo.log",
            "audit",
            "keyrings",
            "syslog",
            "messages",
            "daemon.log",
            "user.log",
            "kern.log",
            "debug",
        ]
        .iter()
        .any(|n| c == *n || (c.starts_with(n) && c[n.len()..].starts_with(['.', '-'])))
    })
}

/// The log files `tail` may read, by folder: only files that record the service's own errors and nothing about people. Not
/// listed on purpose: `nginx/access.log` (client addresses and URLs with tokens), `samba/` (user names and failed logins),
/// `apt/history.log` (the command line of whoever installed), `postgresql/`, `mysql/` and `mariadb/` (failed statements,
/// passwords in them: the same services whose journal is not read), `cups/`, `mongodb/`, `chrony/`. A rotated copy
/// (`error.log.1`) is the same file.
const LOG_FILES: &[(&str, &[&str])] = &[
    ("nginx", &["error.log"]),
    ("apache2", &["error.log"]),
    ("httpd", &["error_log"]),
    ("redis", &["redis-server.log"]),
    ("unattended-upgrades", &["unattended-upgrades.log"]),
    ("apt", &["term.log"]),
];

fn log_file_ok(f: &str) -> bool {
    if !path_ok(f) || f.ends_with('/') || log_holds_secrets(f) {
        return false;
    }
    let lower = f.to_ascii_lowercase();
    if lower.contains(".journal") || lower.contains("/journal/") {
        return false;
    }
    match f.strip_prefix("/var/log/").map(|r| r.split('/').collect::<Vec<_>>()).as_deref() {
        Some([dir, file]) => {
            // (`error.log` or its rotated copy `error.log.1`)
            let name = file.rsplit_once('.').filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map_or(*file, |(base, _)| base);
            LOG_FILES.iter().any(|(d, names)| d == dir && names.contains(&name))
        }
        Some(["dpkg.log"]) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Cases {
        allowed: Vec<String>,
        denied: Vec<String>,
    }

    #[test]
    fn shared_cases() {
        let c: Cases = serde_json::from_str(include_str!("allowlist-cases.json")).unwrap();
        for a in &c.allowed {
            assert!(check(a).is_ok(), "{a:?} should be allowed: {:?}", check(a));
        }
        for d in &c.denied {
            assert!(check(d).is_err(), "{d:?} should be denied");
        }
        assert!(c.allowed.len() >= 30 && c.denied.len() >= 120);
    }

    #[test]
    fn services_whose_logs_hold_peoples_data_are_not_read() {
        for s in ["postgresql", "mysql", "mariadb", "mongod", "cups", "smbd", "nmbd"] {
            assert!(!log_service_ok(s) && !log_service_ok(&format!("{s}.service")), "{s}");
            for d in [
                format!("journalctl -u {s} -n 50 --no-pager"),
                format!("journalctl -u {s}.service -n 5"),
                format!("journalctl -n 30 -u {s} -p warning"),
                format!("systemctl status {s}"),
                format!("systemctl status {s}.service --no-pager"),
            ] {
                assert!(check(&d).is_err(), "{d} should be denied");
            }
        }
        // nor their log files, for `tail`
        for dir in ["postgresql", "mysql", "mariadb", "mongodb", "cups", "samba"] {
            assert!(!LOG_FILES.iter().any(|(d, _)| *d == dir), "{dir} is in LOG_FILES");
            for f in ["error.log", "error.log.1", "mysql.log", "postgresql-16-main.log", "mongod.log", "error_log", "log.smbd"] {
                assert!(check(&format!("tail -n 5 /var/log/{dir}/{f}")).is_err(), "{dir}/{f} should be denied");
            }
        }
        // the maintenance services are still read
        assert!(check("journalctl -u nginx -n 50 --no-pager").is_ok() && check("systemctl status redis-server").is_ok());
        assert!(check("tail -n 5 /var/log/nginx/error.log").is_ok());
    }

    #[test]
    fn the_review_bypasses_are_denied() {
        for d in [
            "rm -rf /tmp/x",
            "find / -delete",
            "systemctl restart nginx",
            "curl http://198.51.100.7/x",
            "wget http://198.51.100.7/x",
            "sh",
            "bash -c id",
            "sudo uptime",
            "python3 -c 1",
            "dd if=/dev/zero of=/dev/sda",
            "kill 1",
            "reboot",
            "shutdown now",
            "chmod 777 /etc",
            "mv a b",
            "cp a b",
            "touch /tmp/x",
            "tee /tmp/x",
            "env",
            "nc -l 1234",
            "apt install x",
            "apt upgrade",
            "systemctl stop sshd",
            "journalctl -u x -n 5 --vacuum-size=1K",
            "tail -f /var/log/syslog",
        ] {
            assert!(check(d).is_err(), "{d}");
        }
    }
}
