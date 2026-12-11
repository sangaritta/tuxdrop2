//! The sending side, and the one request discovery makes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_channel::Sender;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsConnector;

use super::proto::{self, FileInfo, Info, Peer, PrepareUpload, Prepared};
use super::tls::Identity;
use super::{random_id, Sending, Shared};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REPLY: usize = 4 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;
const MAX_FILES: usize = 10_000;

/// One request on a connection of its own. An HTTPS peer must show the
/// certificate it was discovered with.
async fn exchange<B>(
    identity: &Identity,
    peer: &Peer,
    path: &str,
    length: u64,
    content_type: &str,
    body: B,
) -> Result<(StatusCode, Bytes), String>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let address = std::net::SocketAddr::new(peer.ip, peer.port);
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| "The device didn't answer.".to_owned())?
        .map_err(|err| format!("Couldn't connect: {err}"))?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(HOST, address.to_string())
        .header(CONTENT_LENGTH, length)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .map_err(|err| err.to_string())?;
    if !peer.https {
        return over(tcp, request).await;
    }
    let config = identity
        .client_config(Some(&peer.fingerprint))
        .map_err(|err| err.to_string())?;
    let handshake = TlsConnector::from(config).connect(ServerName::from(peer.ip), tcp);
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .map_err(|_| "The device didn't answer.".to_owned())?
        .map_err(|err| format!("Couldn't make a secure connection: {err}"))?;
    over(tls, request).await
}

async fn over<S, B>(stream: S, request: Request<B>) -> Result<(StatusCode, Bytes), String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let lost = |err: hyper::Error| format!("The connection was lost: {err}");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(lost)?;
    let connection = tokio::spawn(connection);
    // Dropping the future, as a cancel does, must close the socket too.
    let _closer = AbortOnDrop(connection.abort_handle());
    let response = sender.send_request(request).await.map_err(lost)?;
    let status = response.status();
    let body = Limited::new(response.into_body(), MAX_REPLY)
        .collect()
        .await
        .map_err(|err| format!("The connection was lost: {err}"))?
        .to_bytes();
    Ok((status, body))
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn post_json(
    identity: &Identity,
    peer: &Peer,
    path: &str,
    body: Vec<u8>,
) -> Result<(StatusCode, Bytes), String> {
    let length = body.len() as u64;
    let body = Full::new(Bytes::from(body));
    exchange(identity, peer, path, length, "application/json", body).await
}

/// Tells `peer` we exist, which is how one answers an announcement.
pub(super) async fn register(shared: &Shared, peer: &Peer, info: &Info) -> Result<(), String> {
    let body = serde_json::to_vec(info).map_err(|err| err.to_string())?;
    let path = proto::path("register");
    let request = post_json(&shared.identity, peer, &path, body);
    let (status, _) = tokio::time::timeout(REGISTER_TIMEOUT, request)
        .await
        .map_err(|_| "timed out".to_owned())??;
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("status {status}"))
    }
}

/// Runs one transfer to its end, which it reports on `events`.
pub(super) async fn send(
    shared: &Arc<Shared>,
    peer: &Peer,
    paths: Vec<PathBuf>,
    events: Sender<Sending>,
    cancelled: oneshot::Receiver<()>,
) {
    // Set once the receiver has accepted, for telling it we stopped.
    let session = Mutex::new(None::<String>);
    // Set while the receiver may be holding something open for us.
    let asked = Mutex::new(false);
    let transfer = transfer(shared, peer, paths, &events, &session, &asked);
    let end = tokio::select! {
        end = transfer => Some(end),
        _ = cancelled => None,
    };
    let abandoned = match &end {
        Some(Sending::Delivered | Sending::Declined) => false,
        _ => *asked.lock().unwrap(),
    };
    if abandoned {
        let mut path = proto::path("cancel");
        if let Some(id) = session.lock().unwrap().as_deref() {
            path = format!("{path}?sessionId={}", percent_encode(id));
        }
        let tell = post_json(&shared.identity, peer, &path, Vec::new());
        let _ = tokio::time::timeout(CANCEL_TIMEOUT, tell).await;
    }
    if let Some(end) = end {
        let _ = events.send(end).await;
    }
}

