//! The system's file chooser for this app: `kalango-remote --choose-file TITLE FOLDER`.
//!
//! The app makes itself non-dumpable before anything else (main.rs, `harden_self`): kalangod requires it for
//! remote-control grants. xdg-desktop-portal identifies every caller by opening /proc/<pid>/root, which the kernel
//! keeps closed for a non-dumpable process, so it refuses all of the app's requests (AccessDenied). Where the session
//! routes GTK's dialogs through the portal (KalangoOS), GTK takes that refusal for a cancel and no chooser opens.
//! exec makes a process dumpable again, so the app runs its own program once more in this mode, which `main` handles
//! before `harden_self`: one FileChooser.OpenFile call over D-Bus, the chosen path on stdout (a socket the app gives
//! it, see `choose_file_with`). Once the portal has identified it, the helper makes itself non-dumpable too. No GTK in
//! this mode. Exit codes: 0 a file was chosen, 1 the person cancelled or closed the dialog, 2 it failed, 3 the chosen
//! file cannot be used here (not a local file, a name with a line break, too long); the reason on stderr for 2 and 3.

use gio::{glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::{OsStr, OsString},
    io::{Read, Write},
    net::Shutdown,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, OnceLock},
};

const ARG: &str = "--choose-file";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
/// the helper's exit status when the person chose a file the app cannot take
const UNUSABLE: i32 = 3;

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Chosen(PathBuf),
    Cancelled,
    /// a file was chosen, but not one the app can take
    Unusable(String),
    Failed(String),
}

/// `kalango-remote --choose-file TITLE FOLDER` (`main` has checked the first argument).
pub fn cli() -> glib::ExitCode {
    let mut args = std::env::args_os().skip(2);
    let title = args.next().map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
    let folder = PathBuf::from(args.next().unwrap_or_default());
    let code = match choose(&title, &folder) {
        Outcome::Chosen(path) => {
            let mut line = path.into_os_string().into_vec();
            line.push(b'\n');
            let mut out = std::io::stdout().lock();
            match out.write_all(&line).and_then(|()| out.flush()) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("{e}");
                    2
                }
            }
        }
        Outcome::Cancelled => 1,
        Outcome::Unusable(e) => {
            eprintln!("{e}");
            UNUSABLE
        }
        Outcome::Failed(e) => {
            eprintln!("{e}");
            2
        }
    };
    glib::ExitCode::from(code)
}

/// One OpenFile call, waiting for the answer as long as the person takes to choose.
fn choose(title: &str, folder: &Path) -> Outcome {
    let conn = match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    // the shared connection would end this process with SIGTERM if the bus went away; exit 2 tells the app why
    conn.set_exit_on_close(false);
    let Some(unique) = conn.unique_name() else {
        return Outcome::Failed("no unique name on the session bus".into());
    };
    let token = format!("kalango_remote_{}", std::process::id());
    let expected = request_path(&unique, &token);
    let main_loop = glib::MainLoop::new(None, false);
    let outcome = Arc::new(OnceLock::new());
    let settle = {
        let (outcome, main_loop) = (outcome.clone(), main_loop.clone());
        move |o: Outcome| {
            // only the first answer counts
            let _ = outcome.set(o);
            main_loop.quit();
        }
    };
    let subscribe = |path: &str| {
        let settle = settle.clone();
        conn.signal_subscribe(
            Some(PORTAL),
            Some("org.freedesktop.portal.Request"),
            Some("Response"),
            Some(path),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                settle(match params.get::<(u32, glib::VariantDict)>() {
                    Some((code, results)) => parse_response(code, &results),
                    None => Outcome::Failed(format!("unexpected Response {params}")),
                })
            },
        )
    };
    // before the call: the answer may come right after it
    subscribe(&expected);
    conn.connect_closed({
        let settle = settle.clone();
        move |_, _, e| settle(Outcome::Failed(e.map_or_else(|| "the session bus closed".into(), |e| format!("the session bus closed: {e}"))))
    });
    let params = glib::Variant::tuple_from_iter(["".to_variant(), title.to_variant(), open_file_options(&token, folder)]);
    let reply = conn.call_sync(
        Some(PORTAL),
        PORTAL_PATH,
        "org.freedesktop.portal.FileChooser",
        "OpenFile",
        Some(&params),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
    );
    let handle = match reply {
        Ok(r) => r.try_child_value(0).and_then(|h| h.str().map(str::to_owned)),
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    // The portal identified this process when the call arrived. From here on its memory and environment are as
    // closed to the person's other processes as the app's (its stdout and stderr are sockets, which /proc cannot
    // reopen anyway).
    // SAFETY: prctl(PR_SET_DUMPABLE, 0) only changes this process's own flag.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong) } != 0 {
        return Outcome::Failed(format!("PR_SET_DUMPABLE: {}", std::io::Error::last_os_error()));
    }
    // portals older than `handle_token` answer on a path of their own
    if let Some(handle) = handle.filter(|h| *h != expected) {
        subscribe(&handle);
    }
    // a portal that leaves the bus never answers (also reported at once if it already has)
    gio::bus_watch_name_on_connection(&conn, PORTAL, gio::BusNameWatcherFlags::NONE, |_, _, _| {}, move |_, _| {
        settle(Outcome::Failed("the portal left the session bus".into()))
    });
    main_loop.run();
    outcome.get().cloned().unwrap_or_else(|| Outcome::Failed("the portal did not answer".into()))
}

