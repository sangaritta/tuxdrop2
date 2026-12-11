//! Two instances talking over the loopback interface.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tuxdrop2-ls-{name}-{}", random_id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Device {
    localsend: LocalSend,
    events: Receiver<Event>,
}

fn device(dir: &Path, name: &str) -> Device {
    let (localsend, events) = LocalSend::new(&dir.join(name), name).unwrap();
    Device { localsend, events }
}

/// `receiver`, as discovery would describe it.
fn peer(receiver: &Device) -> Peer {
    Peer {
        fingerprint: receiver.localsend.shared.identity.fingerprint.clone(),
        name: "receiver".to_owned(),
        device_type: None,
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: receiver.localsend.shared.port().expect("is receiving"),
        https: true,
    }
}

fn next<T>(rx: &Receiver<T>) -> T {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(value) = rx.try_recv() {
            return value;
        }
        assert!(std::time::Instant::now() < deadline, "nothing arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn outcome(events: &Receiver<Sending>) -> Sending {
    loop {
        match next(events) {
            Sending::Waiting | Sending::Progress { .. } => {}
            end => return end,
        }
    }
}

fn request(receiver: &Device) -> (u64, Vec<String>) {
    match next(&receiver.events) {
        Event::Request { id, files, .. } => (id, files),
        other => panic!("expected a request, got {other:?}"),
    }
}

#[test]
fn files_and_folders_arrive_without_replacing_anything() {
    let dir = scratch("transfer");
    let (sender, receiver) = (device(&dir, "sender"), device(&dir, "receiver"));
    let inbox = dir.join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    std::fs::write(inbox.join("note.txt"), "mine").unwrap();
    receiver
        .localsend
        .set_receiving(Some(inbox.clone()))
        .unwrap();

    let note = dir.join("note.txt");
    std::fs::write(&note, "theirs").unwrap();
    let album = dir.join("album");
    std::fs::create_dir_all(album.join("deep")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(album.join("deep/big.bin"), &big).unwrap();
    std::fs::write(album.join("empty"), "").unwrap();

    let (_transfer, sending) = sender.localsend.send(peer(&receiver), vec![note, album]);
    let (id, files) = request(&receiver);
    assert_eq!(files, ["album/deep/big.bin", "album/empty", "note.txt"]);
    receiver.localsend.answer(id, true);

    assert_eq!(outcome(&sending), Sending::Delivered);
    let Event::Received { paths, .. } = next(&receiver.events) else {
        panic!("expected the files");
    };
    assert_eq!(paths.len(), 3);
    assert_eq!(
        std::fs::read_to_string(inbox.join("note.txt")).unwrap(),
        "mine"
    );
    assert_eq!(
        std::fs::read_to_string(inbox.join("note (1).txt")).unwrap(),
        "theirs"
    );
    assert_eq!(
        std::fs::read(inbox.join("album/deep/big.bin")).unwrap(),
        big
    );
    assert_eq!(std::fs::read(inbox.join("album/empty")).unwrap(), b"");
    let leftovers = std::fs::read_dir(inbox.join("album/deep")).unwrap().count();
    assert_eq!(leftovers, 1, "no partial files stay behind");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_declined_transfer_saves_nothing_and_frees_the_receiver() {
    let dir = scratch("decline");
    let (sender, receiver) = (device(&dir, "sender"), device(&dir, "receiver"));
    let inbox = dir.join("inbox");
    receiver
        .localsend
        .set_receiving(Some(inbox.clone()))
        .unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();

    for _ in 0..2 {
        let (_transfer, sending) = sender.localsend.send(peer(&receiver), vec![file.clone()]);
        let (id, _) = request(&receiver);
        receiver.localsend.answer(id, false);
        assert_eq!(outcome(&sending), Sending::Declined);
    }
    assert!(!inbox.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_sender_that_gives_up_withdraws_its_request() {
    let dir = scratch("withdraw");
    let (sender, receiver) = (device(&dir, "sender"), device(&dir, "receiver"));
    receiver
        .localsend
        .set_receiving(Some(dir.join("inbox")))
        .unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();

    let (transfer, _sending) = sender.localsend.send(peer(&receiver), vec![file]);
    let (id, _) = request(&receiver);
    drop(transfer);
    assert_eq!(next(&receiver.events), Event::Withdrawn { id });
    std::thread::sleep(Duration::from_millis(200));
    assert!(receiver.events.is_empty(), "it is withdrawn once");
    assert!(receiver.localsend.shared.state().incoming.is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nothing_is_sent_to_a_device_with_another_certificate() {
    let dir = scratch("pin");
    let (sender, receiver) = (device(&dir, "sender"), device(&dir, "receiver"));
    receiver
        .localsend
        .set_receiving(Some(dir.join("inbox")))
        .unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let mut impostor = peer(&receiver);
    impostor.fingerprint = "00".repeat(32);

    let (_transfer, sending) = sender.localsend.send(impostor, vec![file]);
    assert!(matches!(outcome(&sending), Sending::Failed(_)));
    assert!(receiver.events.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_device_that_is_only_searching_refuses_files() {
    let dir = scratch("search-only");
    let (sender, receiver) = (device(&dir, "sender"), device(&dir, "receiver"));
    let (search, _peers) = receiver.localsend.search().unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();

    let (_transfer, sending) = sender.localsend.send(peer(&receiver), vec![file]);
    assert_eq!(outcome(&sending), Sending::Declined);
    drop(search);
    assert_eq!(receiver.localsend.shared.port(), None, "the server closes");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_certificate_is_kept_for_next_time() {
    let dir = scratch("identity");
    let first = device(&dir, "same")
        .localsend
        .shared
        .identity
        .fingerprint
        .clone();
    let again = device(&dir, "same")
        .localsend
        .shared
        .identity
        .fingerprint
        .clone();
    assert_eq!(first, again);
    assert_eq!(first.len(), 64);
    std::fs::remove_dir_all(dir).unwrap();
}
