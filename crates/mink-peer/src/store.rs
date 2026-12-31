use crate::identity::PeerId;
use crate::transport::RoutePolicy;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

pub const CURRENT_SCHEMA_VERSION: u32 = 5;
pub const MAX_STORED_RELAYS: usize = 16;
pub const MAX_ENABLED_RELAYS: usize = 4;
pub const MAX_SHARED_WORKSPACES: usize = 32;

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

pub fn default_share_id() -> String {
    format!("ws_{}", &crate::identity::random()[..12])
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedWorkspace {
    /// Stable short identifier (e.g. `ws_<12 hex chars>`), referenced by remote peers.
    pub id: String,
    /// Human-readable label sanitized with `sanitize_alias`.
    pub label: String,
    /// Canonical absolute directory path on the execution host.
    pub path: PathBuf,
    /// When true, only read-only tools and file reads are allowed; forces `allow_shell = false`.
    #[serde(default)]
    pub read_only: bool,
    /// Whether Bash / Python / PythonSandbox / RunCode are allowed (default true; forced false when `read_only`).
    #[serde(default = "default_true")]
    pub allow_shell: bool,
}

impl SharedWorkspace {
    pub fn effective_allow_shell(&self) -> bool {
        !self.read_only && self.allow_shell
    }

    pub fn validate_and_normalize(&mut self) -> Result<()> {
        let id = self.id.trim().to_owned();
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "共享目录 ID 无效"
        );
        self.id = id;
        let fallback_label = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(sanitize_alias)
            .unwrap_or_else(|| self.id.clone());
        self.label = sanitize_alias(&self.label).unwrap_or(fallback_label);
        ensure!(self.path.is_absolute(), "共享目录路径必须为绝对路径");
        if self.read_only {
            self.allow_shell = false;
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerRecord {
    pub alias: String,
    pub allow_control: bool,
    #[serde(default)]
    pub allow_remote_exec: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_share_ids: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub allow_relay: bool,
    #[serde(default, alias = "lan_addr")]
    pub addr: Option<SocketAddr>,
    #[serde(default)]
    pub transport_hints: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelaySelectionMode {
    #[default]
    Auto,
    Preferred,
}

pub fn default_relay_name(url: &str) -> String {
    let trimmed = url.trim();
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        let host = if let Some(after_open) = authority.strip_prefix('[') {
            after_open.split(']').next().unwrap_or(authority)
        } else {
            authority.split(':').next().unwrap_or(authority)
        };
        if let Some(clean) = sanitize_alias(host) {
            return clean;
        }
    }
    "中继".to_owned()
}

pub fn default_relay_id(url: &str) -> String {
    if let Some(fp) = canonical_relay_fp(url) {
        format!("r_{}", &fp[..12])
    } else {
        format!("r_{}", &crate::identity::random()[..12])
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayEndpoint {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_relay_provider")]
    pub provider: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spki_pin_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

impl RelayEndpoint {
    pub fn public_view(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "enabled": self.enabled,
            "provider": self.provider,
            "url": self.url,
            "fp": canonical_relay_fp(&self.url),
            "has_token": !self.token.is_empty(),
            "spki_pin_sha256": self.spki_pin_sha256,
            "extra": self.extra,
        })
    }
}

impl std::fmt::Debug for RelayEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayEndpoint")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("url", &self.url)
            .field("has_token", &(!self.token.is_empty()))
            .field("spki_pin_sha256", &self.spki_pin_sha256)
            .finish()
    }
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
    pub mode: RelaySelectionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_id: Option<String>,
    #[serde(default)]
    pub endpoints: Vec<RelayEndpoint>,
    // Legacy single-relay fields kept for backward-compatible deserialization
    // (v1-v3 peers.json) and existing callers; normalized into `endpoints`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spki_pin_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_relay_provider(),
            allow_incoming: false,
            mode: RelaySelectionMode::Auto,
            preferred_id: None,
            endpoints: Vec::new(),
            url: String::new(),
            token: String::new(),
            spki_pin_sha256: None,
            extra: BTreeMap::new(),
        }
    }
}

