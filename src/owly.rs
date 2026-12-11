//! The `owly` command line as child processes: argument lists, the JSON event
//! stream described in docs/cli-json.md, and the handles the UI drives.
//!
//! Nothing here touches the UI. Each child gets two reader threads that turn its
//! stdout and stderr into `Message`s on an async channel, which the UI drains
//! on the GLib main loop.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::thread;

use async_channel::Receiver;
use serde_json::{json, Value};

/// Overrides the `owly` binary. Point it at a build with `owly send --json`
/// while the packaged version doesn't have it yet.
pub const BINARY_ENV: &str = "OWLY_BIN";

/// The install script puts the patched build here, under `$HOME`. It must not
/// depend on the environment: autostart, the file manager and notifications all
/// reach one process, with whatever environment it was first started with.
const PRIVATE_BINARY: &str = ".local/lib/tuxdrop2/owly";

const DAEMON_NAME: &str = "io.github.t4t5.Owly";

/// The binary to run: `$OWLY_BIN`, else TuxDrop2's private copy, else `owly`
/// from `$PATH`.
pub fn binary() -> PathBuf {
    // A copy built for the host may not run in a sandbox, which has its own.
    let home = std::env::var_os("HOME").filter(|_| !sandboxed());
    choose_binary(std::env::var_os(BINARY_ENV), home)
}

/// True inside a Flatpak.
pub fn sandboxed() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// True when owlyd is installed. The `owly` command alone can't use the radio,
/// and a Flatpak brings the command but not the system service.
pub fn daemon_installed() -> bool {
    let Ok(bus) = gtk4::gio::bus_get_sync(gtk4::gio::BusType::System, gtk4::gio::Cancellable::NONE)
    else {
        return false;
    };
    ["ListActivatableNames", "ListNames"].iter().any(|method| {
        bus.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            None,
            None,
            gtk4::gio::DBusCallFlags::NONE,
            2000,
            gtk4::gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.child_value(0).get::<Vec<String>>())
        .is_some_and(|names| names.iter().any(|name| name == DAEMON_NAME))
    })
}

fn choose_binary(overridden: Option<OsString>, home: Option<OsString>) -> PathBuf {
    if let Some(path) = overridden.filter(|value| !value.is_empty()) {
        return path.into();
    }
    home.map(|home| Path::new(&home).join(PRIVATE_BINARY))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "owly".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Service ID or AWDL address; pass it to `owly send --to`.
    pub id: String,
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub id: u64,
    pub sender: String,
    pub items: Vec<String>,
    /// Seconds the sender waits for an answer before the request is withdrawn.
    pub timeout: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Ready,
    Receiver(Device),
    Request(Request),
    Withdrawn {
        id: u64,
    },
    Received {
        id: u64,
        paths: Vec<String>,
    },
    Urls {
        id: u64,
        urls: Vec<String>,
    },
    /// `receive` sets `id`; `send` reports its failure without one.
    Failed {
        id: Option<u64>,
        reason: String,
    },
    Accepted,
    Progress {
        sent: u64,
        total: u64,
    },
    Delivered,
    Declined,
}

/// What a child process sends to its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Event(Event),
    /// A stdout line that was not valid JSON for a known event.
    Malformed(String),
    /// A line from stderr: human diagnostics, shown in the log only.
    Diagnostic(String),
    /// The process ended. `None` means it was killed by a signal.
    Exited(Option<i32>),
}

