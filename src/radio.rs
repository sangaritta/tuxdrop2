//! One shared `owly radio up` process for every send and receive session.
//!
//! The radio is exclusive on the AX210 (Wi-Fi goes down while it is up), so it
//! is held only while something needs it. Each user holds a `Lease`. When the
//! last lease is dropped the process gets SIGTERM, which is owly's normal
//! cleanup and brings Wi-Fi back. Every start also passes `--for`, so owlyd
//! returns the radio by itself even if this app dies without cleaning up.

use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use async_channel::{bounded, Sender};
use gtk4::glib;

use crate::owly::{self, Event, Message};

/// How long a send window searches for devices before giving the radio back.
pub const SEARCH_SECONDS: u32 = 300;
/// Dead-man limit for a send window: a full search, then as long again for the
/// transfer. A send that outlives it gets the radio back.
pub const SEND_SECONDS: u32 = SEARCH_SECONDS + 300;
/// How long the receive switch stays on.
pub const RECEIVE_WINDOW_SECONDS: u32 = 600;
/// The radio outlives the receive window by this much, so the app's own
/// timer ends the session first and the dead-man limit is only a backstop.
pub const DEAD_MAN_MARGIN_SECONDS: u32 = 30;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    /// `owly radio up` was started and has not reported ready.
    Starting,
    Up,
    /// SIGTERM was sent; waiting for the process to exit (and Wi-Fi to return).
    Stopping,
}

#[derive(Default)]
struct Inner {
    state: State,
    users: usize,
    pid: Option<u32>,
    seconds: u32,
    waiters: Vec<Sender<Result<(), String>>>,
}

/// Shared handle to the radio. Cheap to clone; all clones share one state.
#[derive(Clone)]
pub struct Radio {
    bin: PathBuf,
    inner: Rc<RefCell<Inner>>,
    on_down: Rc<dyn Fn(String)>,
}

/// Proof that the caller wants the radio up. Dropping it releases the hold.
pub struct Lease {
    radio: Radio,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.radio.release();
    }
}

impl Radio {
    /// `on_down` is called when the radio stops while leases are still held,
    /// such as when `--for` runs out. Those leases are then useless.
    pub fn new(bin: PathBuf, on_down: impl Fn(String) + 'static) -> Self {
        Self {
            bin,
            inner: Rc::new(RefCell::new(Inner::default())),
            on_down: Rc::new(on_down),
        }
    }

    pub fn state(&self) -> State {
        self.inner.borrow().state
    }

    /// Takes a hold on the radio, starting it for `seconds` if it is down.
    /// Waits until owly reports ready, or returns why it could not start.
    pub async fn acquire(&self, seconds: u32) -> Result<Lease, String> {
        let (tx, rx) = bounded(1);
        let (wait, start) = {
            let mut inner = self.inner.borrow_mut();
            inner.users += 1;
            match inner.state {
                State::Up => (false, false),
                State::Idle => {
                    inner.state = State::Starting;
                    inner.seconds = seconds;
                    inner.waiters.push(tx);
                    (true, true)
                }
                // Starting: the running process will report ready for everyone.
                // Stopping: the process is exiting; the exit handler restarts it
                // for these waiters.
                State::Starting | State::Stopping => {
                    inner.waiters.push(tx);
                    (true, false)
                }
            }
        };
        if !wait {
            return Ok(Lease {
                radio: self.clone(),
            });
        }
        if start {
            if let Err(err) = self.spawn() {
                self.fail_waiters(format!("could not run owly: {err}"));
            }
        }
        match rx.recv().await {
            Ok(Ok(())) => Ok(Lease {
                radio: self.clone(),
            }),
            Ok(Err(err)) => {
                self.drop_user();
                Err(err)
            }
            Err(_) => {
                self.drop_user();
                Err("the radio stopped before it was ready".to_owned())
            }
        }
    }

    fn spawn(&self) -> io::Result<()> {
        let seconds = self.inner.borrow().seconds;
        let (handle, rx) = owly::spawn_with(&self.bin, &owly::radio_up_args(seconds))?;
        self.inner.borrow_mut().pid = Some(handle.pid());
        let radio = self.clone();
        glib::spawn_future_local(async move {
            // Keeps the control handle (and the child's stdin) alive for as long
            // as the process runs.
            let _handle = handle;
            // owly says why it failed on stderr; show that, not only the status.
            let mut said = None;
            while let Ok(message) = rx.recv().await {
                match message {
                    Message::Event(Event::Ready) => radio.mark_up(),
                    Message::Exited(code) => {
                        radio.mark_exited(code, said);
                        return;
                    }
                    Message::Diagnostic(line) => {
                        eprintln!("owly radio: {line}");
                        said = Some(line);
                    }
                    Message::Malformed(line) => eprintln!("owly radio (unparsed): {line}"),
                    Message::Event(_) => {}
                }
            }
            radio.mark_exited(None, None);
        });
        Ok(())
    }

    fn mark_up(&self) {
        let mut inner = self.inner.borrow_mut();
        if inner.state == State::Starting {
            inner.state = State::Up;
        }
        for waiter in inner.waiters.drain(..) {
            let _ = waiter.try_send(Ok(()));
        }
    }

