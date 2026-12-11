//! The receiving side: the HTTPS server other devices talk to.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming as Body;
use hyper::header::{CONNECTION, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ServerConfig;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use super::proto::{self, FileInfo, Info, Peer, PrepareUpload, Prepared};
use super::{random_id, tls, Event, Shared, State};

/// How long the user has to answer before the request counts as declined.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(300);
/// An accepted transfer with no data for this long is abandoned.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 256;
/// A request lists every file, and may carry thumbnails.
const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 10_000;

#[derive(Debug, Clone, Copy)]
pub(super) enum Decision {
    Accept,
    Decline,
    Cancelled,
}

pub(super) enum Incoming {
    /// Waiting for the user.
    Pending {
        request: u64,
        ip: IpAddr,
        decide: Option<oneshot::Sender<Decision>>,
    },
    Session(Session),
}

pub(super) struct Session {
    id: String,
    request: u64,
    ip: IpAddr,
    dir: PathBuf,
    files: HashMap<String, Wanted>,
    saved: Vec<PathBuf>,
    last_activity: Instant,
    /// Dropped with the session, which stops the uploads still running.
    alive: watch::Sender<()>,
}

struct Wanted {
    token: String,
    info: FileInfo,
    path: PathBuf,
    started: bool,
    done: bool,
}

/// Records the user's answer, if that request is still waiting.
pub(super) fn decide(state: &mut State, wanted: u64, decision: Decision) {
    if let Some(Incoming::Pending {
        request, decide, ..
    }) = &mut state.incoming
    {
        if *request == wanted {
            if let Some(decide) = decide.take() {
                let _ = decide.send(decision);
            }
        }
    }
}

/// Forgets the transfer under way, returning what the UI should hear about it.
pub(super) fn abandon(state: &mut State) -> Option<Event> {
    Some(match state.incoming.take()? {
        Incoming::Pending { request, .. } => Event::Withdrawn { id: request },
        Incoming::Session(session) => Event::Failed {
            id: session.request,
            reason: "Receiving was turned off.".to_owned(),
        },
    })
}

/// Who is at the other end of a connection.
struct Caller {
    ip: IpAddr,
    /// Of the client certificate, if one was shown.
    fingerprint: Option<String>,
}

impl Caller {
    /// Whether the identity claimed in a message fits the certificate.
    fn may_claim(&self, fingerprint: &str) -> bool {
        self.fingerprint
            .as_ref()
            .is_none_or(|real| real.eq_ignore_ascii_case(fingerprint))
    }
}

pub(super) async fn serve(shared: Arc<Shared>, listener: TcpListener, tls: Arc<ServerConfig>) {
    let acceptor = TlsAcceptor::from(tls);
    // Aborting this task drops the set, which closes every connection.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            // When full, newcomers wait their turn instead of being reset.
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => match accepted {
                Ok((tcp, address)) => {
                    connections.spawn(connection(shared.clone(), acceptor.clone(), tcp, address));
                }
                // Out of file descriptors, say. Don't spin on it.
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn connection(
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    tcp: tokio::net::TcpStream,
    address: SocketAddr,
) {
    let Ok(Ok(stream)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await else {
        return;
    };
    let fingerprint = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| tls::fingerprint(cert));
    let caller = Arc::new(Caller {
        ip: address.ip(),
        fingerprint,
    });
    let service = service_fn(move |request| {
        let (shared, caller) = (shared.clone(), caller.clone());
        async move { Ok::<_, Infallible>(route(&shared, &caller, request).await) }
    });
    // An error here is the other side going away.
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

type Reply = Response<Full<Bytes>>;

fn json(status: StatusCode, value: &impl Serialize) -> Reply {
    let body = serde_json::to_vec(value).unwrap_or_default();
    let mut reply = Response::new(Full::new(Bytes::from(body)));
    *reply.status_mut() = status;
    reply.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    reply
}

fn message(status: StatusCode, text: &str) -> Reply {
    json(status, &serde_json::json!({ "message": text }))
}

fn empty(status: StatusCode) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::new()));
    *reply.status_mut() = status;
    reply
}

async fn route(shared: &Arc<Shared>, caller: &Caller, request: Request<Body>) -> Reply {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let query = parse_query(request.uri().query().unwrap_or_default());
    let is = |m: Method, endpoint: &str| method == m && path == proto::path(endpoint);

    if is(Method::GET, "info") {
        close(json(StatusCode::OK, &shared.info()))
    } else if is(Method::POST, "register") {
        close(register(shared, caller, request).await)
    } else if is(Method::POST, "prepare-upload") {
        prepare_upload(shared, caller, request).await
    } else if is(Method::POST, "upload") {
        upload(shared, caller, &query, request).await
    } else if is(Method::POST, "cancel") {
        cancel(shared, caller, query.get("sessionId"))
    } else {
        message(StatusCode::NOT_FOUND, "Not found")
    }
}

/// One question, one connection. The LocalSend app registers many times over
/// on a machine with several network interfaces, and would keep every one open.
fn close(mut reply: Reply) -> Reply {
    reply
        .headers_mut()
        .insert(CONNECTION, hyper::header::HeaderValue::from_static("close"));
    reply
}

async fn read_json<T: serde::de::DeserializeOwned>(request: Request<Body>) -> Option<T> {
    let body = Limited::new(request.into_body(), MAX_JSON)
        .collect()
        .await
        .ok()?;
    serde_json::from_slice(&body.to_bytes()).ok()
}

async fn register(shared: &Arc<Shared>, caller: &Caller, request: Request<Body>) -> Reply {
    let Some(info) = read_json::<Info>(request).await else {
        return message(StatusCode::BAD_REQUEST, "Invalid body");
    };
    // An HTTPS device must prove it holds the certificate it names. Plain
    // HTTP devices have no certificate and name a random string.
    let proven = match caller.fingerprint {
        Some(_) => caller.may_claim(&info.fingerprint),
        None => info.protocol.as_deref() == Some("http"),
    };
    if proven {
        if let Some(peer) = Peer::new(&info, caller.ip) {
            shared.sighted(&peer);
        }
    }
    json(StatusCode::OK, &shared.info())
}

/// Withdraws a request that is still waiting when its handler goes away: the
/// sender closed the connection, or nobody answered in time. Whoever else takes
/// a request out of the state reports it themselves.
struct Asking<'a> {
    shared: &'a Shared,
    request: u64,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state();
            if !matches!(&state.incoming, Some(Incoming::Pending { request, .. }) if *request == self.request)
            {
                return;
            }
            state.incoming = None;
        }
        self.shared.emit(Event::Withdrawn { id: self.request });
    }
}