/// Parses one stdout line. Unknown event names give `Ok(None)` so that newer
/// owly builds can add events without breaking the UI.
pub fn parse_line(line: &str) -> Result<Option<Event>, String> {
    let value: Value = serde_json::from_str(line).map_err(|err| format!("not JSON: {err}"))?;
    let kind = text(&value, "event").ok_or_else(|| "no event field".to_owned())?;
    let event = match kind.as_str() {
        "ready" => Event::Ready,
        "receiver" => Event::Receiver(Device {
            id: text(&value, "id").ok_or_else(|| "receiver without id".to_owned())?,
            name: text(&value, "name").unwrap_or_default(),
            address: text(&value, "address").unwrap_or_default(),
        }),
        "request" => Event::Request(Request {
            id: number(&value, "id").ok_or_else(|| "request without id".to_owned())?,
            sender: text(&value, "sender").unwrap_or_default(),
            items: texts(&value, "items"),
            timeout: number(&value, "timeout").unwrap_or(15),
        }),
        "withdrawn" => Event::Withdrawn {
            id: number(&value, "id").ok_or_else(|| "withdrawn without id".to_owned())?,
        },
        "received" => Event::Received {
            id: number(&value, "id").ok_or_else(|| "received without id".to_owned())?,
            paths: texts(&value, "paths"),
        },
        "urls" => Event::Urls {
            id: number(&value, "id").ok_or_else(|| "urls without id".to_owned())?,
            urls: texts(&value, "urls"),
        },
        "failed" => Event::Failed {
            id: number(&value, "id"),
            reason: text(&value, "reason").unwrap_or_default(),
        },
        "accepted" => Event::Accepted,
        "progress" => Event::Progress {
            sent: number(&value, "sent").unwrap_or(0),
            total: number(&value, "total").unwrap_or(0),
        },
        "delivered" => Event::Delivered,
        "declined" => Event::Declined,
        _ => return Ok(None),
    };
    Ok(Some(event))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value.get(key)?.as_u64()
}

fn texts(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The line that answers a receive request. Written to the receiver's stdin.
pub fn answer_line(id: u64, accept: bool) -> String {
    format!("{}\n", json!({ "id": id, "accept": accept }))
}

/// `owly radio up --json --for SECONDS`: holds the radio and gives it back
/// by itself after `seconds`.
pub fn radio_up_args(seconds: u32) -> Vec<OsString> {
    vec![
        "radio".into(),
        "up".into(),
        "--json".into(),
        "--for".into(),
        seconds.to_string().into(),
    ]
}

/// `owly browse --json --seconds N [--no-ble]`.
pub fn browse_args(seconds: u64, ble: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "browse".into(),
        "--json".into(),
        "--seconds".into(),
        seconds.to_string().into(),
    ];
    if !ble {
        args.push("--no-ble".into());
    }
    args
}

/// `owly receive --json --dir DIR`. Answers go to stdin.
pub fn receive_args(dir: &Path) -> Vec<OsString> {
    vec![
        "receive".into(),
        "--json".into(),
        "--dir".into(),
        dir.as_os_str().to_owned(),
    ]
}

/// `owly send --json --to ID [--no-ble] -- FILES...`.
pub fn send_args(device_id: &str, files: &[PathBuf], ble: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "send".into(),
        "--json".into(),
        "--to".into(),
        device_id.into(),
    ];
    if !ble {
        args.push("--no-ble".into());
    }
    args.push("--".into());
    args.extend(files.iter().map(|file| file.as_os_str().to_owned()));
    args
}

/// Whether there is an owly to run at all.
pub fn installed(bin: &Path) -> bool {
    Command::new(bin)
        .arg("--help")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// True when the binary's `send` help lists `--json`, i.e. it can drive the
/// send window. An unreadable binary counts as unsupported.
pub fn send_supports_json(bin: &Path) -> bool {
    #[cfg(test)]
    let _fork = FORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    Command::new(bin)
        .args(["send", "--help"])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).contains("--json"))
        .unwrap_or(false)
}

/// Control side of a running child: its pid and the write end of its stdin.
/// The reader side is the `Receiver<Message>` returned from `spawn`.
#[derive(Debug)]
pub struct Handle {
    pid: u32,
    stdin: Option<ChildStdin>,
}