/// Where the portal answers: the Request path built from the caller's unique name (without ':', '.' → '_') and the
/// `handle_token` it sent.
fn request_path(unique_name: &str, token: &str) -> String {
    format!("{PORTAL_PATH}/request/{}/{token}", unique_name.trim_start_matches(':').replace('.', "_"))
}

/// OpenFile's options (`a{sv}`); the portal takes `current_folder` as NUL-terminated bytes.
fn open_file_options(token: &str, folder: &Path) -> glib::Variant {
    let mut bytes = folder.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    let options = glib::VariantDict::new(None);
    options.insert_value("handle_token", &token.to_variant());
    options.insert_value("modal", &false.to_variant());
    options.insert_value("current_folder", &glib::Variant::array_from_fixed_array(&bytes));
    options.end()
}

/// The Response signal: 0 with the chosen `uris`, 1 cancelled, anything else failed.
fn parse_response(code: u32, results: &glib::VariantDict) -> Outcome {
    match code {
        0 => {
            let Some(uri) = results.lookup::<Vec<String>>("uris").ok().flatten().and_then(|u| u.into_iter().next()) else {
                return Outcome::Failed("the portal answered without a file".into());
            };
            match glib::filename_from_uri(&uri) {
                Ok((path, host)) if host.as_deref().is_none_or(|h| h == "localhost") => usable(path),
                _ => Outcome::Unusable(format!("not a local file: {uri}")),
            }
        }
        1 => Outcome::Cancelled,
        // xdg-desktop-portal also says 2 when the dialog was closed some other way, but only for a backend that says
        // so. This path is only taken where the session asks for portals (GDK_DEBUG=portals: KalangoOS), whose
        // backend answers 1 for any close, so a 2 there means the backend's call failed (the shell went away with the
        // dialog open, say): an error the person should hear of, not a cancel.
        2 => Outcome::Failed("the portal ended the request with code 2: its file chooser failed".into()),
        n => Outcome::Failed(format!("the portal ended the request ({n})")),
    }
}

/// A chosen local path, if the app can take it: the answer is one line, and a path fits in PATH_MAX with its NUL.
fn usable(path: PathBuf) -> Outcome {
    let name = path.as_os_str().as_bytes();
    if name.contains(&b'\n') {
        Outcome::Unusable(format!("the chosen name has a line break: {path:?}"))
    } else if name.len() >= libc::PATH_MAX as usize {
        Outcome::Unusable(format!("the chosen path is longer than {} bytes", libc::PATH_MAX - 1))
    } else {
        Outcome::Chosen(path)
    }
}

// ------------------------------------------------------------------------------------------ the app's side

/// Why the app has no file from the chooser.
#[derive(Clone, Debug, PartialEq)]
pub enum ChooserError {
    /// the person chose a file the app cannot take (not a local file, a name with a line break, too long)
    Unusable(String),
    /// the chooser failed, or could not open
    Failed(String),
}

