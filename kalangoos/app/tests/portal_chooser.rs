//! `kalango-remote --choose-file`, and the app's side that runs it, against a stand-in portal on a private bus (never
//! the session's). The stand-in identifies the caller the way xdg-desktop-portal does, by opening /proc/<pid>/root,
//! which a non-dumpable process keeps closed: the helper only gets an answer if it runs before the app's
//! `harden_self`. When the call arrives, while the caller is still dumpable, it also tries to open the caller's stdout
//! and stderr for writing, as another process of the person could: where the app started the helper that must fail
//! (sockets); and it checks that the helper did not get a file the test holds open. It answers only once the caller
//! has made itself non-dumpable.

// the app's side, as the app has it (a binary crate has no library to link)
#[allow(dead_code)]
#[path = "../src/portal_chooser.rs"]
mod portal_chooser;

use gio::{glib, prelude::*};
use portal_chooser::ChooserError;
use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    io::{BufRead, BufReader, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const FILE_CHOOSER_XML: &str = r#"<node><interface name="org.freedesktop.portal.FileChooser"><method name="OpenFile">
<arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/>
</method></interface></node>"#;
/// A bus with nothing to activate and nothing of the session around it: a socket in the test's folder, open policy.
const BUS_CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir=DIR</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#;

/// A process this test started, killed when the test ends however it ends.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A private bus and the folders the helper runs with.
struct Session {
    _daemon: Owned,
    address: String,
    dir: PathBuf,
    home: PathBuf,
    runtime: PathBuf,
}

impl Session {
    /// Fails the test when there is no dbus-daemon to run the private bus: a test that cannot run is not a pass.
    fn start(name: &str) -> Session {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("pc-{name}-{}", std::process::id()));
        let (home, runtime) = (dir.join("home"), dir.join("run"));
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();
        let config = dir.join("bus.conf");
        std::fs::write(&config, BUS_CONFIG.replace("DIR", &dir.display().to_string())).unwrap();
        let mut daemon = match Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--print-address=1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(d) => Owned(d),
            Err(e) => panic!("these tests need dbus-daemon (the dbus-daemon package) for a private session bus: {e}"),
        };
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut address).unwrap();
        assert!(!address.trim().is_empty(), "dbus-daemon printed no address");
        Session { _daemon: daemon, address: address.trim().to_owned(), dir, home, runtime }
    }

    /// Everything the helper's environment holds here.
    fn env(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = vec![
            ("DBUS_SESSION_BUS_ADDRESS".into(), self.address.clone().into()),
            ("XDG_RUNTIME_DIR".into(), self.runtime.clone().into()),
            ("HOME".into(), self.home.clone().into()),
        ];
        // only for loading the binary where gtk4-layer-shell lives outside the system's paths (kalangoos/scripts/env.sh)
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            env.push(("LD_LIBRARY_PATH".into(), path));
        }
        env
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Copy)]
enum Answer {
    Respond(u32),
    /// leave the bus without answering
    Leave,
    /// keep the request open, as a chooser the person has not answered yet
    Hold,
}

/// What the stand-in saw: how many requests, what was wrong with them, whether the caller's stdout and stderr could be
/// opened for writing when its request arrived (they can where the test hands the helper pipes; not where the app
/// starts it), how many requests it holds open, and the callers' process ids.
#[derive(Clone, Debug, Default)]
struct Seen {
    calls: u32,
    problems: Vec<String>,
    stdout_reopened: bool,
    stderr_reopened: bool,
    held: u32,
    pids: Vec<u32>,
}

struct Pending {
    sender: String,
    pid: u32,
    request: String,
    answer: Answer,
}

/// org.freedesktop.portal.Desktop with a FileChooser, on the private bus. It answers the requests in turn with
/// `answers`, and checks that no caller holds `marker`, a file the app's side must not pass on to the helper.
struct FakePortal {
    conn: gio::DBusConnection,
    uri: String,
    seen: Rc<RefCell<Seen>>,
    pending: Rc<RefCell<Option<Pending>>>,
}

