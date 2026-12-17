use crate::context::ToolContext;
use crate::resources::selector::ReadPathSelection;
use anyhow::{Result, anyhow, bail};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Resource {
    pub canonical_url: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ResourceRequest {
    pub resource_url: String,
}

pub trait ResourceHandler: Send + Sync {
    fn scheme(&self) -> &'static str;

    fn resolve(&self, req: &ResourceRequest, ctx: &ToolContext) -> Result<Resource>;
}

#[derive(Default)]
pub struct ResourceRouter {
    handlers: HashMap<&'static str, Arc<dyn ResourceHandler>>,
    built_in_schemes: BTreeSet<&'static str>,
}

impl ResourceRouter {
    pub fn with_builtin_handlers() -> Self {
        Self::default()
            .with_builtin(crate::resources::artifact::ArtifactResourceHandler)
            .with_builtin(crate::resources::rule::RuleResourceHandler)
            .with_builtin(crate::resources::skill::SkillResourceHandler)
            .with_builtin(crate::resources::session::SessionResourceHandler::default())
    }

    pub(crate) fn clone_with_session_dir(&self, session_dir: std::path::PathBuf) -> Self {
        let mut handlers = self.handlers.clone();
        handlers.insert(
            "session",
            Arc::new(
                crate::resources::session::SessionResourceHandler::for_session_dir(session_dir),
            ),
        );
        Self {
            handlers,
            built_in_schemes: self.built_in_schemes.clone(),
        }
    }

    pub fn with_builtin<H: ResourceHandler + 'static>(mut self, handler: H) -> Self {
        self.register(Arc::new(handler), true)
            .expect("built-in resource handler registration must be valid");
        self
    }

    pub fn register(&mut self, handler: Arc<dyn ResourceHandler>, built_in: bool) -> Result<()> {
        let scheme = handler.scheme();
        validate_scheme(scheme)?;
        if self.handlers.contains_key(scheme) {
            bail!("Error: resource handler for scheme '{scheme}' is already registered");
        }
        if built_in {
            self.built_in_schemes.insert(scheme);
        }
        self.handlers.insert(scheme, handler);
        Ok(())
    }

    #[cfg(test)]
    pub fn replace_handler_for_tests(&mut self, handler: Arc<dyn ResourceHandler>) -> Result<()> {
        let scheme = handler.scheme();
        validate_scheme(scheme)?;
        if self.built_in_schemes.contains(scheme) {
            bail!("Error: cannot replace built-in resource handler for scheme '{scheme}'");
        }
        self.handlers.insert(scheme, handler);
        Ok(())
    }

    pub fn can_handle(&self, path_without_selector: &str) -> bool {
        parse_resource_scheme(path_without_selector)
            .map(|scheme| self.handlers.contains_key(scheme))
            .unwrap_or(false)
    }

    pub fn is_url_like(&self, path_without_selector: &str) -> bool {
        parse_resource_scheme(path_without_selector).is_some()
    }

    pub fn resolve(&self, selection: &ReadPathSelection, ctx: &ToolContext) -> Result<Resource> {
        let scheme = parse_resource_scheme(&selection.path)
            .ok_or_else(|| anyhow!("Error: not a resource URL: {}", selection.path))?;
        let handler = self
            .handlers
            .get(scheme)
            .ok_or_else(|| anyhow!("Error: unknown resource scheme: {scheme}"))?;
        let req = ResourceRequest {
            resource_url: selection.path.clone(),
        };
        handler.resolve(&req, ctx)
    }
}

fn parse_resource_scheme(input: &str) -> Option<&str> {
    let (scheme, _) = input.split_once("://")?;
    is_valid_scheme(scheme).then_some(scheme)
}

fn validate_scheme(scheme: &str) -> Result<()> {
    if is_valid_scheme(scheme) {
        Ok(())
    } else {
        bail!("Error: invalid resource scheme: {scheme}")
    }
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '+' | '.' | '-')
        })
}

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;