impl std::fmt::Display for ChooserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChooserError::Unusable(e) | ChooserError::Failed(e) => f.write_str(e),
        }
    }
}

/// Whether GTK's dialogs go through the portal in this session: GTK 4 does so with `portals` in `GDK_DEBUG`, which
/// KalangoOS sets (as the app found it when it started, before [`keep_gtk_off_the_portal`]).
pub fn session_wants_portals() -> bool {
    match SESSION_GDK_DEBUG.get() {
        Some(found) => wants_portals(found.as_deref()),
        None => wants_portals(std::env::var("GDK_DEBUG").ok().as_deref()),
    }
}

/// `GDK_DEBUG` as the app found it when it started.
static SESSION_GDK_DEBUG: OnceLock<Option<String>> = OnceLock::new();

/// The portal refuses GTK's own requests too, where the session sends GTK to it: GDK reads its settings from the portal
/// at the start, and the refusal is a warning in the person's journal. The app needs neither the portal's settings nor
/// its file chooser (its theme comes from KalangoOS's file, its file chooser is the helper's), so before GTK starts this turns GTK's portals off for the app, keeping what the
/// session asked for in [`session_wants_portals`]. GTK 4.14 reads `portals` before `no-portals` (gdk.c,
/// gdk_should_use_portal), so `portals` has to go. Called first thing in `main`, while the process has a single thread.
pub fn keep_gtk_off_the_portal() {
    let found = std::env::var("GDK_DEBUG").ok();
    if let Some(flags) = without_portals(found.as_deref()) {
        std::env::set_var("GDK_DEBUG", flags);
    }
    let _ = SESSION_GDK_DEBUG.set(found);
}

/// `GDK_DEBUG` with `portals` swapped for `no-portals`; None when it has no `portals` (GTK is then left as it is).
fn without_portals(gdk_debug: Option<&str>) -> Option<String> {
    let flags = gdk_debug.filter(|_| wants_portals(gdk_debug))?;
    let mut kept: Vec<&str> = flags.split([':', ';', ',', ' ', '\t']).filter(|f| !f.is_empty() && *f != "portals").collect();
    kept.push("no-portals");
    Some(kept.join(","))
}

fn wants_portals(gdk_debug: Option<&str>) -> bool {
    // GDK splits its debug flags like g_parse_debug_string
    gdk_debug.is_some_and(|flags| flags.split([':', ';', ',', ' ', '\t']).any(|f| f == "portals"))
}

/// The system's chooser for one place of the app, one open at a time.
#[derive(Default)]
pub struct Chooser {
    /// the helper of the chooser this opened last, while it is open
    open: Rc<RefCell<Option<gio::Subprocess>>>,
}

impl Chooser {
    /// Opens the system's chooser, first closing the one this opened before if it is still open (it may be lost behind
    /// other windows). `done` gets, on the main loop, the chosen path, None when the person cancelled, or why there is
    /// no file; a chooser closed before it answered never calls it. Err when the helper could not start.
    pub fn open(&self, title: &str, folder: &Path, done: impl FnOnce(Result<Option<PathBuf>, ChooserError>) + 'static) -> Result<(), ChooserError> {
        // the program this process runs, even if a newer one has replaced it on disk since
        self.open_with(Path::new("/proc/self/exe"), std::env::vars_os(), title, folder, done)
    }

    /// [`Chooser::open`] with the program to run and the environment to take the helper's from.
    pub(crate) fn open_with(
        &self,
        exe: &Path,
        env: impl Iterator<Item = (OsString, OsString)>,
        title: &str,
        folder: &Path,
        done: impl FnOnce(Result<Option<PathBuf>, ChooserError>) + 'static,
    ) -> Result<(), ChooserError> {
        self.close();
        let open = Rc::downgrade(&self.open);
        let helper = choose_file_with(exe, env, title, folder, move |helper, answer| {
            let Some(open) = open.upgrade() else { return };
            // The end of a chooser that was closed, or replaced by a later one, is nobody's answer (it was killed): it
            // must neither reach its caller nor clear the slot of the chooser now open.
            if open.borrow().as_ref() != Some(helper) {
                return;
            }
            open.take();
            done(answer);
        })
        .map_err(ChooserError::Failed)?;
        self.open.replace(Some(helper));
        Ok(())
    }