impl FakePortal {
    fn start(address: &str, answers: &[Answer], chosen: &Path, marker: Option<&Path>) -> FakePortal {
        let conn = gio::DBusConnection::for_address_sync(
            address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            gio::Cancellable::NONE,
        )
        .unwrap();
        let iface = gio::DBusNodeInfo::for_xml(FILE_CHOOSER_XML).unwrap().lookup_interface("org.freedesktop.portal.FileChooser").unwrap();
        let (seen, pending) = (Rc::new(RefCell::new(Seen::default())), Rc::new(RefCell::new(None)));
        let (s, p) = (Rc::clone(&seen), Rc::clone(&pending));
        let answers = answers.to_vec();
        let marker = marker.map(|m| std::fs::canonicalize(m).unwrap());
        conn.register_object(PORTAL_PATH, &iface)
            .method_call(move |conn, sender, _, _, _, params, invocation| {
                s.borrow_mut().calls += 1;
                let call = s.borrow().calls as usize - 1;
                let sender = sender.unwrap_or_default().to_owned();
                let pid = bus_call(&conn, "GetConnectionUnixProcessID", &(sender.as_str(),).to_variant());
                s.borrow_mut().pids.push(pid);
                // what another process of the person could do while the caller is dumpable
                let reopened = |fd| std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/{pid}/fd/{fd}")).is_ok();
                s.borrow_mut().stdout_reopened = reopened(1);
                s.borrow_mut().stderr_reopened = reopened(2);
                if let Some(marker) = &marker {
                    match holding(pid, marker) {
                        Ok(None) => {}
                        Ok(Some(fd)) => s.borrow_mut().problems.push(format!("the helper got {} as its fd {fd}", marker.display())),
                        Err(e) => s.borrow_mut().problems.push(format!("the helper's descriptors: {e}")),
                    }
                }
                // what xdg-desktop-portal does first with any caller
                if let Err(e) = std::fs::File::open(format!("/proc/{pid}/root")) {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        let msg = format!("Portal operation not allowed: Unable to open /proc/{pid}/root");
                        return invocation.return_dbus_error("org.freedesktop.DBus.Error.AccessDenied", &msg);
                    }
                    panic!("/proc/{pid}/root: {e}");
                }
                let Some(&answer) = answers.get(call) else {
                    s.borrow_mut().problems.push(format!("request {} was not expected", call + 1));
                    return invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", "no answer for this request");
                };
                let token: String = glib::VariantDict::new(Some(&params.child_value(2))).lookup("handle_token").unwrap().unwrap();
                let request = format!("{PORTAL_PATH}/request/{}/{token}", sender.trim_start_matches(':').replace('.', "_"));
                invocation.return_value(Some(&(glib::variant::ObjectPath::try_from(request.as_str()).unwrap(),).to_variant()));
                *p.borrow_mut() = Some(Pending { sender, pid, request, answer });
            })
            .build()
            .unwrap();
        assert_eq!(bus_call(&conn, "RequestName", &(PORTAL, 4u32).to_variant()), 1, "could not own {PORTAL} on the private bus");
        FakePortal { conn, uri: glib::filename_to_uri(chosen, None).unwrap().to_string(), seen, pending }
    }

    /// Answers the open request once the caller is non-dumpable (its /proc/<pid>/fd gives EACCES); `drive`'s deadline
    /// ends a test whose caller never gets there.
    fn tick(&self) {
        let Some(p) = self.pending.borrow_mut().take() else { return };
        let fd = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/{}/fd/1", p.pid));
        if !fd.is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
            *self.pending.borrow_mut() = Some(p);
            return;
        }
        match p.answer {
            Answer::Respond(code) => self.respond(&p, code),
            Answer::Leave => {
                bus_call(&self.conn, "ReleaseName", &(PORTAL,).to_variant());
            }
            Answer::Hold => self.seen.borrow_mut().held += 1,
        }
    }

    fn respond(&self, p: &Pending, code: u32) {
        let results = glib::VariantDict::new(None);
        if code == 0 {
            results.insert_value("uris", &vec![self.uri.clone()].to_variant());
        }
        let answer = glib::Variant::tuple_from_iter([code.to_variant(), results.end()]);
        self.conn.emit_signal(Some(&p.sender), &p.request, "org.freedesktop.portal.Request", "Response", Some(&answer)).unwrap();
    }

    fn seen(&self) -> Seen {
        self.seen.borrow().clone()
    }
}