    fn mark_exited(&self, code: Option<i32>, said: Option<String>) {
        let mut reason = match code {
            Some(0) => "The radio turned off.".to_owned(),
            Some(status) => format!("owly radio exited with status {status}."),
            None => "owly radio was stopped by a signal.".to_owned(),
        };
        if let (Some(said), true) = (said, code != Some(0)) {
            reason = format!("{reason}\n{said}");
        }
        let (restart, notify_down) = {
            let mut inner = self.inner.borrow_mut();
            let previous = inner.state;
            inner.pid = None;
            inner.state = State::Idle;
            match previous {
                State::Starting => {
                    for waiter in inner.waiters.drain(..) {
                        let _ = waiter.try_send(Err(reason.clone()));
                    }
                    (false, false)
                }
                State::Up => (false, inner.users > 0),
                State::Stopping if !inner.waiters.is_empty() => {
                    inner.state = State::Starting;
                    (true, false)
                }
                State::Stopping | State::Idle => (false, false),
            }
        };
        if restart {
            if let Err(err) = self.spawn() {
                self.fail_waiters(format!("could not run owly: {err}"));
            }
        }
        if notify_down {
            (self.on_down)(reason);
        }
    }

    /// Fails everyone waiting for a start that cannot happen.
    fn fail_waiters(&self, reason: String) {
        let mut inner = self.inner.borrow_mut();
        inner.state = State::Idle;
        for waiter in inner.waiters.drain(..) {
            let _ = waiter.try_send(Err(reason.clone()));
        }
    }

    fn drop_user(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.users = inner.users.saturating_sub(1);
    }

    /// Stops the radio now, whoever holds it. Used when the app shuts down.
    pub fn stop_now(&self) {
        let pid = {
            let mut inner = self.inner.borrow_mut();
            if matches!(inner.state, State::Up | State::Starting) {
                inner.state = State::Stopping;
                inner.pid
            } else {
                None
            }
        };
        if let Some(pid) = pid {
            let _ = owly::terminate_pid(pid);
        }
    }

    fn release(&self) {
        let pid = {
            let mut inner = self.inner.borrow_mut();
            inner.users = inner.users.saturating_sub(1);
            if inner.users == 0 && inner.state == State::Up {
                inner.state = State::Stopping;
                inner.pid
            } else {
                None
            }
        };
        if let Some(pid) = pid {
            if let Err(err) = owly::terminate_pid(pid) {
                eprintln!("could not stop owly radio (pid {pid}): {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    /// Runs `future` with a private main context that is also the thread
    /// default, so `spawn_future_local` inside the radio has somewhere to run.
    fn run<F: std::future::Future>(future: F) -> F::Output {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| ctx.block_on(future))
            .expect("thread default main context")
    }

    /// Lets the main loop run for `millis`, so reader futures make progress.
    async fn pump(millis: u64) {
        glib::timeout_future(Duration::from_millis(millis)).await;
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tuxdrop2-radio-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A stand-in for `owly radio up`: logs each start, then runs `body`.
    fn fake_radio(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("owly");
        let log = dir.join("starts.log");
        let _fork = crate::owly::FORK_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        fs::write(
            &path,
            format!("#!/bin/sh\necho start >> '{}'\n{body}\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn starts(dir: &Path) -> usize {
        fs::read_to_string(dir.join("starts.log"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    #[test]
    fn shared_lease_starts_one_process_and_releases_it_at_the_end() {
        let dir = scratch("shared");
        let bin = fake_radio(&dir, r#"echo '{"event":"ready"}'; exec sleep 30"#);
        let radio = Radio::new(bin, |_| {});
        run(async {
            let first = radio.acquire(60).await.expect("first lease");
            assert_eq!(radio.state(), State::Up);
            let second = radio.acquire(60).await.expect("second lease");
            assert_eq!(starts(&dir), 1, "the second user reuses the radio");

            drop(first);
            assert_eq!(radio.state(), State::Up, "still held by the second user");
            drop(second);
            assert_eq!(radio.state(), State::Stopping);
            for _ in 0..200 {
                if radio.state() == State::Idle {
                    break;
                }
                pump(10).await;
            }
            assert_eq!(radio.state(), State::Idle, "SIGTERM ends the radio process");
        });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_start_reports_the_error_and_drops_the_hold() {
        let dir = scratch("failed");
        let bin = fake_radio(&dir, "exit 4");
        let radio = Radio::new(bin, |_| {});
        run(async {
            let err = radio.acquire(60).await.err().expect("start must fail");
            assert!(err.contains("status 4"), "{err}");
            assert_eq!(radio.state(), State::Idle);
            assert_eq!(radio.inner.borrow().users, 0);
        });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn running_out_of_time_tells_the_holders() {
        let dir = scratch("deadman");
        let bin = fake_radio(&dir, r#"echo '{"event":"ready"}'; sleep 0.2; exit 0"#);
        let went_down = Rc::new(Cell::new(false));
        let flag = went_down.clone();
        let radio = Radio::new(bin, move |_| flag.set(true));
        run(async {
            let _lease = radio.acquire(1).await.expect("lease");
            for _ in 0..300 {
                if went_down.get() {
                    break;
                }
                pump(10).await;
            }
            assert!(
                went_down.get(),
                "on_down runs when the radio ends under a holder"
            );
            assert_eq!(radio.state(), State::Idle);
        });
        let _ = fs::remove_dir_all(dir);
    }
}