    /// Closes the chooser this has open, if any, without an answer: ending its helper ends its portal request.
    pub fn close(&self) {
        if let Some(open) = self.open.take() {
            open.force_exit();
        }
    }
}

/// Starts the helper of one chooser and returns it; `done` gets, on the main loop, the helper and its answer.
pub(crate) fn choose_file_with(
    exe: &Path,
    env: impl Iterator<Item = (OsString, OsString)>,
    title: &str,
    folder: &Path,
    done: impl FnOnce(&gio::Subprocess, Result<Option<PathBuf>, ChooserError>) + 'static,
) -> Result<gio::Subprocess, String> {
    // The helper's stdout and stderr are each one end of a socket pair, not pipes: until it has made its request the
    // helper is open to the person's other processes, and a pipe's end could then be reopened through /proc and
    // written to; a socket cannot be reopened that way. Each is read with a cap, and the helper's exit, not the end
    // of either stream, says when the answer is complete.
    let (answer, stdout) = UnixStream::pair().map_err(|e| e.to_string())?;
    let (reason, stderr) = UnixStream::pair().map_err(|e| e.to_string())?;
    let (answer_stop, answer) = read_capped(answer, ANSWER_LIMIT).map_err(|e| e.to_string())?;
    let (reason_stop, reason) = read_capped(reason, REASON_LIMIT).map_err(|e| e.to_string())?;
    let helper = {
        let launcher = launcher(env);
        launcher.take_stdout_fd(stdout);
        launcher.take_stderr_fd(stderr);
        // (dropping the launcher here closes its copies of `stdout` and `stderr`)
        launcher.spawn(&[exe.as_os_str(), OsStr::new(ARG), OsStr::new(title), folder.as_os_str()]).map_err(|e| e.to_string())?
    };
    let running = helper.clone();
    glib::spawn_future_local(async move {
        let waited = helper.wait_future().await;
        // The helper has ended: what it wrote is already buffered. Shutting the reading side down hands the readers
        // that and then the end, even if some other process still holds the writing side open.
        for stop in [&answer_stop, &reason_stop] {
            if let Err(e) = stop.shutdown(Shutdown::Read) {
                eprintln!("kalango-remote: file chooser: could not stop reading the helper: {e}");
            }
        }
        let out = answer.recv().await.unwrap_or_else(|_| Err("the helper's stdout reader ended without a word".into()));
        let err = reason.recv().await.unwrap_or_else(|_| Err("the helper's stderr reader ended without a word".into()));
        let answer = helper_answer(&helper, waited, out, err);
        done(&helper, answer);
    });
    Ok(running)
}

/// The most the app takes of the helper's stdout: one path (PATH_MAX counts its NUL) and a line break.
const ANSWER_LIMIT: usize = libc::PATH_MAX as usize + 1;
/// The most the app takes of the helper's stderr: a reason for the log, not a stream.
const REASON_LIMIT: usize = 4096;

/// What a reader kept of one of the helper's streams.
#[derive(Debug, Default, PartialEq)]
struct Taken {
    /// the first bytes, up to the reader's limit
    kept: Vec<u8>,
    /// more came after those, and was dropped
    more: bool,
}

/// Reads `stream` on a thread of its own: keeps up to `limit` bytes, drops the rest, and sends what it kept once the
/// stream ends. Returns a handle on the same socket, whose [`UnixStream::shutdown`] with [`Shutdown::Read`] ends the
/// reading after what is already buffered.
fn read_capped(mut stream: UnixStream, limit: usize) -> std::io::Result<(UnixStream, async_channel::Receiver<Result<Taken, String>>)> {
    let stop = stream.try_clone()?;
    let (send, receive) = async_channel::bounded(1);
    std::thread::Builder::new().name("chooser-reader".into()).spawn(move || {
        let mut taken = Taken::default();
        let mut buf = [0u8; 4096];
        let result = loop {
            match stream.read(&mut buf) {
                Ok(0) => break Ok(taken),
                Ok(n) => {
                    let room = limit - taken.kept.len();
                    taken.kept.extend_from_slice(&buf[..n.min(room)]);
                    taken.more |= n > room;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e.to_string()),
            }
        };
        // (a closed channel: the app no longer waits for this helper)
        let _ = send.send_blocking(result);
    })?;
    Ok((stop, receive))
}