impl Handle {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Answers one receive request. Errors when the input was already closed.
    pub fn answer(&mut self, id: u64, accept: bool) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "input is closed"))?;
        stdin.write_all(answer_line(id, accept).as_bytes())?;
        stdin.flush()
    }

    /// Closes stdin. A receiver treats EOF as "decline everything pending".
    #[cfg(test)]
    pub fn close_input(&mut self) {
        self.stdin.take();
    }

    /// Sends SIGTERM, the signal owly's own cleanup handles: it releases the
    /// radio and restores Wi-Fi. SIGKILL is never used. A process that has
    /// already exited is not an error.
    pub fn terminate(&self) -> io::Result<()> {
        terminate_pid(self.pid)
    }
}

/// SIGTERM to a child we spawned. A process that already exited is not an error.
pub fn terminate_pid(pid: u32) -> io::Result<()> {
    // SAFETY: plain syscall on a pid we spawned; no memory is shared.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

/// Runs `bin` with `args` and streams its output. Returns the control handle
/// and the message stream, which ends with `Message::Exited`.
pub fn spawn_with(bin: &Path, args: &[OsString]) -> io::Result<(Handle, Receiver<Message>)> {
    #[cfg(test)]
    let _fork = FORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (tx, rx) = async_channel::unbounded();

    let err_tx = tx.clone();
    thread::spawn(move || {
        for_each_line(stderr, |line| {
            let _ = err_tx.send_blocking(Message::Diagnostic(line.to_owned()));
        });
    });

    // The stdout thread owns the child: after EOF it reaps it and reports the
    // exit status. The child is not waited on from the UI thread.
    thread::spawn(move || {
        for_each_line(stdout, |line| {
            let message = match parse_line(line) {
                Ok(Some(event)) => Message::Event(event),
                Ok(None) => return,
                Err(err) => Message::Malformed(format!("{err}: {line}")),
            };
            let _ = tx.send_blocking(message);
        });
        let status = child.wait().ok().and_then(|status| status.code());
        let _ = tx.send_blocking(Message::Exited(status));
    });

    Ok((Handle { pid, stdin }, rx))
}

/// Tests only. A fork taken while another thread has a fake script open for
/// writing can make that script's exec fail with ETXTBSY. Forking and writing
/// fake scripts both take this lock.
#[cfg(test)]
pub(crate) static FORK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Calls `f` for each line, without the newline. Invalid UTF-8 is replaced
/// rather than ending the stream, so the pipe keeps draining and the child
/// can't block on a full buffer.
fn for_each_line(reader: impl io::Read, mut f: impl FnMut(&str)) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        if !line.is_empty() {
            f(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn event(line: &str) -> Event {
        parse_line(line).unwrap().expect("known event")
    }

    #[test]
    fn the_private_copy_wins_over_path_but_not_over_the_override() {
        let home = scratch("binary");
        let owly = |overridden: Option<&str>| {
            choose_binary(overridden.map(Into::into), Some(home.clone().into()))
        };
        assert_eq!(owly(None), PathBuf::from("owly"));
        let private = home.join(PRIVATE_BINARY);
        fs::create_dir_all(private.parent().unwrap()).unwrap();
        fs::write(&private, "").unwrap();
        assert_eq!(owly(None), private);
        assert_eq!(owly(Some("")), private);
        assert_eq!(owly(Some("/x/owly")), PathBuf::from("/x/owly"));
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn parses_receive_events() {
        assert_eq!(event(r#"{"event":"ready"}"#), Event::Ready);
        assert_eq!(
            event(
                r#"{"event":"request","id":7,"sender":"Studio MacBook","items":["a.jpg","b.jpg"],"timeout":15}"#
            ),
            Event::Request(Request {
                id: 7,
                sender: "Studio MacBook".into(),
                items: vec!["a.jpg".into(), "b.jpg".into()],
                timeout: 15,
            })
        );
        assert_eq!(
            event(r#"{"event":"withdrawn","id":7}"#),
            Event::Withdrawn { id: 7 }
        );
        assert_eq!(
            event(r#"{"event":"received","id":7,"paths":["/d/a.jpg"]}"#),
            Event::Received {
                id: 7,
                paths: vec!["/d/a.jpg".into()]
            }
        );
        assert_eq!(
            event(r#"{"event":"urls","id":8,"urls":["https://example.com"]}"#),
            Event::Urls {
                id: 8,
                urls: vec!["https://example.com".into()]
            }
        );
        assert_eq!(
            event(r#"{"event":"failed","id":7,"reason":"disk full"}"#),
            Event::Failed {
                id: Some(7),
                reason: "disk full".into()
            }
        );
    }

    #[test]
    fn parses_browse_and_send_events() {
        assert_eq!(
            event(
                r#"{"event":"receiver","id":"0123456789ab","name":"Studio MacBook","address":"[fe80::1%4]:8770"}"#
            ),
            Event::Receiver(Device {
                id: "0123456789ab".into(),
                name: "Studio MacBook".into(),
                address: "[fe80::1%4]:8770".into(),
            })
        );
        assert_eq!(event(r#"{"event":"accepted"}"#), Event::Accepted);
        assert_eq!(
            event(r#"{"event":"progress","sent":10,"total":40}"#),
            Event::Progress {
                sent: 10,
                total: 40
            }
        );
        assert_eq!(event(r#"{"event":"delivered"}"#), Event::Delivered);
        assert_eq!(event(r#"{"event":"declined"}"#), Event::Declined);
        assert_eq!(
            event(r#"{"event":"failed","reason":"radio went down"}"#),
            Event::Failed {
                id: None,
                reason: "radio went down".into()
            }
        );
    }

    #[test]
    fn unknown_events_are_skipped_and_garbage_is_an_error() {
        assert_eq!(parse_line(r#"{"event":"from-the-future"}"#), Ok(None));
        assert!(parse_line("not json").is_err());
        assert!(parse_line(r#"{"id":1}"#).is_err());
        assert!(parse_line(r#"{"event":"request","sender":"x"}"#).is_err());
    }

    #[test]
    fn quotes_and_newlines_survive_parsing() {
        let line = r#"{"event":"request","id":1,"sender":"Jo \"the\" phone\nline","items":[],"timeout":15}"#;
        match event(line) {
            Event::Request(req) => assert_eq!(req.sender, "Jo \"the\" phone\nline"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn answer_line_is_one_json_object() {
        assert_eq!(answer_line(7, true), "{\"accept\":true,\"id\":7}\n");
        assert_eq!(answer_line(0, false), "{\"accept\":false,\"id\":0}\n");
    }

    #[test]
    fn argument_lists_match_the_cli() {
        let s = |args: Vec<OsString>| -> Vec<String> {
            args.into_iter().map(|a| a.into_string().unwrap()).collect()
        };
        assert_eq!(
            s(radio_up_args(630)),
            ["radio", "up", "--json", "--for", "630"]
        );
        assert_eq!(
            s(browse_args(20, true)),
            ["browse", "--json", "--seconds", "20"]
        );
        assert_eq!(
            s(browse_args(20, false)),
            ["browse", "--json", "--seconds", "20", "--no-ble"]
        );
        assert_eq!(
            s(receive_args(Path::new("/home/x/Downloads"))),
            ["receive", "--json", "--dir", "/home/x/Downloads"]
        );
        assert_eq!(
            s(send_args("abc", &[PathBuf::from("-odd.jpg")], false)),
            ["send", "--json", "--to", "abc", "--no-ble", "--", "-odd.jpg"]
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tuxdrop2-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_owly(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("owly");
        let _fork = FORK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Drives a child on a private executor until its stream ends.
    fn collect(rx: Receiver<Message>) -> Vec<Message> {
        gtk4::glib::MainContext::new().block_on(async move {
            let mut out = Vec::new();
            while let Ok(message) = rx.recv().await {
                let done = matches!(message, Message::Exited(_));
                out.push(message);
                if done {
                    break;
                }
            }
            out
        })
    }

    #[test]
    fn receive_round_trip_with_fake_owly() {
        let dir = scratch("receive");
        let bin = fake_owly(
            &dir,
            r#"echo '{"event":"ready"}'
echo '{"event":"request","id":1,"sender":"Studio MacBook","items":["a.jpg"],"timeout":15}'
echo 'looking around' >&2
read answer
case "$answer" in
  *'"accept":true'*) echo '{"event":"received","id":1,"paths":["/tmp/a.jpg"]}' ;;
  *) echo '{"event":"withdrawn","id":1}' ;;
esac
exit 0"#,
        );
        let (mut handle, rx) = spawn_with(&bin, &[]).unwrap();
        // Answer as soon as the request arrives, from the same thread that
        // reads: read the stream until the request, then answer.
        let mut seen = Vec::new();
        gtk4::glib::MainContext::new().block_on(async {
            while let Ok(message) = rx.recv().await {
                if let Message::Event(Event::Request(req)) = &message {
                    handle.answer(req.id, true).unwrap();
                    handle.close_input();
                }
                let done = matches!(message, Message::Exited(_));
                seen.push(message);
                if done {
                    break;
                }
            }
        });
        assert!(seen.contains(&Message::Event(Event::Ready)));
        assert!(seen.contains(&Message::Event(Event::Received {
            id: 1,
            paths: vec!["/tmp/a.jpg".into()],
        })));
        assert!(seen.contains(&Message::Diagnostic("looking around".into())));
        assert_eq!(seen.last(), Some(&Message::Exited(Some(0))));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn closing_input_declines_pending_requests() {
        let dir = scratch("decline");
        let bin = fake_owly(
            &dir,
            r#"echo '{"event":"request","id":4,"sender":"Studio MacBook","items":[],"timeout":15}'
read answer || true
echo '{"event":"withdrawn","id":4}'"#,
        );
        let (mut handle, rx) = spawn_with(&bin, &[]).unwrap();
        handle.close_input();
        let messages = collect(rx);
        assert!(messages.contains(&Message::Event(Event::Withdrawn { id: 4 })));
        assert!(handle.answer(4, true).is_err(), "input is closed after EOF");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn crash_mid_stream_reports_the_exit_status() {
        let dir = scratch("crash");
        let bin = fake_owly(
            &dir,
            r#"echo '{"event":"accepted"}'; echo 'boom' >&2; exit 3"#,
        );
        let (_handle, rx) = spawn_with(&bin, &[]).unwrap();
        let messages = collect(rx);
        // stdout and stderr are read on separate threads, so only the
        // per-stream order is fixed. Exit comes last, after both have drained.
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(messages.contains(&Message::Event(Event::Accepted)));
        assert!(messages.contains(&Message::Diagnostic("boom".into())));
        assert_eq!(messages.last(), Some(&Message::Exited(Some(3))));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn terminate_stops_a_long_running_child() {
        let dir = scratch("terminate");
        let bin = fake_owly(&dir, r#"echo '{"event":"ready"}'; exec sleep 30"#);
        let (handle, rx) = spawn_with(&bin, &[]).unwrap();
        gtk4::glib::MainContext::new().block_on(async {
            assert_eq!(rx.recv().await.unwrap(), Message::Event(Event::Ready));
        });
        handle.terminate().unwrap();
        let messages = collect(rx);
        // `exec` makes sleep the child itself, so SIGTERM ends it by signal.
        assert_eq!(messages.last(), Some(&Message::Exited(None)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn send_json_probe_reads_help_text() {
        let dir = scratch("probe");
        let yes = fake_owly(&dir, r#"echo "  --json  Emit JSON Lines""#);
        assert!(send_supports_json(&yes));
        let no = dir.join("old-owly");
        fs::write(&no, "#!/bin/sh\necho '  --to ID'\n").unwrap();
        fs::set_permissions(&no, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!send_supports_json(&no));
        assert!(!send_supports_json(&dir.join("missing")));
        let _ = fs::remove_dir_all(dir);
    }
}
