//! LocalSend support: send to and receive from the LocalSend app on phones and
//! computers on the same network. Unlike AirDrop it needs no radio, so Wi-Fi
//! stays up.
//!
//! Nothing here touches GTK. A small tokio runtime does the networking and
//! reports back on async channels, which the UI drains on the GLib main loop.
//! The HTTPS server and the discovery socket only exist while receiving is on
//! or a search is running.

mod client;
mod discovery;
mod proto;
mod server;
mod tls;

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_channel::{Receiver, Sender};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

pub use proto::Peer;

use crate::localsend::server::{Decision, Incoming};
use crate::localsend::tls::Identity;

/// News about files coming in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Answer with [`LocalSend::answer`].
    Request {
        id: u64,
        sender: String,
        files: Vec<String>,
        size: u64,
    },
    /// The sender gave up before an answer.
    Withdrawn {
        id: u64,
    },
    Received {
        id: u64,
        paths: Vec<PathBuf>,
    },
    Failed {
        id: u64,
        reason: String,
    },
}

/// News about files going out. The last three end the transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sending {
    /// The other device is asking its user.
    Waiting,
    Progress {
        sent: u64,
        total: u64,
    },
    Delivered,
    Declined,
    Failed(String),
}

/// A search for devices. Dropping it ends the search.
pub struct Search {
    shared: Arc<Shared>,
    id: u64,
    announcer: AbortHandle,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.announcer.abort();
        self.shared.state().searches.remove(&self.id);
        self.shared.reconcile_or_log();
    }
}

/// A transfer on its way. Dropping it cancels the transfer.
pub struct Transfer {
    _cancel: oneshot::Sender<()>,
}

pub struct LocalSend {
    shared: Arc<Shared>,
    /// Owns the threads everything above runs on.
    _runtime: Runtime,
}

struct Shared {
    identity: Identity,
    /// The name other devices show.
    alias: String,
    runtime: Handle,
    events: Sender<Event>,
    next_id: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// `Some` while receiving is on.
    download_dir: Option<PathBuf>,
    searches: HashMap<u64, Sender<Peer>>,
    service: Option<Service>,
    /// One incoming transfer at a time.
    incoming: Option<Incoming>,
}

/// The listeners, while they run.
struct Service {
    port: u16,
    tasks: Vec<AbortHandle>,
}

impl Drop for Service {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl LocalSend {
    /// `dir` keeps this device's certificate. Nothing is opened on the network
    /// until receiving or a search starts.
    pub fn new(dir: &Path, alias: &str) -> io::Result<(Self, Receiver<Event>)> {
        let identity = Identity::load_or_create(dir)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("localsend")
            .enable_all()
            .build()?;
        let (events, rx) = async_channel::unbounded();
        let shared = Arc::new(Shared {
            identity,
            alias: proto::display_name(alias),
            runtime: runtime.handle().clone(),
            events,
            next_id: AtomicU64::new(1),
            state: Mutex::new(State::default()),
        });
        let this = Self {
            shared,
            _runtime: runtime,
        };
        Ok((this, rx))
    }

    /// Turns receiving on, saving into `dir`, or off with `None`. Turning it
    /// off also drops a transfer that is under way.
    pub fn set_receiving(&self, dir: Option<PathBuf>) -> io::Result<()> {
        let on = dir.is_some();
        let abandoned = {
            let mut state = self.shared.state();
            state.download_dir = dir;
            if on {
                None
            } else {
                server::abandon(&mut state)
            }
        };
        if let Some(event) = abandoned {
            self.shared.emit(event);
        }
        if let Err(err) = self.shared.reconcile() {
            self.shared.state().download_dir = None;
            return Err(err);
        }
        if on {
            let shared = self.shared.clone();
            self.shared
                .runtime
                .spawn(async move { discovery::announce_burst(&shared).await });
        }
        Ok(())
    }

