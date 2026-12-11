//! LocalSend protocol v2 messages, and the checks on what a peer sends.
//! <https://github.com/localsend/protocol>

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const VERSION: &str = "2.2";
/// Both the UDP discovery port and the usual HTTPS port.
pub const PORT: u16 = 53317;
pub const MULTICAST_GROUP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(224, 0, 0, 167);

const API: &str = "/api/localsend/v2";
/// Longest file name component, in bytes, that common filesystems accept.
const MAX_NAME: usize = 255;
const MAX_DEPTH: usize = 16;

pub fn path(endpoint: &str) -> String {
    format!("{API}/{endpoint}")
}

/// Who a device says it is. Used by discovery, `/register` and
/// `/prepare-upload`; each leaves out some of the optional fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub alias: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default)]
    pub download: bool,
    /// Only in discovery datagrams: true asks the others to answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announce: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    pub id: String,
    pub file_name: String,
    pub size: u64,
    #[serde(default)]
    pub file_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PrepareUpload {
    pub info: Info,
    pub files: HashMap<String, FileInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prepared {
    pub session_id: String,
    /// File id to upload token, for the files the receiver wants.
    pub files: HashMap<String, String>,
}

/// Another device on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// Uppercase hex SHA-256 of its certificate (a random string over HTTP).
    pub fingerprint: String,
    pub name: String,
    pub device_type: Option<String>,
    pub ip: IpAddr,
    pub port: u16,
    pub https: bool,
}

impl Peer {
    pub fn new(info: &Info, ip: IpAddr) -> Option<Self> {
        if info.fingerprint.is_empty() {
            return None;
        }
        Some(Self {
            fingerprint: info.fingerprint.clone(),
            name: display_name(&info.alias),
            device_type: info.device_type.clone(),
            ip,
            port: info.port.unwrap_or(PORT),
            https: info.protocol.as_deref() != Some("http"),
        })
    }
}

/// A peer's name goes into labels and notifications: one short line.
pub fn display_name(alias: &str) -> String {
    let clean: String = alias
        .chars()
        .filter(|c| !c.is_control() && !is_direction_override(*c))
        .take(64)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        "Unnamed device".to_owned()
    } else {
        clean.to_owned()
    }
}

/// Characters that make `gnp.exe` read as `exe.png`.
fn is_direction_override(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Turns the file name a sender chose into a relative path that stays inside
/// the download folder and creates no hidden files. Folder uploads arrive as
/// `folder/file`. `None` if nothing usable is left.
pub fn safe_relative_path(name: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    let mut depth = 0;
    for part in name.split(['/', '\\']) {
        let clean: String = part
            .chars()
            .filter(|c| !c.is_control() && !is_direction_override(*c))
            .collect();
        let clean = clean.trim();
        if clean.is_empty() || clean == "." || clean == ".." {
            continue;
        }
        let mut part = match clean.strip_prefix('.') {
            Some(rest) => format!("_{rest}"),
            None => clean.to_owned(),
        };
        truncate(&mut part);
        path.push(part);
        depth += 1;
        if depth > MAX_DEPTH {
            return None;
        }
    }
    (depth > 0).then_some(path)
}

/// Shortens a name to `MAX_NAME` bytes, keeping the extension.
fn truncate(name: &mut String) {
    if name.len() <= MAX_NAME {
        return;
    }
    let extension = match name.rfind('.') {
        Some(dot) if name.len() - dot <= 16 => name[dot..].to_owned(),
        _ => String::new(),
    };
    let mut end = MAX_NAME - extension.len();
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    name.push_str(&extension);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safe(name: &str) -> Option<String> {
        safe_relative_path(name).map(|p| p.to_string_lossy().into_owned())
    }

    #[test]
    fn a_sender_cannot_name_a_file_outside_the_download_folder() {
        assert_eq!(safe("../../etc/passwd").as_deref(), Some("etc/passwd"));
        assert_eq!(safe("/etc/passwd").as_deref(), Some("etc/passwd"));
        assert_eq!(safe("..\\..\\x").as_deref(), Some("x"));
        assert_eq!(safe(".bashrc").as_deref(), Some("_bashrc"));
        assert_eq!(safe("a/./.ssh/key").as_deref(), Some("a/_ssh/key"));
        assert_eq!(safe("a\0b\n.txt").as_deref(), Some("ab.txt"));
        assert_eq!(safe("photos/1.jpg").as_deref(), Some("photos/1.jpg"));
        for useless in ["", "..", "/", " . "] {
            assert_eq!(safe(useless), None, "{useless:?}");
        }
        assert_eq!(safe(&"d/".repeat(40)), None);
    }

    #[test]
    fn a_long_name_keeps_its_extension() {
        let name = safe(&format!("{}.jpeg", "é".repeat(300))).unwrap();
        assert!(name.len() <= MAX_NAME);
        assert!(name.ends_with("é.jpeg"));
    }

    #[test]
    fn a_name_shown_to_the_user_is_one_plain_line() {
        assert_eq!(display_name("Ana\u{202E}\n's phone"), "Ana's phone");
        assert_eq!(display_name("  "), "Unnamed device");
    }

    #[test]
    fn a_peer_defaults_to_https_on_the_usual_port() {
        let info: Info =
            serde_json::from_str(r#"{"alias":"A","fingerprint":"F","extra":1}"#).unwrap();
        let peer = Peer::new(&info, "10.0.0.2".parse().unwrap()).unwrap();
        assert_eq!((peer.port, peer.https), (PORT, true));
    }
}
