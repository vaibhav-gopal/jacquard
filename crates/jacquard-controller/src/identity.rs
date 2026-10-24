//! Who is calling (DESIGN.md §15): agents have no tokens; the controller
//! maps the connection's source address to a fleet machine.
//!
//! - [`Tailscale`]: asks tailscaled (`WhoIs`), the production provider.
//! - [`Allowlist`]: a static source-IP → machine map, for networks without
//!   a tailnet (the NixOS VM test).
//!
//! tend: Jacquard / Daemons / Controller / Identity

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use indexmap::IndexMap;
use jacquard_tailscale::{LocalApi, Peer, has_any_tag};

/// Maps a peer to the fleet machine it is.
pub trait Identify: Send + Sync + fmt::Debug {
    /// The machine at `peer`; `Ok(None)` if it isn't one.
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String>;

    /// The tailnet login that owns the node at `peer` (people reaching the
    /// API directly; through `tailscale serve` the login comes in a
    /// header instead).
    fn user(&self, _peer: SocketAddr) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// A fixed source-IP → machine map.
#[derive(Debug, Clone, Default)]
pub struct Allowlist(IndexMap<IpAddr, String>);

impl Allowlist {
    /// Parse `machine=ip` entries.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let mut map = IndexMap::new();
        for e in entries {
            let e = e.as_ref();
            let (machine, ip) = e
                .split_once('=')
                .ok_or_else(|| format!("expected machine=ip, got {e:?}"))?;
            let ip: IpAddr = ip
                .parse()
                .map_err(|err| format!("{e:?}: bad address: {err}"))?;
            if machine.is_empty() {
                return Err(format!("{e:?}: empty machine name"));
            }
            map.insert(ip.to_canonical(), machine.to_owned());
        }
        Ok(Self(map))
    }
}

impl Identify for Allowlist {
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        Ok(self.0.get(&peer.ip().to_canonical()).cloned())
    }
}

/// The tag an agent's node must carry by default (DESIGN.md §15).
pub const DEFAULT_AGENT_TAG: &str = "tag:jacquard";

/// Identifies peers with tailscaled's LocalAPI `WhoIs`. A node counts as a
/// fleet machine only if it carries one of `agent_tags` (user-owned and
/// otherwise-tagged nodes are refused, and the refusal is audited).
#[derive(Debug, Clone)]
pub struct Tailscale {
    /// tailscaled's LocalAPI.
    pub api: LocalApi,
    /// Accepted agent tags (any one suffices); empty accepts any node.
    pub agent_tags: Vec<String>,
}

impl Tailscale {
    /// Ask `api`, requiring [`DEFAULT_AGENT_TAG`].
    pub fn new(api: LocalApi) -> Self {
        Self {
            api,
            agent_tags: vec![DEFAULT_AGENT_TAG.to_owned()],
        }
    }

    /// Require one of `tags` instead.
    pub fn with_agent_tags(mut self, tags: Vec<String>) -> Self {
        self.agent_tags = tags;
        self
    }
}

/// The machine `peer` is, if it carries an agent tag.
pub fn check_peer(peer: &Peer, agent_tags: &[String]) -> Result<Option<String>, String> {
    if has_any_tag(&peer.tags, agent_tags) {
        Ok(Some(peer.machine.clone()))
    } else {
        Err(format!(
            "{} lacks an agent tag (has [{}], needs one of [{}])",
            peer.machine,
            peer.tags.join(", "),
            agent_tags.join(", ")
        ))
    }
}

impl Identify for Tailscale {
    fn machine(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        match self.api.whois(peer) {
            Ok(p) => check_peer(&p, &self.agent_tags),
            // tailscaled doesn't know the address: not a tailnet peer.
            Err(jacquard_tailscale::Error::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn user(&self, peer: SocketAddr) -> Result<Option<String>, String> {
        match self.api.whois(peer) {
            // Tagged nodes are servers, not people.
            Ok(p) if p.tags.is_empty() => Ok(p.user),
            Ok(_) | Err(jacquard_tailscale::Error::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use jacquard_tailscale::parse_whois;

    use super::*;

    #[test]
    fn whois_peers_need_an_agent_tag() {
        let tags = vec![DEFAULT_AGENT_TAG.to_owned()];
        let tagged = parse_whois(
            r#"{"Node":{"Name":"vgnixmini.tail1234.ts.net.","Tags":["tag:jacquard"]},
                "UserProfile":{"LoginName":"tagged-devices"}}"#,
        )
        .unwrap();
        assert_eq!(
            check_peer(&tagged, &tags).unwrap().as_deref(),
            Some("vgnixmini")
        );
        let owned = parse_whois(
            r#"{"Node":{"Name":"laptop.tail1234.ts.net.","Tags":null},
                "UserProfile":{"LoginName":"me@example.com"}}"#,
        )
        .unwrap();
        let err = check_peer(&owned, &tags).unwrap_err();
        assert!(err.contains("laptop lacks an agent tag"), "{err}");
        let other =
            parse_whois(r#"{"Node":{"Name":"box.ts.net.","Tags":["tag:server"]}}"#).unwrap();
        assert!(check_peer(&other, &tags).is_err());
        // A configured list: any one tag is enough.
        let list = vec!["tag:fleet".to_owned(), "tag:server".to_owned()];
        assert_eq!(check_peer(&other, &list).unwrap().as_deref(), Some("box"));
        assert_eq!(
            Tailscale::new(LocalApi::default()).agent_tags,
            ["tag:jacquard"]
        );
    }

    #[test]
    fn allowlist_maps_source_ips() {
        let a = Allowlist::parse(&["box=192.168.1.2", "mac=fd00::2"]).unwrap();
        let at = |s: &str| a.machine(s.parse().unwrap()).unwrap();
        assert_eq!(at("192.168.1.2:4000").as_deref(), Some("box"));
        // IPv4-mapped IPv6 (a dual-stack listener) is the same peer.
        assert_eq!(at("[::ffff:192.168.1.2]:4000").as_deref(), Some("box"));
        assert_eq!(at("[fd00::2]:1").as_deref(), Some("mac"));
        assert_eq!(at("192.168.1.3:4000"), None);
        assert!(Allowlist::parse(&["box"]).is_err());
        assert!(Allowlist::parse(&["box=nope"]).is_err());
        assert!(Allowlist::parse(&["=1.2.3.4"]).is_err());
    }
}