impl RelaySettings {
    /// Absorbs legacy single-relay fields into `endpoints` when `endpoints` is empty
    /// and clears the legacy fields so persisted v4 storage has one source of truth.
    pub fn normalize(&mut self) -> bool {
        let mut changed = false;
        if self.endpoints.is_empty() && !self.url.trim().is_empty() {
            let clean_url =
                validate_relay_url(&self.url).unwrap_or_else(|_| self.url.trim().to_owned());
            let id = default_relay_id(&clean_url);
            let name = default_relay_name(&clean_url);
            self.endpoints.push(RelayEndpoint {
                id,
                name,
                enabled: true,
                provider: if self.provider.trim().is_empty() {
                    default_relay_provider()
                } else {
                    self.provider.trim().to_owned()
                },
                url: clean_url,
                token: std::mem::take(&mut self.token),
                spki_pin_sha256: self.spki_pin_sha256.take(),
                extra: std::mem::take(&mut self.extra),
            });
            self.url.clear();
            changed = true;
        } else if !self.endpoints.is_empty()
            && (!self.url.is_empty()
                || !self.token.is_empty()
                || self.spki_pin_sha256.is_some()
                || !self.extra.is_empty())
        {
            self.url.clear();
            self.token.clear();
            self.spki_pin_sha256 = None;
            self.extra.clear();
            changed = true;
        }
        for ep in &mut self.endpoints {
            if ep.id.trim().is_empty() {
                ep.id = default_relay_id(&ep.url);
                changed = true;
            }
            if ep.name.trim().is_empty() {
                ep.name = default_relay_name(&ep.url);
                changed = true;
            }
            if ep.provider.trim().is_empty() {
                ep.provider = default_relay_provider();
                changed = true;
            }
        }
        if let Some(pref) = &self.preferred_id
            && !self.endpoints.iter().any(|e| &e.id == pref)
        {
            self.preferred_id = None;
            changed = true;
        }
        changed
    }

    /// Returns a normalized clone without mutating `self`.
    pub fn normalized(&self) -> Self {
        let mut copy = self.clone();
        copy.normalize();
        copy
    }

    /// Validates all endpoints, limits, URL canonicalization, uniqueness, and SPKI pins.
    pub fn validate_and_canonicalize(&mut self) -> Result<()> {
        self.normalize();
        ensure!(
            self.endpoints.len() <= MAX_STORED_RELAYS,
            "中继配置最多保存 {MAX_STORED_RELAYS} 组"
        );
        let mut seen_ids = BTreeSet::new();
        let mut seen_urls = BTreeSet::new();
        let mut enabled_count = 0usize;
        for ep in &mut self.endpoints {
            let id = ep.id.trim().to_owned();
            ensure!(
                !id.is_empty()
                    && id.len() <= 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "中继 ID 无效"
            );
            ensure!(seen_ids.insert(id.clone()), "中继 ID 重复");
            ep.id = id;
            ep.name = sanitize_alias(&ep.name).unwrap_or_else(|| default_relay_name(&ep.url));
            ep.url = validate_relay_url(&ep.url)?;
            ensure!(
                seen_urls.insert(ep.url.clone()),
                "存在重复的中继地址：{}",
                ep.url
            );
            ep.provider = if ep.provider.trim().is_empty() {
                default_relay_provider()
            } else {
                ep.provider.trim().to_owned()
            };
            ep.token = ep.token.trim().to_owned();
            if let Some(pin) = ep.spki_pin_sha256.take() {
                let trimmed = pin.trim();
                if !trimmed.is_empty() {
                    ep.spki_pin_sha256 = Some(validate_spki_pin_sha256(trimmed)?);
                }
            }
            if ep.enabled {
                enabled_count += 1;
            }
        }
        ensure!(
            enabled_count <= MAX_ENABLED_RELAYS,
            "同时启用的中继最多 {MAX_ENABLED_RELAYS} 组"
        );
        if let Some(pref) = &self.preferred_id
            && !self.endpoints.iter().any(|e| &e.id == pref)
        {
            self.preferred_id = None;
        }
        if self.enabled && enabled_count == 0 {
            bail!("请至少配置并启用一组有效中继");
        }
        Ok(())
    }

