use crate::identity::PeerId;
use crate::transport::RoutePolicy;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

pub const CURRENT_SCHEMA_VERSION: u32 = 3;

const MAX_ALIAS_CHARS: usize = 48;

pub fn sanitize_alias(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
        prev_space = false;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_ALIAS_CHARS).collect();
    let final_trimmed = truncated.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

fn default_legacy_schema() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_relay_provider() -> String {
    "mink-relay".to_owned()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerRecord {
    pub alias: String,
    pub allow_control: bool,
    #[serde(default = "default_true")]
    pub allow_relay: bool,
    #[serde(default, alias = "lan_addr")]
    pub addr: Option<SocketAddr>,
    #[serde(default)]
    pub transport_hints: BTreeMap<String, Value>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelaySettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_relay_provider")]
    pub provider: String,
    #[serde(default)]
    pub allow_incoming: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub spki_pin_sha256: Option<String>,
    #[serde(default)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_relay_provider(),
            allow_incoming: false,
            url: String::new(),
            token: String::new(),
            spki_pin_sha256: None,
            extra: BTreeMap::new(),
        }
    }
}

impl std::fmt::Debug for RelaySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySettings")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("allow_incoming", &self.allow_incoming)
            .field("url", &self.url)
            .field("has_token", &(!self.token.is_empty()))
            .field("spki_pin_sha256", &self.spki_pin_sha256)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_legacy_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub self_id: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allow_incoming: bool,
    #[serde(default)]
    pub discovery: bool,
    #[serde(default)]
    pub ip: Option<Ipv4Addr>,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub route_policy: RoutePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default)]
    pub relay: RelaySettings,
    #[serde(default)]
    pub peers: BTreeMap<PeerId, PeerRecord>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            self_id: String::new(),
            enabled: false,
            allow_incoming: false,
            discovery: false,
            ip: None,
            port: 0,
            route_policy: RoutePolicy::Auto,
            device_name: None,
            relay: RelaySettings::default(),
            peers: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Migrates persisted v1/v2 settings to the current schema version.
    ///
    /// Legacy schemas auto-pinned a single `ip` on first enable; clearing
    /// non-loopback `ip` unlocks automatic multi-interface LAN discovery.
    pub fn migrate_if_needed(&mut self) -> bool {
        if self.schema_version >= CURRENT_SCHEMA_VERSION {
            return false;
        }
        if self.ip.is_some_and(|ip| !ip.is_loopback()) {
            self.ip = None;
        }
        self.schema_version = CURRENT_SCHEMA_VERSION;
        true
    }

    /// Returns a JSON view safe to expose to the loopback Web UI:
    /// `relay.token` is NEVER serialized and is replaced by `relay.has_token`.
    pub fn public_view(&self) -> Value {
        json!({
            "schema_version": self.schema_version,
            "self_id": self.self_id,
            "enabled": self.enabled,
            "allow_incoming": self.allow_incoming,
            "discovery": self.discovery,
            "ip": self.ip,
            "port": self.port,
            "route_policy": self.route_policy,
            "device_name": self.device_name,
            "relay": {
                "enabled": self.relay.enabled,
                "provider": self.relay.provider,
                "allow_incoming": self.relay.allow_incoming,
                "url": self.relay.url,
                "has_token": !self.relay.token.is_empty(),
                "spki_pin_sha256": self.relay.spki_pin_sha256,
                "extra": self.relay.extra,
            },
            "peers": self.peers,
        })
    }
}

pub fn validate_relay_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "relay url is required");
    ensure!(trimmed.len() <= 512, "relay url too long");
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("relay url must include scheme"))?;
    let scheme = scheme.to_ascii_lowercase();
    ensure!(
        scheme == "wss" || scheme == "ws",
        "relay url must use wss://"
    );
    ensure!(
        !rest.contains('@') && !rest.contains('?') && !rest.contains('#'),
        "relay url must not contain credentials, query, or fragment"
    );
    let authority = rest.split('/').next().unwrap_or("");
    ensure!(!authority.is_empty(), "relay url missing host");
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let end = after_open
            .find(']')
            .ok_or_else(|| anyhow::anyhow!("invalid IPv6 host"))?;
        let host = &after_open[..end];
        let tail = &after_open[end + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            let raw_port = tail
                .strip_prefix(':')
                .ok_or_else(|| anyhow::anyhow!("invalid IPv6 authority"))?;
            let p = raw_port
                .parse::<u16>()
                .map_err(|_| anyhow::anyhow!("invalid relay port"))?;
            ensure!(p != 0, "invalid relay port");
            Some(p)
        };
        (host, port)
    } else if let Some((h, raw_port)) = authority.split_once(':') {
        ensure!(!raw_port.contains(':'), "IPv6 host must be bracketed");
        let p = raw_port
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("invalid relay port"))?;
        ensure!(p != 0, "invalid relay port");
        (h, Some(p))
    } else {
        (authority, None)
    };
    ensure!(!host.is_empty(), "relay url missing host");
    if scheme == "ws" {
        let is_loopback = host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
        if !is_loopback {
            bail!("plaintext ws:// is only allowed for loopback addresses; use wss://");
        }
    }
    let default_port = if scheme == "wss" { 443 } else { 80 };
    let host_lower = if host.contains(':') {
        format!("[{}]", host.to_ascii_lowercase())
    } else {
        host.to_ascii_lowercase()
    };
    let normalized_authority = match port {
        Some(p) if p != default_port => format!("{host_lower}:{p}"),
        _ => host_lower,
    };
    let path = rest[authority.len()..].trim_end_matches('/');
    Ok(format!("{scheme}://{normalized_authority}{path}"))
}