/// The descriptor of process `pid` that is open on `file`, if any.
fn holding(pid: u32, file: &Path) -> std::io::Result<Option<String>> {
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        let fd = fd?;
        if std::fs::read_link(fd.path()).is_ok_and(|to| to == file) {
            return Ok(Some(fd.file_name().to_string_lossy().into_owned()));
        }
    }
    Ok(None)
}

/// A method of the bus itself that answers one `u`.
fn bus_call(conn: &gio::DBusConnection, method: &str, args: &glib::Variant) -> u32 {
    conn.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        method,
        Some(args),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
    )
    .unwrap()
    .get::<(u32,)>()
    .unwrap()
    .0
}

/// Runs the main context the stand-in answers on until `done`, for at most a minute.
fn drive(ctx: &glib::MainContext, portal: &FakePortal, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        while ctx.iteration(false) {}
        portal.tick();
        let waiting = if portal.pending.borrow().is_some() { ": a request still waits for its caller to make itself non-dumpable" } else { "" };
        assert!(Instant::now() < deadline, "the chooser did not finish{waiting}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    seen: Seen,
    chosen: PathBuf,
}

/// Runs `kalango-remote --choose-file` with nothing but the private bus around it.
fn run_helper(name: &str, answer: Answer) -> Run {
    let session = Session::start(name);
    let chosen = session.home.join(".ssh/id_teste");
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| {
        let portal = FakePortal::start(&session.address, &[answer], &chosen, None);
        let mut helper = Owned(
            Command::new(env!("CARGO_BIN_EXE_kalango-remote"))
                .args([OsStr::new("--choose-file"), OsStr::new("Importar chave existente"), session.home.join(".ssh").as_os_str()])
                .env_clear()
                .envs(session.env())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        drive(&ctx, &portal, || helper.0.try_wait().unwrap().is_some());
        let (mut stdout, mut stderr) = (String::new(), String::new());
        helper.0.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        helper.0.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        eprint!("{stderr}");
        Run { code: helper.0.wait().unwrap().code(), stdout, stderr, seen: portal.seen(), chosen: chosen.clone() }
    })
    .unwrap()
}

#[test]
fn the_chosen_file_comes_out_on_stdout() {
    let run = run_helper("chosen", Answer::Respond(0));
    assert_eq!((run.code, run.stdout), (Some(0), format!("{}\n", run.chosen.display())));
    assert_eq!((run.seen.calls, run.seen.problems), (1, vec![]));
}

#[test]
fn a_cancel_exits_1_without_a_path() {
    let run = run_helper("cancel", Answer::Respond(1));
    assert_eq!((run.code, run.stdout.as_str(), run.stderr.as_str()), (Some(1), "", ""));
    assert_eq!((run.seen.calls, run.seen.problems), (1, vec![]));
}

#[test]
fn a_failed_chooser_exits_2_with_why() {
    let run = run_helper("failed", Answer::Respond(2));
    assert_eq!((run.code, run.stdout.as_str()), (Some(2), ""), "{}", run.stderr);
    assert!(run.stderr.contains("code 2"), "{}", run.stderr);
    assert_eq!((run.seen.calls, run.seen.problems), (1, vec![]));
}

#[test]
fn a_portal_that_leaves_ends_the_wait() {
    let run = run_helper("leave", Answer::Leave);
    assert_eq!((run.code, run.stdout.as_str()), (Some(2), ""), "{}", run.stderr);
    assert!(run.stderr.contains("the portal left the session bus"), "{}", run.stderr);
    assert_eq!((run.seen.calls, run.seen.problems), (1, vec![]));
}

/// A file the test process holds open without close-on-exec, as anything in the app might: the helper must not get it.
struct Marker {
    path: PathBuf,
    _file: std::fs::File,
}

fn marker(session: &Session) -> Marker {
    let path = session.dir.join("marker");
    std::fs::write(&path, b"").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    // SAFETY: clears close-on-exec on a descriptor this test owns.
    assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) }, 0);
    Marker { path, _file: file }
}

