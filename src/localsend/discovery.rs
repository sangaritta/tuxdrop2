//! Finding each other with UDP multicast. A device announces itself, and
//! those that hear it answer by calling its `/register`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use super::proto::{Info, Peer, MULTICAST_GROUP, PORT};
use super::{client, Shared};

/// Datagrams get lost, so each announcement is a short burst.
const BURST: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_millis(2000),
];
/// While searching.
const REPEAT: Duration = Duration::from_secs(5);
/// One answer per device per this long, however often it announces.
const ANSWER_PAUSE: Duration = Duration::from_millis(1500);
const MAX_ANSWERS: usize = 32;
/// How often to look for a network that has appeared or changed.
const NETWORK_CHECK: Duration = Duration::from_secs(5);

/// Container bridges lead to no one's phone, and each one repeats every datagram.
fn for_containers(name: &str) -> bool {
    ["docker", "br-", "veth"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// The addresses of the interfaces that other devices could be behind.
fn interfaces() -> Vec<Ipv4Addr> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    let mut addresses: Vec<_> = all
        .into_iter()
        .filter(|interface| !interface.is_loopback() && !for_containers(&interface.name))
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    addresses.sort_unstable();
    addresses
}

/// The socket announcements arrive on, shared with the LocalSend app if it is
/// running too.
pub(super) fn socket() -> io::Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    // With no network yet, `listen` joins when one appears.
    for interface in interfaces() {
        let _ = socket.join_multicast_v4(&MULTICAST_GROUP, &interface);
    }
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Sends one datagram to the group out of every interface.
fn multicast(info: &Info) {
    let Ok(datagram) = serde_json::to_vec(info) else {
        return;
    };
    for interface in interfaces() {
        let sent = (|| {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.bind(&SocketAddr::from((interface, 0)).into())?;
            socket.set_multicast_if_v4(&interface)?;
            socket.send_to(
                &datagram,
                &SocketAddr::V4(SocketAddrV4::new(MULTICAST_GROUP, PORT)).into(),
            )
        })();
        // Some interfaces (VPNs) refuse multicast. That's fine.
        let _ = sent;
    }
}

fn announcement(shared: &Shared, announce: bool) -> Option<Info> {
    let mut info = shared.info();
    info.port = Some(shared.port()?);
    info.protocol = Some("https".to_owned());
    info.announce = Some(announce);
    Some(info)
}

pub(super) async fn announce_burst(shared: &Shared) {
    for wait in BURST {
        tokio::time::sleep(wait).await;
        if let Some(info) = announcement(shared, true) {
            multicast(&info);
        }
    }
}

pub(super) async fn announce_repeatedly(shared: &Shared) {
    announce_burst(shared).await;
    loop {
        tokio::time::sleep(REPEAT).await;
        if let Some(info) = announcement(shared, true) {
            multicast(&info);
        }
    }
}

pub(super) async fn listen(shared: Arc<Shared>, socket: std::net::UdpSocket) {
    let socket = match UdpSocket::from_std(socket) {
        Ok(socket) => socket,
        Err(err) => {
            eprintln!("tuxdrop2: LocalSend discovery: {err}");
            return;
        }
    };
    let mut buffer = vec![0u8; 65_536];
    let mut answers = JoinSet::new();
    let mut answered: Vec<(String, Instant)> = Vec::new();
    let mut known = interfaces();
    let mut check = tokio::time::interval(NETWORK_CHECK);
    loop {
        let received = tokio::select! {
            received = socket.recv_from(&mut buffer) => received,
            Some(_) = answers.join_next() => continue,
            _ = check.tick() => {
                let now = interfaces();
                for interface in &now {
                    // Fails harmlessly where we are a member already.
                    let _ = socket.join_multicast_v4(MULTICAST_GROUP, *interface);
                }
                if now != known {
                    known = now;
                    if shared.state().download_dir.is_some() {
                        let shared = shared.clone();
                        answers.spawn(async move { announce_burst(&shared).await });
                    }
                }
                continue;
            }
        };
        let Ok((length, from)) = received else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let Ok(info) = serde_json::from_slice::<Info>(&buffer[..length]) else {
            continue;
        };
        if info.fingerprint == shared.identity.fingerprint {
            continue;
        }
        let Some(peer) = Peer::new(&info, from.ip()) else {
            continue;
        };
        shared.sighted(&peer);

        // Only a device that can be sent to answers announcements.
        let visible = shared.state().download_dir.is_some();
        answered.retain(|(_, at)| at.elapsed() < ANSWER_PAUSE);
        if info.announce != Some(true)
            || !visible
            || answers.len() >= MAX_ANSWERS
            || answered.iter().any(|(id, _)| *id == info.fingerprint)
        {
            continue;
        }
        answered.push((info.fingerprint.clone(), Instant::now()));
        let shared = shared.clone();
        answers.spawn(async move {
            let Some(ours) = announcement(&shared, false) else {
                return;
            };
            if client::register(&shared, &peer, &ours).await.is_err() {
                multicast(&ours);
            }
        });
    }
}