async fn prepare_upload(shared: &Arc<Shared>, caller: &Caller, request: Request<Body>) -> Reply {
    let Some(body) = read_json::<PrepareUpload>(request).await else {
        return message(StatusCode::BAD_REQUEST, "Invalid body");
    };
    if !caller.may_claim(&body.info.fingerprint) {
        return message(StatusCode::FORBIDDEN, "Fingerprint mismatch");
    }
    if body.files.is_empty() || body.files.len() > MAX_FILES {
        return message(StatusCode::BAD_REQUEST, "Invalid body");
    }
    let mut files = Vec::with_capacity(body.files.len());
    for (id, info) in body.files {
        let Some(path) = proto::safe_relative_path(&info.file_name) else {
            return message(StatusCode::BAD_REQUEST, "Invalid file name");
        };
        files.push((id, info, path));
    }
    files.sort_by(|a, b| a.2.cmp(&b.2));
    let names = files
        .iter()
        .map(|(_, _, path)| path.to_string_lossy().into_owned())
        .collect();
    let size = files
        .iter()
        .fold(0u64, |sum, (_, info, _)| sum.saturating_add(info.size));

    let (decide, decided) = oneshot::channel();
    let id = shared.new_id();
    {
        let mut state = shared.state();
        if state.download_dir.is_none() {
            return message(StatusCode::FORBIDDEN, "Rejected");
        }
        if state.incoming.is_some() {
            return message(StatusCode::CONFLICT, "Blocked by another session");
        }
        state.incoming = Some(Incoming::Pending {
            request: id,
            ip: caller.ip,
            decide: Some(decide),
        });
    }
    let _asking = Asking {
        shared,
        request: id,
    };
    shared.emit(Event::Request {
        id,
        sender: proto::display_name(&body.info.alias),
        files: names,
        size,
    });

    let decision = tokio::time::timeout(ANSWER_TIMEOUT, decided).await;
    let decision = match decision {
        Ok(Ok(decision)) => decision,
        // Receiving was turned off, or nobody answered.
        _ => return message(StatusCode::FORBIDDEN, "Rejected"),
    };
    match decision {
        Decision::Cancelled => return message(StatusCode::FORBIDDEN, "Cancelled by sender"),
        Decision::Decline => {
            shared.state().incoming = None;
            return message(StatusCode::FORBIDDEN, "Rejected");
        }
        Decision::Accept => {}
    }

    let mut state = shared.state();
    let Some(dir) = state.download_dir.clone() else {
        return message(StatusCode::FORBIDDEN, "Rejected");
    };
    let session_id = random_id();
    let mut tokens = HashMap::new();
    let wanted = files
        .into_iter()
        .map(|(file_id, info, path)| {
            let token = random_id();
            tokens.insert(file_id.clone(), token.clone());
            let wanted = Wanted {
                token,
                info,
                path,
                started: false,
                done: false,
            };
            (file_id, wanted)
        })
        .collect();
    state.incoming = Some(Incoming::Session(Session {
        id: session_id.clone(),
        request: id,
        ip: caller.ip,
        dir,
        files: wanted,
        saved: Vec::new(),
        last_activity: Instant::now(),
        alive: watch::Sender::new(()),
    }));
    drop(state);
    tokio::spawn(watch_for_silence(shared.clone(), id));

    json(
        StatusCode::OK,
        &Prepared {
            session_id,
            files: tokens,
        },
    )
}

