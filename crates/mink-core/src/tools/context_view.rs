use crate::context::ToolContext;
use crate::tools::metadata::{ApprovalTier, ToolMetadata, ToolResultKind};
use crate::tools::runner::{ToolExec, ToolOutcome};

/// Deferred context-view command resolved by `TurnExecutor::execute_tools_inner`
/// before batch tool results are appended to `conversation.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextViewCommand {
    SelectProjection {
        reason: String,
        focus: Option<String>,
    },
}

pub struct SelectProjectionTool;

impl ToolExec for SelectProjectionTool {
    fn metadata(&self) -> ToolMetadata {
        ToolMetadata::new(
            "SelectProjection",
            ApprovalTier::Write,
            ToolResultKind::Control,
        )
        .mutating()
        .explicit_only()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> anyhow::Result<ToolOutcome> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            reason: String,
            #[serde(default)]
            focus: Option<String>,
        }
        let args: Args = crate::tools::args::decode_args(input)?;
        let reason = args.reason.trim().to_string();
        if reason.is_empty() {
            return Err(crate::tools::args::invalid_input(
                "SelectProjection requires a non-empty 'reason'",
            ));
        }
        let focus = args.focus.and_then(|raw| {
            let trimmed = raw.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        Ok(ToolOutcome::context_view(
            ContextViewCommand::SelectProjection { reason, focus },
            "Pending projection selection.",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::args::is_argument_error;
    use serde_json::json;

    #[tokio::test]
    async fn select_projection_decodes_valid_arguments_and_flags_bad_input_as_model_format()
    -> anyhow::Result<()> {
        let ctx = crate::regression::test_context_for_agent("select-projection-tool").await?;
        let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());

        let outcome = SelectProjectionTool.execute(
            &json!({"reason": "  finished exploration  ", "focus": "  keep build errors  "}),
            &tool_ctx,
        )?;
        assert_eq!(
            outcome.context_view_command,
            Some(ContextViewCommand::SelectProjection {
                reason: "finished exploration".into(),
                focus: Some("keep build errors".into()),
            })
        );

        let no_focus = SelectProjectionTool.execute(&json!({"reason": "phase done"}), &tool_ctx)?;
        assert_eq!(
            no_focus.context_view_command,
            Some(ContextViewCommand::SelectProjection {
                reason: "phase done".into(),
                focus: None,
            })
        );

        let empty_reason = SelectProjectionTool
            .execute(&json!({"reason": "   "}), &tool_ctx)
            .unwrap_err();
        assert!(is_argument_error(&empty_reason), "{empty_reason:#}");

        let unknown = SelectProjectionTool
            .execute(&json!({"reason": "ok", "extra": 1}), &tool_ctx)
            .unwrap_err();
        assert!(is_argument_error(&unknown), "{unknown:#}");

        let missing = SelectProjectionTool
            .execute(&json!({}), &tool_ctx)
            .unwrap_err();
        assert!(is_argument_error(&missing), "{missing:#}");
        Ok(())
    }

    #[test]
    fn select_projection_wire_text_separates_phase_start_from_conclusion_only() {
        let tools: Vec<serde_json::Value> =
            serde_json::from_str(crate::assets::TOOLS_JSON).expect("tools.json parses");
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "SelectProjection")
            .expect("SelectProjection stays on the wire");
        let description = tool["description"].as_str().expect("description");
        assert!(
            description.contains("start a new task or phase"),
            "{description}"
        );
        assert!(
            description.contains("only step left is writing the conclusion"),
            "{description}"
        );
        assert!(
            !description.contains("after finishing a subtask"),
            "the wrap-up wording must be gone: {description}"
        );
        let focus = tool["input_schema"]["properties"]["focus"]["description"]
            .as_str()
            .expect("focus description");
        assert!(
            focus.contains("Required when the next step is writing a conclusion"),
            "{focus}"
        );
        assert!(focus.contains("measured numbers"), "{focus}");
    }
}
