use crate::capabilities::source::{CapabilityExposure, SourceLevel, SourceMeta};
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ContextFileCapability {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct LoadedContextFile {
    pub context_file: ContextFileCapability,
    pub source: SourceMeta,
    pub exposure: CapabilityExposure,
    pub revision: String,
}

#[derive(Debug, Clone, Default)]
pub struct ContextFileSnapshot {
    pub all: Vec<LoadedContextFile>,
    pub always_apply: Vec<LoadedContextFile>,
    pub warnings: Vec<crate::capabilities::CapabilityWarning>,
    pub dependency_fingerprint: String,
}

const MAX_CONTEXT_FILE_BYTES: usize = 1024 * 1024;

pub fn build_default_context_file_snapshot(cwd: &Path, home: &Path) -> Result<ContextFileSnapshot> {
    build_context_file_snapshot(cwd, home, true)
}

pub(crate) fn build_context_file_snapshot(
    cwd: &Path,
    home: &Path,
    allow_local_workspace: bool,
) -> Result<ContextFileSnapshot> {
    let mut all = Vec::new();
    let mut warnings = Vec::new();
    let canonical_cwd = allow_local_workspace.then(|| cwd.canonicalize());
    for (base, name, provider_id, provider_name, level) in [
        (
            home.join(".mink"),
            "global",
            "user-instructions",
            "user instructions",
            SourceLevel::User,
        ),
        (
            cwd.to_path_buf(),
            "project",
            "project-instructions",
            "project instructions",
            SourceLevel::Project,
        ),
    ] {
        if level == SourceLevel::Project && !allow_local_workspace {
            continue;
        }
        let Some(path) = find_instruction_file_in_dir(&base) else {
            continue;
        };
        if level == SourceLevel::Project {
            let Ok(root) = canonical_cwd
                .as_ref()
                .expect("project workspace discovery enabled")
                .as_ref()
            else {
                warnings.push(crate::capabilities::CapabilityWarning {
                    provider_id: provider_id.to_string(),
                    message: format!(
                        "ignoring project instruction file {}: cannot resolve project root",
                        path.display()
                    ),
                });
                continue;
            };
            let canon_path = match path.canonicalize() {
                Ok(p) => p,
                Err(error) => {
                    warnings.push(crate::capabilities::CapabilityWarning {
                        provider_id: provider_id.to_string(),
                        message: format!(
                            "ignoring project instruction file {}: {error}",
                            path.display()
                        ),
                    });
                    continue;
                }
            };
            if canon_path != *root && !canon_path.starts_with(root) {
                warnings.push(crate::capabilities::CapabilityWarning {
                    provider_id: provider_id.to_string(),
                    message: format!(
                        "ignoring project instruction file {} outside project root",
                        path.display()
                    ),
                });
                continue;
            }
        }
        let content = match crate::tools::file::read_regular_file_to_string_bounded(
            &path,
            MAX_CONTEXT_FILE_BYTES,
        ) {
            Ok(content) => content,
            Err(error) if level == SourceLevel::Project => {
                warnings.push(crate::capabilities::CapabilityWarning {
                    provider_id: provider_id.to_string(),
                    message: format!(
                        "ignoring unreadable project instruction file {}: {error:#}",
                        path.display()
                    ),
                });
                continue;
            }
            Err(error) => return Err(error),
        };
        if content.trim().is_empty() {
            continue;
        }
        all.push(LoadedContextFile {
            revision: crate::capabilities::fingerprint::sha256_hex(&content),
            context_file: ContextFileCapability {
                name: name.to_string(),
                content,
            },
            source: SourceMeta {
                provider_id: provider_id.to_string(),
                provider_name: provider_name.to_string(),
                level,
                source_path: Some(path),
                display_label: Some(crate::capabilities::source::display_label(&base, cwd, home)),
            },
            exposure: CapabilityExposure::ModelDiscoverable,
        });
    }
    let always_apply = all
        .iter()
        .filter(|file| !matches!(file.exposure, CapabilityExposure::HostOnly))
        .cloned()
        .collect::<Vec<_>>();
    let dependency_fingerprint = compute_dependency_fingerprint(&always_apply);
    Ok(ContextFileSnapshot {
        all,
        always_apply,
        warnings,
        dependency_fingerprint,
    })
}

fn find_instruction_file_in_dir(dir: &Path) -> Option<PathBuf> {
    let candidates = [
        dir.join("AGENTS.md"),
        dir.join("AGENT.md"),
        dir.join("CLAUDE.md"),
        dir.join(".claude/CLAUDE.md"),
    ];
    candidates.into_iter().find(|path| path.is_file())
}

fn compute_dependency_fingerprint(always_apply: &[LoadedContextFile]) -> String {
    let mut input = String::new();
    for file in always_apply {
        input.push_str("context-file\0");
        input.push_str(&file.context_file.name);
        input.push('\0');
        input.push_str(&file.source.provider_id);
        input.push('\0');
        input.push_str(&file.revision);
        input.push('\0');
    }
    crate::capabilities::fingerprint::sha256_hex(&input)
}

#[cfg(test)]
#[path = "context_files_tests.rs"]
mod tests;
