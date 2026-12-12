#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    Flash,
    Pro,
    Model(String),
    Provider(String),
    Compact,
    Goal(crate::local::GoalCommand),
    /// Read-only goal detail view, mirroring the status-bar marker.
    Goals,
    Help,
    Skills,
    Mcp,
    Plan,
    Todos,
    Turns,
    Trace {
        open: bool,
    },
    Inputs,
    Status,
    Latest,
    Details,
    Resume(String),
    Withdraw(String),
    SubAgent(String),
    Artifact(String),
    Theme(Option<String>),
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    pub name: &'static str,
    pub args_hint: &'static str,
    pub description: &'static str,
    pub takes_args: bool,
}

pub(crate) const SLASH_COMMAND_SPECS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/turns",
        args_hint: "",
        description: "Browse & jump to session turns",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/trace",
        args_hint: "[open]",
        description: "Export HTML trace (or export & open)",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/theme",
        args_hint: "[auto|light|dark]",
        description: "View or switch TUI color theme",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/plan",
        args_hint: "",
        description: "Open current plan detail",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/todos",
        args_hint: "",
        description: "Open current todo checklist",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/goals",
        args_hint: "",
        description: "Open active goal contract & review",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/goal",
        args_hint: "<subcmd|text>",
        description: "Create or control cross-turn goal",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/status",
        args_hint: "",
        description: "Open full session statistics",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/inputs",
        args_hint: "",
        description: "Inspect pending or unapplied inputs",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/details",
        args_hint: "",
        description: "Open card & artifact selector",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/latest",
        args_hint: "",
        description: "Jump to latest transcript output",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/compact",
        args_hint: "",
        description: "Force context compaction",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/flash",
        args_hint: "",
        description: "Switch to flash model alias",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/pro",
        args_hint: "",
        description: "Switch to pro model alias",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/provider",
        args_hint: "[name [model] | list | reload]",
        description: "List or switch API providers",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/model",
        args_hint: "<name>",
        description: "Switch to a specific model or alias",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/skills",
        args_hint: "",
        description: "List discoverable skills",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/mcp",
        args_hint: "",
        description: "Show MCP server & tool status",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/artifact",
        args_hint: "<id>",
        description: "Preview an artifact by ID",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/sub-agent",
        args_hint: "<id>",
        description: "Inspect a sub-agent transcript",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/resume",
        args_hint: "<id>",
        description: "Resume an unapplied input",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/withdraw",
        args_hint: "<id>",
        description: "Withdraw a pending input",
        takes_args: true,
    },
    SlashCommandSpec {
        name: "/help",
        args_hint: "",
        description: "Show TUI keybindings & commands",
        takes_args: false,
    },
    SlashCommandSpec {
        name: "/quit",
        args_hint: "",
        description: "Exit TUI",
        takes_args: false,
    },
];

pub(crate) fn filter_slash_commands(query: &str) -> Vec<SlashCommandSpec> {
    let q = query.trim().trim_start_matches('/').to_ascii_lowercase();
    if q.is_empty() {
        return SLASH_COMMAND_SPECS.to_vec();
    }
    let mut scored: Vec<(u8, usize, SlashCommandSpec)> = Vec::new();
    for (idx, spec) in SLASH_COMMAND_SPECS.iter().enumerate() {
        let name = spec.name.trim_start_matches('/').to_ascii_lowercase();
        let score = if name == q {
            4
        } else if name.starts_with(&q) {
            3
        } else if name.contains(&q) {
            2
        } else if is_subsequence(&q, &name) || spec.description.to_ascii_lowercase().contains(&q) {
            1
        } else {
            0
        };
        if score > 0 {
            scored.push((score, idx, *spec));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, spec)| spec).collect()
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut cur) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == cur {
            let Some(next) = chars.next() else {
                return true;
            };
            cur = next;
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlashCommandError {
    pub input: String,
    /// Parser-supplied explanation, when it has one worth showing: a misspelled
    /// subcommand names the command it probably meant.
    pub message: Option<String>,
}

pub(crate) fn parse_slash_command(input: &str) -> Result<Option<SlashCommand>, SlashCommandError> {
    if !input.starts_with('/') || mink::runtime::is_web_retrieval_command(input) {
        return Ok(None);
    }

    let command = match input {
        _ if input == "/goal" || input.starts_with("/goal ") => {
            SlashCommand::Goal(crate::local::parse_goal_command(input).map_err(|error| {
                SlashCommandError {
                    input: input.into(),
                    message: Some(error.to_string()),
                }
            })?)
        }
        "/flash" => SlashCommand::Flash,
        "/pro" => SlashCommand::Pro,
        "/compact" => SlashCommand::Compact,
        "/help" => SlashCommand::Help,
        "/goals" => SlashCommand::Goals,
        "/skills" => SlashCommand::Skills,
        "/mcp" => SlashCommand::Mcp,
        "/plan" => SlashCommand::Plan,
        "/todos" => SlashCommand::Todos,
        "/turns" => SlashCommand::Turns,
        "/trace" => SlashCommand::Trace { open: false },
        _ if input.starts_with("/trace ") => {
            let arg = input["/trace ".len()..].trim();
            if arg.is_empty() {
                SlashCommand::Trace { open: false }
            } else if arg == "open" {
                SlashCommand::Trace { open: true }
            } else {
                return Err(SlashCommandError {
                    input: input.to_string(),
                    message: Some("Usage: /trace [open].".into()),
                });
            }
        }
        "/inputs" => SlashCommand::Inputs,
        "/status" => SlashCommand::Status,
        "/latest" => SlashCommand::Latest,
        "/details" => SlashCommand::Details,
        _ if input.starts_with("/resume ") && !input[8..].trim().is_empty() => {
            SlashCommand::Resume(input[8..].trim().to_string())
        }
        _ if input.starts_with("/withdraw ") && !input[10..].trim().is_empty() => {
            SlashCommand::Withdraw(input[10..].trim().to_string())
        }
        _ if input.starts_with("/sub-agent ")
            && !input["/sub-agent ".len()..].trim().is_empty() =>
        {
            SlashCommand::SubAgent(input["/sub-agent ".len()..].trim().to_string())
        }
        _ if input.starts_with("/artifact ") && !input["/artifact ".len()..].trim().is_empty() => {
            SlashCommand::Artifact(input["/artifact ".len()..].trim().to_string())
        }
        "/theme" => SlashCommand::Theme(None),
        _ if input.starts_with("/theme ") => {
            let arg = input["/theme ".len()..].trim();
            if arg.is_empty() {
                SlashCommand::Theme(None)
            } else {
                SlashCommand::Theme(Some(arg.to_string()))
            }
        }
        "/exit" | "/quit" | "/q" => SlashCommand::Quit,
        _ if input == "/provider" || input.starts_with("/provider ") => {
            SlashCommand::Provider(input[9..].trim().into())
        }
        "/model" => SlashCommand::Model(String::new()),
        _ if input.starts_with("/model ") && !input["/model ".len()..].trim().is_empty() => {
            SlashCommand::Model(input["/model ".len()..].trim().to_string())
        }
        _ => {
            return Err(SlashCommandError {
                input: input.to_string(),
                message: None,
            });
        }
    };

    Ok(Some(command))
}