/// Opens `chooser` as the page does, with the test's program and bus.
fn open(chooser: &portal_chooser::Chooser, session: &Session, done: impl FnOnce(Result<Option<PathBuf>, ChooserError>) + 'static) {
    let exe = Path::new(env!("CARGO_BIN_EXE_kalango-remote"));
    chooser.open_with(exe, session.env().into_iter(), "Importar chave existente", &session.home.join(".ssh"), done).unwrap();
}

/// The app's side: opens a chooser as the page does, with a stray descriptor around, and returns what it answers.
fn run_app(name: &str, answer: Answer) -> (Result<Option<PathBuf>, ChooserError>, Seen, PathBuf) {
    run_app_choosing(name, answer, "id_teste")
}

/// [`run_app`] where the person chooses `file` in ~/.ssh.
fn run_app_choosing(name: &str, answer: Answer, file: &str) -> (Result<Option<PathBuf>, ChooserError>, Seen, PathBuf) {
    let session = Session::start(name);
    let marker = marker(&session);
    let chosen = session.home.join(".ssh").join(file);
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| {
        let portal = FakePortal::start(&session.address, &[answer], &chosen, Some(&marker.path));
        let got = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&got);
        let chooser = portal_chooser::Chooser::default();
        open(&chooser, &session, move |a| *slot.borrow_mut() = Some(a));
        drive(&ctx, &portal, || got.borrow().is_some());
        (got.take().unwrap(), portal.seen(), chosen.clone())
    })
    .unwrap()
}