    /// Looks for devices. Each is reported again every few seconds for as long
    /// as it keeps answering.
    pub fn search(&self) -> io::Result<(Search, Receiver<Peer>)> {
        let (tx, rx) = async_channel::unbounded();
        let id = self.shared.new_id();
        self.shared.state().searches.insert(id, tx);
        if let Err(err) = self.shared.reconcile() {
            self.shared.state().searches.remove(&id);
            return Err(err);
        }
        let shared = self.shared.clone();
        let announcer = self
            .shared
            .runtime
            .spawn(async move { discovery::announce_repeatedly(&shared).await })
            .abort_handle();
        let search = Search {
            shared: self.shared.clone(),
            id,
            announcer,
        };
        Ok((search, rx))
    }

    /// Sends files and folders to `peer`.
    pub fn send(&self, peer: Peer, paths: Vec<PathBuf>) -> (Transfer, Receiver<Sending>) {
        let (tx, rx) = async_channel::unbounded();
        let (cancel, cancelled) = oneshot::channel();
        let shared = self.shared.clone();
        self.shared
            .runtime
            .spawn(async move { client::send(&shared, &peer, paths, tx, cancelled).await });
        (Transfer { _cancel: cancel }, rx)
    }

    /// Accepts or declines a [`Event::Request`].
    pub fn answer(&self, request: u64, accept: bool) {
        let decision = if accept {
            Decision::Accept
        } else {
            Decision::Decline
        };
        server::decide(&mut self.shared.state(), request, decision);
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves nothing half-written.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn new_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn emit(&self, event: Event) {
        // Fails only when the app is shutting down.
        let _ = self.events.try_send(event);
    }

    /// Passes a device on to every running search.
    fn sighted(&self, peer: &Peer) {
        if peer.fingerprint == self.identity.fingerprint {
            return;
        }
        for search in self.state().searches.values() {
            let _ = search.try_send(peer.clone());
        }
    }

    /// Our own description, as sent to other devices.
    fn info(&self) -> proto::Info {
        proto::Info {
            alias: self.alias.clone(),
            version: proto::VERSION.to_owned(),
            device_model: Some("Linux".to_owned()),
            device_type: Some("desktop".to_owned()),
            fingerprint: self.identity.fingerprint.clone(),
            ..Default::default()
        }
    }

    /// The port the server is listening on.
    fn port(&self) -> Option<u16> {
        self.state().service.as_ref().map(|service| service.port)
    }

    /// Opens or closes the listeners to match what is wanted of them.
    fn reconcile(self: &Arc<Self>) -> io::Result<()> {
        let mut state = self.state();
        let wanted = state.download_dir.is_some() || !state.searches.is_empty();
        if !wanted {
            state.service = None;
        } else if state.service.is_none() {
            state.service = Some(self.start_service()?);
        }
        Ok(())
    }

    fn reconcile_or_log(self: &Arc<Self>) {
        if let Err(err) = self.reconcile() {
            eprintln!("tuxdrop2: LocalSend: {err}");
        }
    }

    fn start_service(self: &Arc<Self>) -> io::Result<Service> {
        // The LocalSend app may hold the usual port. Any port works, because
        // we tell the others which one to use.
        let listener = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, proto::PORT))
            .or_else(|_| std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr().map(|a: SocketAddr| a.port())?;
        let tls = self.identity.server_config().map_err(io::Error::other)?;

        let _entered = self.runtime.enter();
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let mut tasks =
            vec![tokio::spawn(server::serve(self.clone(), listener, tls)).abort_handle()];
        match discovery::socket() {
            Ok(socket) => {
                tasks.push(tokio::spawn(discovery::listen(self.clone(), socket)).abort_handle());
            }
            // Devices still find us by answering our announcements.
            Err(err) => eprintln!("tuxdrop2: LocalSend discovery: {err}"),
        }
        Ok(Service { port, tasks })
    }
}

/// A random hex string, for session ids, tokens and temporary names.
fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system has a random source");
    tls::hex_upper(&bytes)
}

#[cfg(test)]
mod tests;
