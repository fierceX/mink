use crate::manager::McpHub;
use mink::runtime::{CapabilityExposure, RuntimeSkill};
use std::collections::HashSet;

fn sanitize_segment(raw: &str) -> String {
    let mut out: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if matches!(ch, '/' | '\\') || ch.is_control() {
                '_'
            } else {
                ch
            }
        })
        .collect();
    while out.contains("..") {
        out = out.replace("..", "_");
    }
    out.trim_start_matches('.').trim().to_string()
}

fn is_valid_skill_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed == name
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.chars().any(char::is_control)
}

/// Materialize zero-argument MCP prompts as discoverable `RuntimeSkill`s so
/// models can load them via `Read skill://mcp:<server>:<prompt>`.
pub fn build_zero_arg_prompt_skills(hub: &McpHub) -> Vec<RuntimeSkill> {
    let mut skills = Vec::new();
    let mut seen = HashSet::new();
    for cached in hub.cached_prompts() {
        let Some(content) = cached.zero_arg_content else {
            continue;
        };
        let server = sanitize_segment(&cached.server);
        let prompt = sanitize_segment(&cached.prompt.name);
        if server.is_empty() || prompt.is_empty() {
            continue;
        }
        let skill_name = format!("mcp:{server}:{prompt}");
        if !is_valid_skill_name(&skill_name) || !seen.insert(skill_name.clone()) {
            continue;
        }
        let description = cached.prompt.description.clone().unwrap_or_else(|| {
            format!(
                "MCP prompt '{}' from '{}'",
                cached.prompt.name, cached.server
            )
        });
        skills.push(
            RuntimeSkill::new(skill_name, description, content)
                .with_exposure(CapabilityExposure::ModelDiscoverable),
        );
    }
    skills
}
