use crate::McpHub;
use crate::config::{McpTrustPolicy, load_layered};
use crate::plugin::McpPlugin;
use anyhow::Context;
use mink_rim::{Disposer, RimBundle, RimInstallContext};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const MCP_HUB_SEAT: &str = "mcp.hub";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct McpRimPatch {
    config_path: Option<PathBuf>,
    home: Option<PathBuf>,
    cwd: Option<PathBuf>,
    trust_project: bool,
}

/// Optional `mink-rim` bundle mounting an [`McpHub`] onto a [`RimProfile`] and
/// binding its shutdown disposer to the bundle's [`Scope`](mink_rim::Scope).
pub struct McpRimBundle {
    hub: Option<Arc<McpHub>>,
}

impl McpRimBundle {
    pub fn new() -> Self {
        Self { hub: None }
    }

    pub fn with_hub(hub: Arc<McpHub>) -> Self {
        Self { hub: Some(hub) }
    }
}

impl Default for McpRimBundle {
    fn default() -> Self {
        Self::new()
    }
}

impl RimBundle for McpRimBundle {
    fn id(&self) -> &'static str {
        "mcp"
    }

    fn install(
        &self,
        ctx: &mut RimInstallContext<'_>,
        patch: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let parsed: McpRimPatch = if patch.is_null() {
            McpRimPatch::default()
        } else {
            serde_json::from_value(patch.clone()).context("invalid mink-rim mcp bundle patch")?
        };

        let (hub, owns_hub) = if let Some(hub) = &self.hub {
            (Arc::clone(hub), false)
        } else {
            let home = parsed
                .home
                .clone()
                .or_else(|| {
                    std::env::var_os("MINK_HOME")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
                .or_else(|| {
                    std::env::var_os("HOME")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "McpRimBundle requires `home` in patch or MINK_HOME/HOME environment"
                    )
                })?;
            let policy = if parsed.trust_project {
                McpTrustPolicy::TrustAll
            } else {
                McpTrustPolicy::UserOnly
            };
            let loaded = load_layered(
                &home,
                parsed.cwd.as_deref(),
                parsed.config_path.as_deref(),
                policy,
            )?;
            let rt = tokio::runtime::Handle::try_current()
                .context("McpRimBundle requires an active Tokio runtime when connecting inline")?;
            if rt.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
                anyhow::bail!(
                    "McpRimBundle inline connect requires a multi-threaded Tokio runtime; pre-connect McpHub asynchronously and pass it via McpRimBundle::with_hub"
                );
            }
            let hub = tokio::task::block_in_place(|| rt.block_on(McpHub::connect_loaded(loaded)))?;
            (hub, true)
        };

        ctx.register_seat_provider(MCP_HUB_SEAT, "mink-mcp", Arc::clone(&hub), |h| {
            !h.is_shutting_down()
        })?;

        let plugin = McpPlugin::from_hub(Arc::clone(&hub));
        ctx.options().apply_plugin(&plugin)?;

        if owns_hub {
            let hub_for_dispose = Arc::clone(&hub);
            ctx.push_disposer(
                "mink-mcp:rim-hub-shutdown",
                Disposer::new(move || {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let h = Arc::clone(&hub_for_dispose);
                        handle.spawn(async move {
                            h.shutdown(Duration::from_secs(2)).await;
                        });
                    } else {
                        hub_for_dispose.begin_shutdown();
                    }
                }),
            );
        }

        Ok(())
    }
}
