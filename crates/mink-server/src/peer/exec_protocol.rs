//! Wire protocol types shared between Server A (`PeerToolDispatcher`) and
//! Server B (`/api/exec/*`).

use mink::runtime::tools::ProcessTermination;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecWorkspaceWire {
    pub id: String,
    pub label: String,
    pub path: String,
    pub read_only: bool,
    pub allow_shell: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecWorkspacesResponse {
    pub boot_id: String,
    pub os: String,
    pub arch: String,
    pub workspaces: Vec<ExecWorkspaceWire>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecToolCallWire {
    #[serde(default)]
    pub call_id: String,
    pub name: String,
    pub input: Value,
    #[serde(default)]
    pub allowed_ptc_tools: Option<Vec<String>>,
    #[serde(default)]
    pub memo_epoch: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecToolsRequest {
    pub share_id: String,
    pub session_id: String,
    pub call: ExecToolCallWire,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecImageWire {
    pub bytes_base64: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "code", rename_all = "snake_case")]
pub(crate) enum ExecTerminationWire {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    Interrupted,
}

impl From<ProcessTermination> for ExecTerminationWire {
    fn from(value: ProcessTermination) -> Self {
        match value {
            ProcessTermination::Exited(code) => Self::Exited(code),
            ProcessTermination::Signaled(sig) => Self::Signaled(sig),
            ProcessTermination::TimedOut => Self::TimedOut,
            ProcessTermination::Interrupted => Self::Interrupted,
        }
    }
}

impl From<ExecTerminationWire> for ProcessTermination {
    fn from(value: ExecTerminationWire) -> Self {
        match value {
            ExecTerminationWire::Exited(code) => Self::Exited(code),
            ExecTerminationWire::Signaled(sig) => Self::Signaled(sig),
            ExecTerminationWire::TimedOut => Self::TimedOut,
            ExecTerminationWire::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecToolsResponse {
    pub text: String,
    pub is_error: bool,
    #[serde(default)]
    pub tool_error: bool,
    #[serde(default)]
    pub is_argument_error: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub no_mutation: bool,
    #[serde(default)]
    pub termination: Option<ExecTerminationWire>,
    #[serde(default)]
    pub conversation_content: Option<String>,
    #[serde(default)]
    pub structured_value: Option<Value>,
    #[serde(default)]
    pub images: Vec<ExecImageWire>,
    #[serde(default)]
    pub edited_paths: Vec<String>,
    pub elapsed_ms: u64,
}