    pub fn has_enabled_endpoint(&self) -> bool {
        let norm = self.normalized();
        norm.endpoints
            .iter()
            .any(|e| e.enabled && !e.url.is_empty())
    }

    pub fn primary_endpoint(&self) -> Option<&RelayEndpoint> {
        if let Some(pref) = &self.preferred_id
            && let Some(ep) = self.endpoints.iter().find(|e| &e.id == pref && e.enabled)
        {
            return Some(ep);
        }
        self.endpoints
            .iter()
            .find(|e| e.enabled)
            .or_else(|| self.endpoints.first())
    }

    /// Upserts an endpoint by canonical URL without deleting any unrelated endpoints.
    /// Existing tokens are preserved when `token` is `None`; `Some("")` clears the token.
    pub fn upsert_by_url(
        &mut self,
        name: Option<&str>,
        url: &str,
        enabled: Option<bool>,
        token: Option<&str>,
        spki_pin_sha256: Option<Option<&str>>,
    ) -> Result<(String, bool)> {
        self.normalize();
        let canonical = validate_relay_url(url)?;
        let validated_pin = match spki_pin_sha256 {
            Some(Some(raw)) if !raw.trim().is_empty() => Some(Some(validate_spki_pin_sha256(raw)?)),
            Some(_) => Some(None),
            None => None,
        };
        if let Some(existing) = self.endpoints.iter_mut().find(|e| e.url == canonical) {
            if let Some(n) = name.and_then(sanitize_alias) {
                existing.name = n;
            }
            if let Some(en) = enabled {
                existing.enabled = en;
            }
            if let Some(tok) = token {
                existing.token = tok.trim().to_owned();
            }
            if let Some(pin) = validated_pin {
                existing.spki_pin_sha256 = pin;
            }
            let id = existing.id.clone();
            let enabled_count = self.endpoints.iter().filter(|e| e.enabled).count();
            ensure!(
                enabled_count <= MAX_ENABLED_RELAYS,
                "同时启用的中继最多 {MAX_ENABLED_RELAYS} 组"
            );
            return Ok((id, false));
        }

        ensure!(
            self.endpoints.len() < MAX_STORED_RELAYS,
            "中继配置最多保存 {MAX_STORED_RELAYS} 组"
        );
        let will_enable = enabled.unwrap_or(true);
        let enabled_count =
            self.endpoints.iter().filter(|e| e.enabled).count() + usize::from(will_enable);
        ensure!(
            enabled_count <= MAX_ENABLED_RELAYS,
            "同时启用的中继最多 {MAX_ENABLED_RELAYS} 组"
        );
        let mut id = default_relay_id(&canonical);
        while self.endpoints.iter().any(|e| e.id == id) {
            id = format!("r_{}", &crate::identity::random()[..12]);
        }
        self.endpoints.push(RelayEndpoint {
            id: id.clone(),
            name: name
                .and_then(sanitize_alias)
                .unwrap_or_else(|| default_relay_name(&canonical)),
            enabled: will_enable,
            provider: default_relay_provider(),
            url: canonical,
            token: token.map(|t| t.trim().to_owned()).unwrap_or_default(),
            spki_pin_sha256: validated_pin.flatten(),
            extra: BTreeMap::new(),
        });
        Ok((id, true))
    }
}