#[test]
fn the_app_gets_the_chosen_path_through_the_helper() {
    let (got, seen, chosen) = run_app("app-chosen", Answer::Respond(0));
    assert_eq!(got, Ok(Some(chosen)));
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

#[test]
fn the_app_takes_a_cancel_as_no_file() {
    let (got, seen, _) = run_app("app-cancel", Answer::Respond(1));
    assert_eq!(got, Ok(None));
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

#[test]
fn the_app_takes_a_failed_chooser_as_an_error() {
    let (got, seen, _) = run_app("app-failed", Answer::Respond(2));
    assert!(matches!(&got, Err(ChooserError::Failed(e)) if e.contains("code 2")), "{got:?}");
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

#[test]
fn the_app_hears_of_a_portal_that_leaves() {
    let (got, seen, _) = run_app("app-leave", Answer::Leave);
    assert!(matches!(&got, Err(ChooserError::Failed(e)) if e.contains("the portal left the session bus")), "{got:?}");
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

/// A file the app cannot take (here, a name with a line break) is the person's choice, not a failed chooser.
#[test]
fn the_app_tells_an_unusable_choice_from_a_failure() {
    let (got, seen, _) = run_app_choosing("app-unusable", Answer::Respond(0), "id\nteste");
    assert!(matches!(&got, Err(ChooserError::Unusable(e)) if e.contains("line break")), "{got:?}");
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

/// `Chooser::close()`, which the main window's close handler calls, while the chooser is open: the chooser closes, its
/// helper is gone, and nobody hears of it.
#[test]
fn closing_ends_the_open_chooser() {
    let session = Session::start("app-closing");
    let marker = marker(&session);
    let ctx = glib::MainContext::new();
    let (first, seen) = ctx
        .with_thread_default(|| {
            let portal = FakePortal::start(&session.address, &[Answer::Hold], &session.home.join(".ssh/id_teste"), Some(&marker.path));
            let chooser = portal_chooser::Chooser::default();
            let first = Rc::new(RefCell::new(None));
            let one = Rc::clone(&first);
            open(&chooser, &session, move |a| *one.borrow_mut() = Some(a));
            drive(&ctx, &portal, || portal.seen().held == 1);
            chooser.close();
            // until the callback is gone, called or not: the helper's end was handled
            drive(&ctx, &portal, || Rc::strong_count(&first) == 1);
            (first.take(), portal.seen())
        })
        .unwrap();
    assert_eq!(first, None, "the closed chooser answered");
    assert!(seen.pids.iter().all(|pid| !Path::new(&format!("/proc/{pid}")).exists()), "the helper is still there: {:?}", seen.pids);
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}

/// A click while the chooser is open: the open chooser closes without a word to its caller, and the new one answers.
#[test]
fn opening_again_replaces_the_open_chooser() {
    let session = Session::start("app-again");
    let marker = marker(&session);
    let chosen = session.home.join(".ssh/id_teste");
    let ctx = glib::MainContext::new();
    let (first, second, seen) = ctx
        .with_thread_default(|| {
            let portal = FakePortal::start(&session.address, &[Answer::Hold, Answer::Respond(0)], &chosen, Some(&marker.path));
            let chooser = portal_chooser::Chooser::default();
            let (first, second) = (Rc::new(RefCell::new(None)), Rc::new(RefCell::new(None)));
            let (one, two) = (Rc::clone(&first), Rc::clone(&second));
            open(&chooser, &session, move |a| *one.borrow_mut() = Some(a));
            drive(&ctx, &portal, || portal.seen().held == 1);
            open(&chooser, &session, move |a| *two.borrow_mut() = Some(a));
            // until the second answers and the first's callback is gone, called or not: its helper's end was handled
            drive(&ctx, &portal, || second.borrow().is_some() && Rc::strong_count(&first) == 1);
            (first.take(), second.take(), portal.seen())
        })
        .unwrap();
    assert_eq!(first, None, "the closed chooser answered");
    assert_eq!(second, Some(Ok(Some(chosen))));
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (2, vec![], false, false));
}

/// Ending a chooser's helper ends the app's wait for it.
#[test]
fn the_app_can_close_an_open_chooser() {
    let session = Session::start("app-close");
    let marker = marker(&session);
    let ctx = glib::MainContext::new();
    let (got, seen) = ctx
        .with_thread_default(|| {
            let portal = FakePortal::start(&session.address, &[Answer::Hold], &session.home.join(".ssh/id_teste"), Some(&marker.path));
            let got = Rc::new(RefCell::new(None));
            let slot = Rc::clone(&got);
            let exe = Path::new(env!("CARGO_BIN_EXE_kalango-remote"));
            let helper = portal_chooser::choose_file_with(exe, session.env().into_iter(), "Importar chave existente", &session.home.join(".ssh"), move |_, a| {
                *slot.borrow_mut() = Some(a)
            })
            .unwrap();
            drive(&ctx, &portal, || portal.seen().held == 1);
            helper.force_exit();
            drive(&ctx, &portal, || got.borrow().is_some());
            (got.take(), portal.seen())
        })
        .unwrap();
    assert_eq!(got, Some(Err(ChooserError::Failed("the chooser was stopped by signal 9".into()))));
    assert_eq!((seen.calls, seen.problems, seen.stdout_reopened, seen.stderr_reopened), (1, vec![], false, false));
}