struct Outgoing {
    id: String,
    path: PathBuf,
    name: String,
    size: u64,
}

async fn transfer(
    shared: &Arc<Shared>,
    peer: &Peer,
    paths: Vec<PathBuf>,
    events: &Sender<Sending>,
    session: &Mutex<Option<String>>,
    asked: &Mutex<bool>,
) -> Sending {
    let collected = tokio::task::spawn_blocking(move || collect(&paths)).await;
    let files = match collected {
        Ok(Ok(files)) => files,
        Ok(Err(err)) => return Sending::Failed(err),
        Err(err) => return Sending::Failed(err.to_string()),
    };
    let total = files.iter().map(|file| file.size).sum();

    let mut info = shared.info();
    info.port = Some(shared.port().unwrap_or(proto::PORT));
    info.protocol = Some("https".to_owned());
    let listed: HashMap<_, _> = files
        .iter()
        .map(|file| {
            let info = FileInfo {
                id: file.id.clone(),
                file_name: file.name.clone(),
                size: file.size,
                file_type: mime_type(&file.name).to_owned(),
                sha256: None,
            };
            (file.id.clone(), info)
        })
        .collect();
    let body = match serde_json::to_vec(&PrepareUpload {
        info,
        files: listed,
    }) {
        Ok(body) => body,
        Err(err) => return Sending::Failed(err.to_string()),
    };

    let _ = events.send(Sending::Waiting).await;
    *asked.lock().unwrap() = true;
    let reply = post_json(&shared.identity, peer, &proto::path("prepare-upload"), body).await;
    let (status, reply) = match reply {
        Ok(reply) => reply,
        Err(err) => return Sending::Failed(err),
    };
    let prepared = match status {
        StatusCode::OK => match serde_json::from_slice::<Prepared>(&reply) {
            Ok(prepared) => prepared,
            Err(err) => return Sending::Failed(format!("Unexpected reply: {err}")),
        },
        // The receiver wants none of the files, e.g. it took the text itself.
        StatusCode::NO_CONTENT => return Sending::Delivered,
        StatusCode::FORBIDDEN => return Sending::Declined,
        other => return Sending::Failed(refusal(other)),
    };
    *session.lock().unwrap() = Some(prepared.session_id.clone());

    let wanted: Vec<_> = files
        .iter()
        .filter_map(|file| Some((file, prepared.files.get(&file.id)?)))
        .collect();
    let total = if wanted.len() == files.len() {
        total
    } else {
        wanted.iter().map(|(file, _)| file.size).sum()
    };
    let mut sent = 0;
    let _ = events.send(Sending::Progress { sent, total }).await;
    for (file, token) in wanted {
        let path = format!(
            "{}?sessionId={}&fileId={}&token={}",
            proto::path("upload"),
            percent_encode(&prepared.session_id),
            percent_encode(&file.id),
            percent_encode(token),
        );
        let body = match FileBody::open(&file.path, file.size, sent, total, events.clone()).await {
            Ok(body) => body,
            Err(err) => return Sending::Failed(format!("Couldn't read {}: {err}", file.name)),
        };
        let upload = exchange(
            &shared.identity,
            peer,
            &path,
            file.size,
            "application/octet-stream",
            body,
        )
        .await;
        match upload {
            Ok((status, _)) if status.is_success() => {}
            Ok((status, _)) => return Sending::Failed(refusal(status)),
            Err(err) => return Sending::Failed(err),
        }
        sent += file.size;
        let _ = events.send(Sending::Progress { sent, total }).await;
    }
    Sending::Delivered
}