impl std::fmt::Debug for RelaySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySettings")
            .field("enabled", &self.enabled)
            .field("allow_incoming", &self.allow_incoming)
            .field("mode", &self.mode)
            .field("preferred_id", &self.preferred_id)
            .field("endpoints", &self.endpoints)
            .field("has_legacy_token", &(!self.token.is_empty()))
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
    pub shared_workspaces: Vec<SharedWorkspace>,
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
            shared_workspaces: Vec::new(),
            peers: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Migrates persisted v1/v2/v3/v4 settings to the current schema version.
    ///
    /// - v1/v2 -> v3: clears non-loopback pinned `ip` to unlock automatic multi-interface LAN discovery.
    /// - v3 -> v4: migrates legacy single `relay.url` into `relay.endpoints`.
    /// - v4 -> v5: adds `shared_workspaces` and per-peer `allow_remote_exec` / `allowed_share_ids` (all fail-closed by default).
    pub fn migrate_if_needed(&mut self) -> bool {
        let mut changed = self.relay.normalize();
        if self.schema_version < 3 && self.ip.is_some_and(|ip| !ip.is_loopback()) {
            self.ip = None;
            changed = true;
        }
        if self.schema_version < CURRENT_SCHEMA_VERSION {
            self.schema_version = CURRENT_SCHEMA_VERSION;
            changed = true;
        }
        changed
    }

    /// Validates and normalizes `shared_workspaces` and per-peer `allowed_share_ids`.
    /// Note: `allowed_share_ids: Some(vec![])` strictly means NO shares allowed (never collapsed to `None`).
    pub fn validate_shared_workspaces(&mut self) -> Result<()> {
        ensure!(
            self.shared_workspaces.len() <= MAX_SHARED_WORKSPACES,
            "共享目录最多配置 {MAX_SHARED_WORKSPACES} 个"
        );
        let mut seen_ids = BTreeSet::new();
        for ws in &mut self.shared_workspaces {
            ws.validate_and_normalize()?;
            ensure!(seen_ids.insert(ws.id.clone()), "共享目录 ID 重复");
        }
        for peer in self.peers.values_mut() {
            if let Some(ids) = &mut peer.allowed_share_ids {
                let mut dedup = BTreeSet::new();
                ids.retain(|id| {
                    let trimmed = id.trim();
                    !trimmed.is_empty() && dedup.insert(trimmed.to_owned())
                });
                for id in ids.iter_mut() {
                    *id = id.trim().to_owned();
                }
            }
        }
        Ok(())
    }

    /// Returns a JSON view safe to expose to the loopback Web UI:
    /// relay tokens are NEVER serialized and are replaced by `has_token`.
    pub fn public_view(&self) -> Value {
        let norm = self.relay.normalized();
        let primary = norm.primary_endpoint();
        let endpoints: Vec<Value> = norm
            .endpoints
            .iter()
            .map(RelayEndpoint::public_view)
            .collect();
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
                "enabled": norm.enabled,
                "allow_incoming": norm.allow_incoming,
                "mode": norm.mode,
                "preferred_id": norm.preferred_id,
                "endpoints": endpoints,
                "max_stored": MAX_STORED_RELAYS,
                "max_enabled": MAX_ENABLED_RELAYS,
                // Backward-compatible summary fields mirrored from the primary endpoint:
                "provider": primary.map(|e| e.provider.as_str()).unwrap_or(&norm.provider),
                "url": primary.map(|e| e.url.as_str()).unwrap_or(""),
                "has_token": primary.is_some_and(|e| !e.token.is_empty()),
                "spki_pin_sha256": primary.and_then(|e| e.spki_pin_sha256.clone()),
                "extra": primary.map(|e| e.extra.clone()).unwrap_or_default(),
            },
            "shared_workspaces": self.shared_workspaces,
            "max_shared_workspaces": MAX_SHARED_WORKSPACES,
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

    #[test]
    fn v3_relay_migrates_to_v4_endpoints_and_hides_all_tokens() -> Result<()> {
        let v3 = json!({
            "schema_version": 3,
            "self_id": "a".repeat(64),
            "enabled": true,
            "allow_incoming": true,
            "relay": {
                "enabled": true,
                "provider": "mink-relay",
                "allow_incoming": true,
                "url": "WSS://Relay-A.Example.com:443/v1/",
                "token": "top-secret-1",
                "spki_pin_sha256": null
            }
        });
        let mut s: Settings = serde_json::from_value(v3)?;
        assert!(s.migrate_if_needed());
        assert_eq!(s.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(s.relay.endpoints.len(), 1);
        assert_eq!(s.relay.endpoints[0].url, "wss://relay-a.example.com/v1");
        assert_eq!(s.relay.endpoints[0].token, "top-secret-1");
        assert!(s.relay.url.is_empty());
        assert!(s.relay.token.is_empty());

        let view = s.public_view();
        assert_eq!(view["relay"]["endpoints"][0]["has_token"], true);
        assert!(view["relay"]["endpoints"][0].get("token").is_none());
        assert!(!view.to_string().contains("top-secret-1"));
        Ok(())
    }

    #[test]
    fn relay_limits_and_upsert_preserve_unrelated_endpoints_and_tokens() -> Result<()> {
        let mut r = RelaySettings {
            enabled: true,
            ..Default::default()
        };
        for i in 1..=MAX_ENABLED_RELAYS {
            r.upsert_by_url(
                Some(&format!("Node {i}")),
                &format!("wss://r{i}.example.com"),
                Some(true),
                Some(&format!("tok-{i}")),
                None,
            )?;
        }
        // Enabling a 5th relay fails MAX_ENABLED_RELAYS.
        assert!(
            r.upsert_by_url(
                Some("Node 5"),
                "wss://r5.example.com",
                Some(true),
                None,
                None
            )
            .is_err()
        );
        // Adding disabled relays up to MAX_STORED_RELAYS succeeds; 17th fails.
        for i in (MAX_ENABLED_RELAYS + 1)..=MAX_STORED_RELAYS {
            r.upsert_by_url(
                Some(&format!("Backup {i}")),
                &format!("wss://r{i}.example.com"),
                Some(false),
                None,
                None,
            )?;
        }
        assert!(
            r.upsert_by_url(
                Some("Too Many"),
                "wss://r99.example.com",
                Some(false),
                None,
                None
            )
            .is_err()
        );
        // Upsert by canonical URL updates name without wiping existing token or other relays.
        let (id, created) = r.upsert_by_url(
            Some("Shanghai Primary"),
            "WSS://R1.EXAMPLE.COM:443/",
            None,
            None,
            None,
        )?;
        assert!(!created);
        assert_eq!(r.endpoints.len(), MAX_STORED_RELAYS);
        let ep = r.endpoints.iter().find(|e| e.id == id).unwrap();
        assert_eq!(ep.name, "Shanghai Primary");
        assert_eq!(ep.token, "tok-1");
        r.validate_and_canonicalize()?;
        Ok(())
    }

    #[test]
    fn v4_settings_migrate_to_v5_fail_closed_and_validate_shared_workspaces() -> Result<()> {
        let v4 = json!({
            "schema_version": 4,
            "self_id": "a".repeat(64),
            "enabled": true,
            "allow_incoming": true,
            "peers": {
                "b".repeat(64): {
                    "alias": "Cloud",
                    "allow_control": true,
                    "allow_relay": true
                }
            }
        });
        let mut s: Settings = serde_json::from_value(v4)?;
        assert_eq!(s.schema_version, 4);
        assert!(s.migrate_if_needed());
        assert_eq!(s.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(s.shared_workspaces.is_empty());
        let peer = &s.peers[&"b".repeat(64)];
        assert!(!peer.allow_remote_exec);
        assert!(peer.allowed_share_ids.is_none());

        // Read-only workspace forces allow_shell = false on validation.
        s.shared_workspaces.push(SharedWorkspace {
            id: "ws_123456789abc".into(),
            label: "  My\nRepo  ".into(),
            path: std::env::temp_dir(),
            read_only: true,
            allow_shell: true,
        });
        s.validate_shared_workspaces()?;
        assert_eq!(s.shared_workspaces[0].label, "My Repo");
        assert!(!s.shared_workspaces[0].allow_shell);

        // Duplicate share IDs and relative paths are rejected.
        let mut bad_rel = s.clone();
        bad_rel.shared_workspaces.push(SharedWorkspace {
            id: "ws_rel".into(),
            label: "Rel".into(),
            path: PathBuf::from("relative/path"),
            read_only: false,
            allow_shell: true,
        });
        assert!(bad_rel.validate_shared_workspaces().is_err());

        let mut bad_dup = s.clone();
        bad_dup
            .shared_workspaces
            .push(s.shared_workspaces[0].clone());
        assert!(bad_dup.validate_shared_workspaces().is_err());

        let view = s.public_view();
        assert_eq!(view["shared_workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(view["max_shared_workspaces"], MAX_SHARED_WORKSPACES);
        Ok(())
    }
}