fn session_of(state: &mut State, request: u64) -> Option<&mut Session> {
    match &mut state.incoming {
        Some(Incoming::Session(session)) if session.request == request => Some(session),
        _ => None,
    }
}

/// Ends a session with a failure, once.
fn fail(shared: &Shared, request: u64, reason: &str) {
    {
        let mut state = shared.state();
        if session_of(&mut state, request).is_none() {
            return;
        }
        state.incoming = None;
    }
    shared.emit(Event::Failed {
        id: request,
        reason: reason.to_owned(),
    });
}

async fn watch_for_silence(shared: Arc<Shared>, request: u64) {
    loop {
        tokio::time::sleep(IDLE_TIMEOUT / 8).await;
        let idle = match session_of(&mut shared.state(), request) {
            Some(session) => session.last_activity.elapsed(),
            None => return,
        };
        if idle >= IDLE_TIMEOUT {
            fail(&shared, request, "The sender stopped responding.");
            return;
        }
    }
}

/// One file being written. If it is dropped before it finishes, the whole
/// transfer fails.
struct Upload {
    shared: Arc<Shared>,
    request: u64,
    reason: String,
    finished: bool,
}

impl Drop for Upload {
    fn drop(&mut self) {
        if !self.finished {
            fail(&self.shared, self.request, &self.reason);
        }
    }
}

/// Removes the partial file unless it was moved into place.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn upload(
    shared: &Arc<Shared>,
    caller: &Caller,
    query: &HashMap<String, String>,
    request: Request<Body>,
) -> Reply {
    let (Some(session_id), Some(file_id), Some(token)) = (
        query.get("sessionId"),
        query.get("fileId"),
        query.get("token"),
    ) else {
        return message(StatusCode::BAD_REQUEST, "Missing parameters");
    };

    let (number, dir, relative, info, mut alive) = {
        let mut state = shared.state();
        let Some(Incoming::Session(session)) = &mut state.incoming else {
            return message(StatusCode::CONFLICT, "No session");
        };
        if session.id != *session_id || session.ip != caller.ip {
            return message(StatusCode::FORBIDDEN, "Invalid token or IP address");
        }
        let alive = session.alive.subscribe();
        let Some(wanted) = session.files.get_mut(file_id) else {
            return message(StatusCode::FORBIDDEN, "Invalid token or IP address");
        };
        if wanted.token != *token {
            return message(StatusCode::FORBIDDEN, "Invalid token or IP address");
        }
        if wanted.started {
            return message(StatusCode::CONFLICT, "Already uploading");
        }
        wanted.started = true;
        (
            session.request,
            session.dir.clone(),
            wanted.path.clone(),
            wanted.info.clone(),
            alive,
        )
    };

    let mut upload = Upload {
        shared: shared.clone(),
        request: number,
        reason: "The connection was lost.".to_owned(),
        finished: false,
    };
    let written = tokio::select! {
        written = receive_file(shared, number, request.into_body(), &dir, &relative, &info) => written,
        _ = alive.changed() => return message(StatusCode::CONFLICT, "Cancelled"),
    };
    let path = match written {
        Ok(path) => path,
        Err(err) => {
            upload.reason = format!("Couldn't save {}: {err}", relative.display());
            return message(StatusCode::INTERNAL_SERVER_ERROR, "Couldn't save the file");
        }
    };
    upload.finished = true;

    let complete = {
        let mut state = shared.state();
        let Some(session) = session_of(&mut state, number) else {
            return message(StatusCode::CONFLICT, "Cancelled");
        };
        if let Some(wanted) = session.files.get_mut(file_id) {
            wanted.done = true;
        }
        session.saved.push(path);
        if session.files.values().all(|file| file.done) {
            let saved = std::mem::take(&mut session.saved);
            state.incoming = None;
            Some(saved)
        } else {
            None
        }
    };
    if let Some(paths) = complete {
        shared.emit(Event::Received { id: number, paths });
    }
    empty(StatusCode::OK)
}