fn refusal(status: StatusCode) -> String {
    match status {
        StatusCode::UNAUTHORIZED => {
            "The other device asks for a PIN, which TuxDrop2 can't enter. Turn the PIN off there."
                .to_owned()
        }
        StatusCode::CONFLICT => {
            "The other device is busy with another transfer, or this one was cancelled there."
                .to_owned()
        }
        StatusCode::TOO_MANY_REQUESTS => {
            "The other device is refusing requests for now.".to_owned()
        }
        other => format!("The other device answered with status {other}."),
    }
}

/// A file as a request body, read in the background a chunk at a time.
struct FileBody {
    chunks: mpsc::Receiver<std::io::Result<Bytes>>,
    left: u64,
    sent: u64,
    total: u64,
    reported: u64,
    events: Sender<Sending>,
}

impl FileBody {
    async fn open(
        path: &Path,
        size: u64,
        sent: u64,
        total: u64,
        events: Sender<Sending>,
    ) -> std::io::Result<Self> {
        let file = tokio::fs::File::open(path).await?;
        let (tx, chunks) = mpsc::channel(4);
        tokio::spawn(async move {
            // Never more than announced, should the file grow meanwhile.
            let mut file = file.take(size);
            loop {
                let mut chunk = vec![0; CHUNK];
                let read = file.read(&mut chunk).await;
                let message = match read {
                    Ok(0) => break,
                    Ok(n) => {
                        chunk.truncate(n);
                        Ok(Bytes::from(chunk))
                    }
                    Err(err) => Err(err),
                };
                let failed = message.is_err();
                if tx.send(message).await.is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self {
            chunks,
            left: size,
            sent,
            total,
            reported: sent,
            events,
        })
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.chunks.poll_recv(context).map(|chunk| match chunk {
            Some(Ok(data)) => {
                let length = data.len() as u64;
                self.left = self.left.saturating_sub(length);
                self.sent += length;
                // Every percent is plenty for a progress bar.
                if self.sent - self.reported >= self.total / 100 {
                    self.reported = self.sent;
                    let _ = self.events.try_send(Sending::Progress {
                        sent: self.sent,
                        total: self.total,
                    });
                }
                Some(Ok(Frame::data(data)))
            }
            Some(Err(err)) => Some(Err(err)),
            None if self.left > 0 => Some(Err(std::io::Error::other("the file got shorter"))),
            None => None,
        })
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }
}

/// The files to send, with folders walked. Names keep the folder structure.
fn collect(paths: &[PathBuf]) -> Result<Vec<Outgoing>, String> {
    let mut files = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .map_or_else(|| "folder".to_owned(), |n| n.to_string_lossy().into_owned());
        add(&mut files, path, name, true)?;
    }
    if files.is_empty() {
        return Err("There are no files to send.".to_owned());
    }
    Ok(files)
}

fn add(files: &mut Vec<Outgoing>, path: &Path, name: String, chosen: bool) -> Result<(), String> {
    let read = |err: std::io::Error| format!("Couldn't read {}: {err}", path.display());
    let meta = std::fs::metadata(path).map_err(read)?;
    if meta.is_dir() {
        // A link to a folder inside a folder could loop forever.
        if !chosen && path.is_symlink() {
            return Ok(());
        }
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .map_err(read)?
            .collect::<Result<_, _>>()
            .map_err(read)?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let child = format!("{name}/{}", entry.file_name().to_string_lossy());
            add(files, &entry.path(), child, false)?;
        }
    } else if meta.is_file() {
        if files.len() >= MAX_FILES {
            return Err(format!("That is more than {MAX_FILES} files."));
        }
        files.push(Outgoing {
            id: random_id(),
            path: path.to_owned(),
            name,
            size: meta.len(),
        });
    }
    Ok(())
}

/// The receiver uses this to pick an icon and whether to offer the gallery.
fn mime_type(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("heic") => "image/heic",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("pdf") => "application/pdf",
        Some("txt" | "md") => "text/plain",
        Some("zip") => "application/zip",
        Some("apk") => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
