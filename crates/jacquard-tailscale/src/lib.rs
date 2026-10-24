//! Tailscale integration: LocalAPI (`WhoIs`, status, serve config) and the
//! Tailscale API (devices, Services) (DESIGN.md §15).
//!
//! So far: [`LocalApi::whois`], which the controller uses to identify agents
//! (no agent tokens; they must carry an agent tag, [`has_any_tag`]), and
//! [`LocalApi::status`] (this node and its peers). It speaks HTTP/1.0 over
//! tailscaled's unix socket, so it needs no HTTP client; the parsing is
//! platform-independent and tested on canned responses.
//!
//! tend: Jacquard / Libraries / Tailscale

use std::net::SocketAddr;
use std::path::PathBuf;

use serde::Deserialize;

/// tailscaled's LocalAPI socket on Linux.
pub const DEFAULT_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";

/// Who is behind a tailnet address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// The node's short MagicDNS name (the fleet machine name).
    pub machine: String,
    /// Its full MagicDNS name, without the trailing dot.
    pub fqdn: String,
    /// ACL tags (`tag:server`); empty for user-owned nodes.
    pub tags: Vec<String>,
    /// The owning user's login, for user-owned nodes.
    pub user: Option<String>,
}

/// LocalAPI errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Talking to the socket failed.
    #[error("tailscaled LocalAPI at {socket}: {source}")]
    Io {
        /// The socket path.
        socket: String,
        /// The I/O error.
        source: std::io::Error,
    },
    /// Not an HTTP response.
    #[error("malformed LocalAPI response: {0}")]
    Malformed(String),
    /// tailscaled answered with an error status.
    #[error("LocalAPI returned HTTP {status}: {body}")]
    Status {
        /// The status code.
        status: u16,
        /// The response body.
        body: String,
    },
    /// The body wasn't the expected JSON.
    #[error("unexpected WhoIs response: {0}")]
    Json(#[from] serde_json::Error),
    /// No unix sockets on this platform.
    #[error("the Tailscale LocalAPI needs a unix socket (not supported on this platform)")]
    Unsupported,
}

/// A tailscaled LocalAPI client.
#[derive(Debug, Clone)]
pub struct LocalApi {
    #[cfg_attr(not(unix), allow(dead_code))]
    socket: PathBuf,
}

impl Default for LocalApi {
    fn default() -> Self {
        Self::new(DEFAULT_SOCKET)
    }
}

impl LocalApi {
    /// Talk to the socket at `socket`.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    /// `GET /localapi/v0/whois?addr=<ip:port>`: the node (and user) behind
    /// a tailnet connection's remote address.
    pub fn whois(&self, addr: SocketAddr) -> Result<Peer, Error> {
        parse_whois(&self.get_ok(&format!("/localapi/v0/whois?addr={addr}"))?)
    }

    /// `GET /localapi/v0/status`: this node and its peers.
    pub fn status(&self) -> Result<Status, Error> {
        parse_status(&self.get_ok("/localapi/v0/status")?)
    }

    /// GET `path`; the body of a 200 response.
    fn get_ok(&self, path: &str) -> Result<String, Error> {
        let raw = self.get(path)?;
        let (status, body) = parse_http(&raw)?;
        let body = String::from_utf8_lossy(body).into_owned();
        if status != 200 {
            return Err(Error::Status {
                status,
                body: body.trim().to_owned(),
            });
        }
        Ok(body)
    }

    #[cfg(unix)]
    fn get(&self, path: &str) -> Result<Vec<u8>, Error> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let io = |source| Error::Io {
            socket: self.socket.display().to_string(),
            source,
        };
        let mut s = UnixStream::connect(&self.socket).map_err(io)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(io)?;
        // HTTP/1.0: no chunked encoding, the server closes when done.
        write!(
            s,
            "GET {path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\nSec-Tailscale: localapi\r\n\r\n"
        )
        .map_err(io)?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).map_err(io)?;
        Ok(raw)
    }

    #[cfg(not(unix))]
    fn get(&self, _path: &str) -> Result<Vec<u8>, Error> {
        Err(Error::Unsupported)
    }
}