pub fn canonical_relay_fp(raw_url: &str) -> Option<String> {
    let canonical = validate_relay_url(raw_url).ok()?;
    let mut msg = Vec::with_capacity(20 + canonical.len());
    msg.extend_from_slice(b"mink-relay-fp-v1\n");
    msg.extend_from_slice(canonical.as_bytes());
    let digest = Sha256::digest(&msg);
    Some(hex::encode(&digest.as_slice()[..16]))
}

pub fn validate_spki_pin_sha256(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    ensure!(
        clean.len() == 64
            && clean
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "spki_pin_sha256 must be 64 hex chars"
    );
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_settings_deserialize_into_v2_and_public_view_hides_token() -> Result<()> {
        let v1 = json!({
            "self_id": "a".repeat(64),
            "enabled": true,
            "allow_incoming": false,
            "discovery": true,
            "ip": "192.168.1.10",
            "port": 4444,
            "peers": {
                "b".repeat(64): {
                    "alias": "Mac",
                    "allow_control": true,
                    "addr": "192.168.1.20:5555"
                }
            }
        });
        let settings: Settings = serde_json::from_value(v1)?;
        assert!(settings.peers[&"b".repeat(64)].allow_relay);
        assert_eq!(
            settings.peers[&"b".repeat(64)].addr,
            Some("192.168.1.20:5555".parse()?)
        );
        let mut with_secret = settings.clone();
        with_secret.relay.enabled = true;
        with_secret.relay.url = "wss://relay.example.com/v1".into();
        with_secret.relay.token = "super-secret-token".into();
        let view = with_secret.public_view();
        assert_eq!(view["relay"]["has_token"], true);
        assert!(view["relay"].get("token").is_none());
        assert!(!view.to_string().contains("super-secret-token"));
        Ok(())
    }

    #[test]
    fn relay_url_validation_enforces_wss_and_blocks_insecure_ws() {
        assert_eq!(
            validate_relay_url("WSS://Relay.Example.com:8443/v1/").unwrap(),
            "wss://relay.example.com:8443/v1"
        );
        assert_eq!(
            validate_relay_url("WSS://Relay.Example.com:443/v1/").unwrap(),
            "wss://relay.example.com/v1"
        );
        assert_eq!(
            validate_relay_url("wss://[::1]:443/").unwrap(),
            "wss://[::1]"
        );
        assert_eq!(
            validate_relay_url("ws://127.0.0.1:80/").unwrap(),
            "ws://127.0.0.1"
        );
        assert_eq!(
            canonical_relay_fp("wss://relay.example.com:443"),
            canonical_relay_fp("wss://relay.example.com")
        );
        assert!(validate_relay_url("wss://relay.example.com:0").is_err());
        assert!(validate_relay_url("wss://relay.example.com:abc").is_err());
        assert!(validate_relay_url("ws://127.0.0.1:9000").is_ok());
        assert!(validate_relay_url("ws://[::1]:9000").is_ok());
        assert!(validate_relay_url("ws://relay.example.com").is_err());
        assert!(validate_relay_url("https://relay.example.com").is_err());
        assert!(validate_relay_url("wss://user:pass@relay.example.com").is_err());
        assert!(validate_relay_url("wss://relay.example.com?token=1").is_err());
    }

    #[test]
    fn legacy_settings_migrate_to_v3_and_clear_non_loopback_ip() -> Result<()> {
        let v1_json = json!({
            "self_id": "a".repeat(64),
            "enabled": true,
            "allow_incoming": true,
            "discovery": false,
            "ip": "192.168.1.10",
            "port": 4444,
            "peers": {
                "b".repeat(64): {
                    "alias": "Mac",
                    "allow_control": true,
                    "addr": "192.168.1.20:5555"
                }
            }
        });
        let mut s1: Settings = serde_json::from_value(v1_json)?;
        assert_eq!(s1.schema_version, 1);
        assert!(s1.migrate_if_needed());
        assert_eq!(s1.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(s1.ip, None);
        assert!(s1.peers.contains_key(&"b".repeat(64)));
        assert!(!s1.migrate_if_needed());

        let v2_loopback = json!({
            "schema_version": 2,
            "self_id": "a".repeat(64),
            "enabled": true,
            "ip": "127.0.0.1",
            "port": 4444
        });
        let mut s2: Settings = serde_json::from_value(v2_loopback)?;
        assert!(s2.migrate_if_needed());
        assert_eq!(s2.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(s2.ip, Some(Ipv4Addr::LOCALHOST));
        Ok(())
    }

    #[test]
    fn sanitize_alias_strips_control_chars_collapses_whitespace_and_bounds_length() {
        assert_eq!(sanitize_alias("   \n\t\x00  "), None);
        assert_eq!(
            sanitize_alias("  My\x07\n   MacBook\tPro  "),
            Some("My MacBook Pro".to_owned())
        );
        let long = "a".repeat(80);
        assert_eq!(sanitize_alias(&long).unwrap().chars().count(), 48);
    }

    #[test]
    fn spki_pin_validation_normalizes_case_and_rejects_malformed_hex() {
        let valid = "A".repeat(64);
        assert_eq!(
            validate_spki_pin_sha256(&format!("  {valid}  ")).unwrap(),
            "a".repeat(64)
        );
        assert!(validate_spki_pin_sha256("not-hex").is_err());
        assert!(validate_spki_pin_sha256("aa:bb:cc").is_err());
        assert!(validate_spki_pin_sha256(&"a".repeat(63)).is_err());
        assert!(validate_spki_pin_sha256(&"z".repeat(64)).is_err());
    }
}
