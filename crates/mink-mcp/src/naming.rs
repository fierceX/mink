use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_TOOL_NAME_LEN: usize = 64;

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct McpToolRef {
    pub server: String,
    pub tool: String,
}

/// Deterministic bidirectional mapping between `(server, original_tool)` and
/// Mink's model-visible tool identifier (`mcp__<server>__<tool>`).
///
/// Generated names are always valid Python identifiers (`^[A-Za-z_][A-Za-z0-9_]*$`,
/// non-keyword) and <= 64 bytes so they work both on OpenAI-compatible wire APIs
/// and inside Mink PTC `RunCode`.
#[derive(Debug, Clone, Default)]
pub struct McpToolNameMap {
    forward: BTreeMap<McpToolRef, String>,
    reverse: BTreeMap<String, McpToolRef>,
}

impl McpToolNameMap {
    pub fn build<I>(tools: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut sorted: Vec<McpToolRef> = tools
            .into_iter()
            .map(|(server, tool)| McpToolRef { server, tool })
            .collect();
        sorted.sort();
        sorted.dedup();

        let mut used = BTreeSet::new();
        let mut forward = BTreeMap::new();
        let mut reverse = BTreeMap::new();

        for tool_ref in sorted {
            let candidate = format_base_name(&tool_ref.server, &tool_ref.tool);
            let final_name = if candidate.len() <= MAX_TOOL_NAME_LEN
                && !used.contains(&candidate)
                && is_valid_python_ident(&candidate)
            {
                candidate
            } else {
                disambiguate_name(&candidate, &tool_ref.server, &tool_ref.tool, &used)
            };
            used.insert(final_name.clone());
            forward.insert(tool_ref.clone(), final_name.clone());
            reverse.insert(final_name, tool_ref);
        }

        Self { forward, reverse }
    }

    pub fn exposed_name(&self, server: &str, tool: &str) -> Option<&str> {
        self.forward
            .get(&McpToolRef {
                server: server.to_string(),
                tool: tool.to_string(),
            })
            .map(String::as_str)
    }

    pub fn resolve(&self, exposed: &str) -> Option<&McpToolRef> {
        self.reverse.get(exposed)
    }
}

fn format_base_name(server: &str, tool: &str) -> String {
    let s = sanitize_segment(server);
    let t = sanitize_segment(tool);
    format!("mcp__{s}__{t}")
}

fn sanitize_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("unnamed");
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn disambiguate_name(base: &str, server: &str, tool: &str, used: &BTreeSet<String>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.as_bytes());
    hasher.update(b"\0");
    hasher.update(tool.as_bytes());
    let hex = hex_encode(&hasher.finalize());

    for salt in 0usize.. {
        let suffix = if salt == 0 {
            hex[..8].to_string()
        } else {
            let mut extra = Sha256::new();
            extra.update(hex.as_bytes());
            extra.update(salt.to_le_bytes());
            hex_encode(&extra.finalize())[..8].to_string()
        };
        // 55 + 1 ('_') + 8 = 64
        let max_prefix = MAX_TOOL_NAME_LEN - 1 - suffix.len();
        let prefix: String = base.chars().take(max_prefix).collect();
        let prefix = prefix.trim_end_matches('_');
        let prefix = if prefix.is_empty() { "mcp" } else { prefix };
        let candidate = format!("{prefix}_{suffix}");
        if !used.contains(&candidate) && is_valid_python_ident(&candidate) {
            return candidate;
        }
    }
    unreachable!("infinite salt loop always finds an unused hash")
}

pub fn is_valid_python_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    !PYTHON_KEYWORDS.contains(&name)
}