/// Writes the body next to its destination under a temporary name, checks it,
/// then gives it a name that doesn't replace anything.
async fn receive_file(
    shared: &Shared,
    request: u64,
    mut body: Body,
    dir: &Path,
    relative: &Path,
    info: &FileInfo,
) -> io::Result<PathBuf> {
    let target = dir.join(relative);
    let parent = target.parent().unwrap_or(dir);
    tokio::fs::create_dir_all(parent).await?;
    let partial = Partial(parent.join(format!(".tuxdrop2-{}.part", random_id())));
    let mut file = tokio::fs::File::create_new(&partial.0).await?;

    let mut digest = Sha256::new();
    let mut length = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(io::Error::other)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        length += data.len() as u64;
        if length > info.size {
            return Err(io::Error::other("more data than announced"));
        }
        digest.update(&data);
        file.write_all(&data).await?;
        if let Some(session) = session_of(&mut shared.state(), request) {
            session.last_activity = Instant::now();
        }
    }
    file.flush().await?;
    if length != info.size {
        return Err(io::Error::other("the file arrived incomplete"));
    }
    if let Some(expected) = &info.sha256 {
        if !tls::hex_upper(&digest.finalize()).eq_ignore_ascii_case(expected) {
            return Err(io::Error::other("the checksum does not match"));
        }
    }
    drop(file);
    place(&partial.0, &target)
}

/// `report.pdf`, then `report (1).pdf`, and so on.
fn numbered(target: &Path, n: u32) -> PathBuf {
    if n == 0 {
        return target.to_owned();
    }
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let name = match target.extension() {
        Some(extension) => format!("{stem} ({n}).{}", extension.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    target.with_file_name(name)
}

/// Moves `from` to `target`, or to a numbered variant of it that is free.
fn place(from: &Path, target: &Path) -> io::Result<PathBuf> {
    for n in 0..1000 {
        let candidate = numbered(target, n);
        // A hard link never replaces an existing file.
        match std::fs::hard_link(from, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            // This filesystem has no hard links.
            Err(_) if !candidate.exists() => {
                std::fs::rename(from, &candidate)?;
                return Ok(candidate);
            }
            Err(_) => {}
        }
    }
    Err(io::Error::other("too many files with this name"))
}

fn cancel(shared: &Shared, caller: &Caller, session_id: Option<&String>) -> Reply {
    let cancelled = {
        let mut state = shared.state();
        match &mut state.incoming {
            Some(Incoming::Pending {
                request,
                ip,
                decide,
            }) if *ip == caller.ip => {
                let request = *request;
                if let Some(decide) = decide.take() {
                    let _ = decide.send(Decision::Cancelled);
                }
                state.incoming = None;
                Some((request, true))
            }
            Some(Incoming::Session(session))
                if session.ip == caller.ip && session_id.is_none_or(|id| *id == session.id) =>
            {
                let request = session.request;
                state.incoming = None;
                Some((request, false))
            }
            _ => None,
        }
    };
    match cancelled {
        Some((id, true)) => shared.emit(Event::Withdrawn { id }),
        Some((id, false)) => shared.emit(Event::Failed {
            id,
            reason: "The sender cancelled.".to_owned(),
        }),
        None => return message(StatusCode::FORBIDDEN, "No permission"),
    }
    empty(StatusCode::OK)
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), percent_decode(value)))
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| value.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
