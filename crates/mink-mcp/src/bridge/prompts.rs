use crate::manager::McpHub;
use mink::runtime::{CapabilityExposure, RuntimeSkill};

/// Materialize zero-argument MCP prompts as discoverable `RuntimeSkill`s so
/// models can load them via `Read skill://mcp:<server>:<prompt>`.
pub fn build_zero_arg_prompt_skills(hub: &McpHub) -> Vec<RuntimeSkill> {
    let mut skills = Vec::new();
    for cached in hub.cached_prompts() {
        let Some(content) = cached.zero_arg_content else {
            continue;
        };
        let skill_name = format!("mcp:{}:{}", cached.server, cached.prompt.name);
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