/// Split a raw HTTP/1.x response into status code and body.
pub fn parse_http(raw: &[u8]) -> Result<(u16, &[u8]), Error> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| Error::Malformed("no end of headers".into()))?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status_line = head.lines().next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status = parts.next().and_then(|c| c.parse().ok());
    match status {
        Some(code) if version.starts_with("HTTP/1.") => Ok((code, &raw[end + 4..])),
        _ => Err(Error::Malformed(format!("status line {status_line:?}"))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WhoIsResponse {
    node: Node,
    #[serde(default)]
    user_profile: Option<UserProfile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    name: String,
    #[serde(default)]
    computed_name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserProfile {
    #[serde(default)]
    login_name: String,
}

/// One node in [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NodeStatus {
    /// The machine's hostname as it reports it.
    #[serde(default)]
    pub host_name: String,
    /// Full MagicDNS name (with a trailing dot).
    #[serde(default, rename = "DNSName")]
    pub dns_name: String,
    /// `linux`, `macOS`, `windows`, …
    #[serde(default, rename = "OS")]
    pub os: String,
    /// Tailnet addresses.
    #[serde(default, rename = "TailscaleIPs")]
    pub tailscale_ips: Option<Vec<String>>,
    /// ACL tags.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Whether the coordination server sees it online.
    #[serde(default)]
    pub online: bool,
    /// When its node key expires (RFC 3339), if it does.
    #[serde(default)]
    pub key_expiry: Option<String>,
}

impl NodeStatus {
    /// The short MagicDNS name (the fleet machine name), falling back to
    /// the hostname.
    pub fn machine(&self) -> &str {
        match self.dns_name.split('.').next() {
            Some(short) if !short.is_empty() => short,
            _ => &self.host_name,
        }
    }

    /// Its tags (none for user-owned nodes).
    pub fn tags(&self) -> &[String] {
        self.tags.as_deref().unwrap_or_default()
    }
}

/// Response of `GET /localapi/v0/status` (the fields Jacquard uses).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Status {
    /// `Running`, `NeedsLogin`, `Stopped`, …
    #[serde(default)]
    pub backend_state: String,
    /// This node.
    #[serde(rename = "Self")]
    pub self_node: Option<NodeStatus>,
    /// Peers by node key.
    #[serde(default)]
    pub peer: Option<indexmap::IndexMap<String, NodeStatus>>,
    /// The tailnet's MagicDNS suffix (`tail1234.ts.net`).
    #[serde(default, rename = "MagicDNSSuffix")]
    pub magic_dns_suffix: String,
}

impl Status {
    /// Peers, in the order tailscaled listed them.
    pub fn peers(&self) -> impl Iterator<Item = &NodeStatus> {
        self.peer.iter().flat_map(|p| p.values())
    }

    /// The peer (or this node) whose machine name is `machine`.
    pub fn node(&self, machine: &str) -> Option<&NodeStatus> {
        self.self_node
            .iter()
            .chain(self.peers())
            .find(|n| n.machine() == machine)
    }
}

/// Parse a `status` response body.
pub fn parse_status(body: &str) -> Result<Status, Error> {
    Ok(serde_json::from_str(body)?)
}

/// Whether `tags` include one of `required` (an empty `required` accepts
/// any node).
pub fn has_any_tag(tags: &[String], required: &[String]) -> bool {
    required.is_empty() || tags.iter().any(|t| required.contains(t))
}

/// Parse a `whois` response body.
pub fn parse_whois(body: &str) -> Result<Peer, Error> {
    let r: WhoIsResponse = serde_json::from_str(body)?;
    let fqdn = r.node.name.trim_end_matches('.').to_owned();
    let short = fqdn.split('.').next().unwrap_or("");
    let machine = if short.is_empty() {
        r.node.computed_name
    } else {
        short.to_owned()
    };
    if machine.is_empty() {
        return Err(Error::Malformed("node has no name".into()));
    }
    let tags = r.node.tags.unwrap_or_default();
    // Tagged nodes report the "tagged-devices" pseudo-user.
    let user = r
        .user_profile
        .map(|u| u.login_name)
        .filter(|l| !l.is_empty() && tags.is_empty());
    Ok(Peer {
        machine,
        fqdn,
        tags,
        user,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAGGED: &str = r#"{
      "Node": {
        "ID": 123, "StableID": "nABC", "Name": "vgnixmini.tail1234.ts.net.",
        "ComputedName": "vgnixmini", "Tags": ["tag:server", "tag:jacquard"],
        "Addresses": ["100.64.0.7/32", "fd7a:115c:a1e0::7/128"]
      },
      "UserProfile": { "ID": 1, "LoginName": "tagged-devices", "DisplayName": "Tagged Devices" },
      "CapMap": {}
    }"#;

    #[test]
    fn parses_tagged_nodes() {
        let p = parse_whois(TAGGED).unwrap();
        assert_eq!(p.machine, "vgnixmini");
        assert_eq!(p.fqdn, "vgnixmini.tail1234.ts.net");
        assert_eq!(p.tags, ["tag:server", "tag:jacquard"]);
        assert_eq!(p.user, None);
    }

    #[test]
    fn parses_user_owned_nodes() {
        let p = parse_whois(
            r#"{"Node":{"Name":"vgmacbook.tail1234.ts.net.","Tags":null},
                "UserProfile":{"LoginName":"me@example.com"}}"#,
        )
        .unwrap();
        assert_eq!(p.machine, "vgmacbook");
        assert!(p.tags.is_empty());
        assert_eq!(p.user.as_deref(), Some("me@example.com"));
        // Falls back to ComputedName.
        let p = parse_whois(r#"{"Node":{"Name":"","ComputedName":"box"}}"#).unwrap();
        assert_eq!(p.machine, "box");
        assert!(parse_whois(r#"{"Node":{"Name":""}}"#).is_err());
        assert!(parse_whois("not json").is_err());
    }

    /// Trimmed from a real `tailscale status --json` (same shape as the
    /// LocalAPI's `/localapi/v0/status`).
    const STATUS: &str = r#"{
      "Version": "1.88.1", "BackendState": "Running",
      "Self": { "ID": "n1", "HostName": "vgnixmini", "DNSName": "vgnixmini.tail1234.ts.net.",
                "OS": "linux", "TailscaleIPs": ["100.64.0.7", "fd7a:115c:a1e0::7"],
                "Tags": ["tag:jacquard"], "Online": true },
      "MagicDNSSuffix": "tail1234.ts.net",
      "Peer": {
        "nodekey:aa": { "HostName": "Vaibhavs-MacBook", "DNSName": "vgmacbook.tail1234.ts.net.",
                        "OS": "macOS", "TailscaleIPs": ["100.64.0.9"], "Tags": null,
                        "Online": false, "KeyExpiry": "2026-12-01T00:00:00Z" },
        "nodekey:bb": { "HostName": "phone", "DNSName": "", "OS": "iOS", "Online": true }
      }
    }"#;

    #[test]
    fn parses_status() {
        let s = parse_status(STATUS).unwrap();
        assert_eq!(s.backend_state, "Running");
        assert_eq!(s.magic_dns_suffix, "tail1234.ts.net");
        let me = s.self_node.as_ref().unwrap();
        assert_eq!((me.machine(), me.online), ("vgnixmini", true));
        assert_eq!(me.tags(), ["tag:jacquard"]);
        let names: Vec<&str> = s.peers().map(NodeStatus::machine).collect();
        assert_eq!(names, ["vgmacbook", "phone"]);
        let mac = s.node("vgmacbook").unwrap();
        assert!(!mac.online && mac.tags().is_empty());
        assert_eq!(mac.key_expiry.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(s.node("vgnixmini").unwrap().os, "linux");
        assert!(s.node("ghost").is_none());
        // A stopped tailscaled has no Self and no peers.
        let off = parse_status(r#"{"BackendState":"Stopped","Self":null,"Peer":null}"#).unwrap();
        assert!(off.self_node.is_none() && off.peers().next().is_none());
        assert!(parse_status("[]").is_err());
    }

    #[test]
    fn tag_checks() {
        let p = parse_whois(TAGGED).unwrap();
        let req = |t: &[&str]| t.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(has_any_tag(&p.tags, &req(&["tag:jacquard"])));
        assert!(has_any_tag(&p.tags, &req(&["tag:other", "tag:server"])));
        assert!(!has_any_tag(&p.tags, &req(&["tag:other"])));
        assert!(!has_any_tag(&[], &req(&["tag:jacquard"])));
        assert!(has_any_tag(&[], &[]));
    }

    #[test]
    fn splits_http_responses() {
        let raw = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(parse_http(raw).unwrap(), (200, &b"{\"a\":1}"[..]));
        let (code, body) =
            parse_http(b"HTTP/1.1 404 Not Found\r\n\r\nno match for IP:port\n").unwrap();
        assert_eq!((code, body), (404, &b"no match for IP:port\n"[..]));
        assert!(parse_http(b"garbage").is_err());
        assert!(parse_http(b"SSH-2.0 x\r\n\r\n").is_err());
    }

    #[cfg(not(unix))]
    #[test]
    fn whois_is_unsupported_without_unix_sockets() {
        let err = LocalApi::default()
            .whois("100.64.0.1:1234".parse().unwrap())
            .unwrap_err();
        assert!(matches!(err, Error::Unsupported));
    }
}