/// Until it has made its request the helper is dumpable, so other processes of the person can read its environment:
/// it only gets what loading this program (`LD_LIBRARY_PATH`: KalangoOS's /usr/bin/kalango-remote sets it), reaching
/// the session bus and the person's language take. It dies with the app (SIGKILL through PR_SET_PDEATHSIG, set between
/// fork and exec, as for the core), as a chooser left behind would answer nobody. While the app runs on without the
/// window that asked (a session's window keeps it running), [`Chooser::close`] ends it.
fn launcher(env: impl Iterator<Item = (OsString, OsString)>) -> gio::SubprocessLauncher {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::NONE);
    launcher.set_environ(&helper_environ(env));
    // SAFETY: getpid has no preconditions.
    let parent = unsafe { libc::getpid() };
    launcher.set_child_setup(move || {
        // SAFETY: only async-signal-safe calls (prctl, getppid, _exit) between fork and exec.
        unsafe {
            // (the app may have died between the fork and here)
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 || libc::getppid() != parent {
                libc::_exit(127);
            }
        }
    });
    launcher
}

fn helper_environ(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<OsString> {
    vars.filter(|(k, _)| {
        let k = k.as_bytes();
        matches!(k, b"LD_LIBRARY_PATH" | b"DBUS_SESSION_BUS_ADDRESS" | b"XDG_RUNTIME_DIR" | b"HOME" | b"LANG" | b"LANGUAGE")
            || k.starts_with(b"LC_")
    })
    .map(|(mut k, v)| {
        k.push("=");
        k.push(v);
        k
    })
    .collect()
}

/// The helper's answer from how it ended, from its stdout (`out`) when it chose a file, and from its stderr (`err`).
fn helper_answer(
    helper: &gio::Subprocess,
    waited: Result<(), glib::Error>,
    out: Result<Taken, String>,
    err: Result<Taken, String>,
) -> Result<Option<PathBuf>, ChooserError> {
    waited.map_err(|e| ChooserError::Failed(e.to_string()))?;
    let err = match err {
        Ok(t) => format!("{}{}", String::from_utf8_lossy(&t.kept).trim(), if t.more { " [...]" } else { "" }),
        Err(e) => format!("(its stderr could not be read: {e})"),
    };
    if !helper.has_exited() {
        return Err(ChooserError::Failed(format!("the chooser was stopped by signal {}", helper.term_sig())));
    }
    match helper.exit_status() {
        // (the helper exits UNUSABLE for any choice the app cannot take: a bad answer after 0 is a broken helper)
        0 => match out.map_err(ChooserError::Failed)? {
            Taken { more: true, .. } => Err(ChooserError::Failed("the chooser's answer is too long".into())),
            Taken { kept, .. } => chosen_path(&kept).map(Some).map_err(ChooserError::Failed),
        },
        1 => {
            // (the helper says nothing on a cancel: whatever came is kept for whoever reads the log)
            if !err.is_empty() {
                eprintln!("kalango-remote: file chooser: {err}");
            }
            Ok(None)
        }
        n if n == UNUSABLE => Err(ChooserError::Unusable(if err.is_empty() { "the chosen file cannot be used".into() } else { err })),
        n => Err(ChooserError::Failed(if err.is_empty() { format!("exit status {n}") } else { err })),
    }
}

/// The helper's stdout when a file was chosen: one absolute path and one line break, nothing else.
fn chosen_path(out: &[u8]) -> Result<PathBuf, String> {
    match out.strip_suffix(b"\n") {
        Some(path) if path.starts_with(b"/") && !path.contains(&b'\n') && !path.contains(&0) => Ok(PathBuf::from(OsStr::from_bytes(path))),
        _ => Err(format!("the chooser did not answer with one absolute path: {:?}", String::from_utf8_lossy(out))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_path_from_the_unique_name() {
        assert_eq!(request_path(":1.42", "kalango_remote_7"), "/org/freedesktop/portal/desktop/request/1_42/kalango_remote_7");
    }

    #[test]
    fn options_carry_the_token_and_a_nul_terminated_folder() {
        let v = open_file_options("kalango_remote_7", Path::new("/home/ana/.ssh"));
        assert_eq!(v.type_().as_str(), "a{sv}");
        let o = glib::VariantDict::new(Some(&v));
        assert_eq!(o.lookup::<String>("handle_token").ok().flatten().as_deref(), Some("kalango_remote_7"));
        assert_eq!(o.lookup::<bool>("modal").ok().flatten(), Some(false));
        let folder = o.lookup_value("current_folder", Some(glib::VariantTy::BYTE_STRING));
        assert_eq!(folder.and_then(|f| f.fixed_array::<u8>().ok().map(<[u8]>::to_vec)), Some(b"/home/ana/.ssh\0".to_vec()));
    }

    #[test]
    fn the_answer_is_a_path_a_cancel_or_an_error() {
        let uris = |u: &[&str]| {
            let d = glib::VariantDict::new(None);
            d.insert_value("uris", &u.to_variant());
            d
        };
        assert_eq!(parse_response(0, &uris(&["file:///home/ana/.ssh/id%20teste", "file:///other"])), Outcome::Chosen("/home/ana/.ssh/id teste".into()));
        // a choice the app cannot take is not a failed chooser
        assert!(matches!(parse_response(0, &uris(&["https://example.com/id_teste"])), Outcome::Unusable(_)));
        assert!(matches!(parse_response(0, &uris(&["file:///home/ana/.ssh/id%0Ateste"])), Outcome::Unusable(_)));
        let long = format!("file:///{}", "a/".repeat(libc::PATH_MAX as usize / 2));
        assert!(matches!(parse_response(0, &uris(&[long.as_str()])), Outcome::Unusable(_)));
        assert!(matches!(parse_response(0, &uris(&[])), Outcome::Failed(_)));
        assert_eq!(parse_response(1, &glib::VariantDict::new(None)), Outcome::Cancelled);
        assert!(matches!(parse_response(2, &glib::VariantDict::new(None)), Outcome::Failed(_)));
        assert!(matches!(parse_response(3, &glib::VariantDict::new(None)), Outcome::Failed(_)));
    }

    #[test]
    fn the_app_takes_only_one_absolute_path() {
        assert_eq!(chosen_path(b"/home/ana/.ssh/id_teste\n"), Ok("/home/ana/.ssh/id_teste".into()));
        for out in [&b"/home/ana/.ssh/id_teste"[..], b"/a\n/b\n", b"id_teste\n", b"/a\nx", b"\n", b"", b"/a\0b\n"] {
            assert!(chosen_path(out).is_err(), "{:?}", String::from_utf8_lossy(out));
        }
    }

    /// How the helper ended is the answer: a cancel, a file the app cannot take, a failure with its reason, or killed.
    #[test]
    fn the_helpers_exit_is_the_answer() {
        let taken = |b: &[u8], more| Ok(Taken { kept: b.to_vec(), more });
        let run = |script: &str, out: Result<Taken, String>, err: Result<Taken, String>| {
            let p = gio::SubprocessLauncher::new(gio::SubprocessFlags::NONE).spawn(&[OsStr::new("/bin/sh"), OsStr::new("-c"), OsStr::new(script)]).unwrap();
            let waited = p.wait(gio::Cancellable::NONE);
            helper_answer(&p, waited, out, err)
        };
        let none = || taken(b"", false);
        assert_eq!(run("exit 0", taken(b"/home/ana/.ssh/id_teste\n", false), none()), Ok(Some("/home/ana/.ssh/id_teste".into())));
        let (unusable, failed) = (|e: &str| Err(ChooserError::Unusable(e.into())), |e: &str| Err(ChooserError::Failed(e.into())));
        assert_eq!(run("exit 0", taken(b"/home/ana/.ssh/id_teste\n", true), none()), failed("the chooser's answer is too long"));
        assert!(matches!(run("exit 0", taken(b"/home/ana/.ssh/id\nteste\n", false), none()), Err(ChooserError::Failed(_))));
        assert_eq!(run("exit 1", none(), none()), Ok(None));
        assert_eq!(run("exit 3", none(), taken(b"not a local file: https://example.com/id_teste\n", false)), unusable("not a local file: https://example.com/id_teste"));
        assert_eq!(run("exit 2", none(), taken(b"the portal said no\n", false)), failed("the portal said no"));
        assert_eq!(run("exit 2", none(), taken(b"the portal said no", true)), failed("the portal said no [...]"));
        assert_eq!(run("exit 2", none(), none()), failed("exit status 2"));
        assert_eq!(run("kill -9 $$", none(), none()), failed("the chooser was stopped by signal 9"));
    }

    /// A reader keeps at most its limit, and once shut down it ends after what was buffered, even while the writing
    /// side stays open, which can then no longer write.
    #[test]
    fn the_readers_take_a_bounded_answer_and_stop() {
        let (theirs, mut writer) = UnixStream::pair().unwrap();
        let (_stop, got) = read_capped(theirs, 16).unwrap();
        writer.write_all(b"/a\n").unwrap();
        drop(writer);
        assert_eq!(got.recv_blocking().unwrap(), Ok(Taken { kept: b"/a\n".to_vec(), more: false }));

        let (theirs, mut writer) = UnixStream::pair().unwrap();
        let (stop, got) = read_capped(theirs, 5).unwrap();
        writer.write_all(b"/a/b/c/d").unwrap();
        stop.shutdown(Shutdown::Read).unwrap();
        assert_eq!(got.recv_blocking().unwrap(), Ok(Taken { kept: b"/a/b/".to_vec(), more: true }));
        assert!(writer.write_all(b"x").is_err());
    }

    #[test]
    fn which_sessions_want_portals() {
        assert!(wants_portals(Some("portals")));
        assert!(wants_portals(Some("events,portals")));
        assert!(!wants_portals(None));
        assert!(!wants_portals(Some("portal,no-portals")));
    }

    /// The app's GTK leaves the portal alone (it refuses this non-dumpable app anyway), and the session's wish stays.
    #[test]
    fn the_apps_gtk_does_not_ask_the_portal() {
        assert_eq!(without_portals(Some("portals")).as_deref(), Some("no-portals"));
        assert_eq!(without_portals(Some("events,portals:portals")).as_deref(), Some("events,no-portals"));
        assert_eq!(without_portals(None), None);
        assert_eq!(without_portals(Some("events")), None);
        assert_eq!(without_portals(Some("no-portals")), None);
        for flags in [Some("portals"), Some("events,portals")] {
            assert!(!wants_portals(without_portals(flags).as_deref()), "{flags:?}");
        }
    }

    /// What the helper is started with: nothing of the app's environment beyond the loader's path, the bus, HOME and
    /// the language.
    #[test]
    fn the_helper_gets_a_minimal_environment() {
        let l = launcher(std::env::vars_os());
        l.set_flags(gio::SubprocessFlags::STDOUT_PIPE);
        let env = l.spawn(&[OsStr::new("/usr/bin/env")]).and_then(|p| p.communicate(None, gio::Cancellable::NONE)).unwrap();
        let out = String::from_utf8_lossy(env.0.as_deref().unwrap_or_default()).into_owned();
        let keys: Vec<&str> = out.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k)).collect();
        assert!(keys.contains(&"HOME"), "{out}");
        assert!(keys.iter().all(|k| ["LD_LIBRARY_PATH", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "HOME", "LANG", "LANGUAGE"].contains(k) || k.starts_with("LC_")), "{out}");
    }

    /// The helper does not outlive the app: it is killed when the thread that started it ends (for the app, its main
    /// thread, which ends with it).
    #[test]
    fn the_helper_dies_with_the_app() {
        let pid = std::thread::spawn(|| launcher(std::env::vars_os()).spawn(&[OsStr::new("/bin/sleep"), OsStr::new("60")]).map(|p| p.identifier().map(|i| i.to_string())))
            .join()
            .unwrap()
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z ")) {
            assert!(std::time::Instant::now() < deadline, "the helper outlived the thread that started it");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
