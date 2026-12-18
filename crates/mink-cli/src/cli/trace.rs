use super::CliExit;
use anyhow::{Result, bail};
use mink::runtime::session::SessionCatalog;
use mink_trace::{LoadOptions, load_trace, to_html, to_otlp_json, to_perfetto_json};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TraceFormat {
    Perfetto,
    Otlp,
    Html,
}

/// Match `mink trace <subcommand>` without hijacking single-word prompts like
/// `mink "trace"`.
pub(super) fn is_trace_command(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some("trace") && args.len() >= 2
}

pub(super) async fn run_trace_command(args: &[String], home: &Path, cwd: &Path) -> Result<CliExit> {
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    match sub {
        "-h" | "--help" | "help" => {
            print_trace_usage();
            return Ok(CliExit { code: 0 });
        }
        "export" => {}
        other => {
            bail!("unknown trace subcommand: {other} (try `mink trace --help`)");
        }
    }

    let rest = &args[2..];
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        print_trace_export_usage();
        return Ok(CliExit { code: 0 });
    }

    let mut target: Option<String> = None;
    let mut format = TraceFormat::Perfetto;
    let mut output_path: Option<PathBuf> = None;
    let mut opts = LoadOptions::default();

    let mut i = 0usize;
    while i < rest.len() {
        let arg = &rest[i];
        let (flag, inline) = if arg.starts_with("--") {
            match arg.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (arg.as_str(), None),
            }
        } else {
            (arg.as_str(), None)
        };

        match flag {
            "--format" => {
                let (val, step) = take_value(rest, i, inline, flag)?;
                format = match val.trim().to_ascii_lowercase().as_str() {
                    "perfetto" | "chrome" => TraceFormat::Perfetto,
                    "otlp" | "otel" => TraceFormat::Otlp,
                    "html" => TraceFormat::Html,
                    other => bail!(
                        "unsupported trace format: {other} (expected perfetto, otlp, or html)"
                    ),
                };
                i += step;
            }
            "-o" | "--output" => {
                let (val, step) = take_value(rest, i, inline, flag)?;
                if val.trim().is_empty() {
                    bail!("{flag} requires a non-empty file path");
                }
                output_path = Some(PathBuf::from(val));
                i += step;
            }
            "--no-subagents" if inline.is_none() => {
                opts.include_subagents = false;
                i += 1;
            }
            "--include-tool-io" if inline.is_none() => {
                opts.include_tool_io = true;
                i += 1;
            }
            _ => {
                if arg.starts_with('-') {
                    bail!("unknown option for `mink trace export`: {arg}");
                }
                if target.is_some() {
                    bail!("unexpected extra argument for `mink trace export`: {arg}");
                }
                target = Some(arg.clone());
                i += 1;
            }
        }
    }

    let target = target.ok_or_else(|| {
        anyhow::anyhow!("missing <session_ref_or_dir> (try `mink trace export --help`)")
    })?;

    let session_dir = resolve_session_dir(&target, home, cwd).await?;
    let graph = load_trace(&session_dir, &opts)?;
    let payload = match format {
        TraceFormat::Perfetto => to_perfetto_json(&graph)?,
        TraceFormat::Otlp => to_otlp_json(&graph)?,
        TraceFormat::Html => to_html(&graph)?,
    };

    if let Some(path) = output_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, format!("{payload}\n"))?;
    } else {
        println!("{payload}");
    }

    Ok(CliExit { code: 0 })
}

pub(super) async fn resolve_session_dir(target: &str, home: &Path, cwd: &Path) -> Result<PathBuf> {
    let candidate = Path::new(target);
    if candidate.is_dir() {
        if candidate.join("session.json").is_file() {
            return Ok(candidate.to_path_buf());
        }
        bail!(
            "directory {} does not contain session.json",
            candidate.display()
        );
    }
    let resolved = SessionCatalog::new(home, cwd)
        .resolve_read_only(target)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session not found: {target}"))?;
    Ok(resolved.path)
}

fn take_value(
    args: &[String],
    i: usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<(String, usize)> {
    match inline {
        Some("") => bail!("missing value for {flag}"),
        Some(v) => Ok((v.to_string(), 1)),
        None => {
            if i + 1 >= args.len() {
                bail!("missing value for {flag}");
            }
            Ok((args[i + 1].clone(), 2))
        }
    }
}

fn print_trace_usage() {
    println!("Usage: mink trace <subcommand>");
    println!();
    println!("Subcommands:");
    println!(
        "  export <session_ref_or_dir> [--format perfetto|otlp|html] [-o <path>] [--no-subagents] [--include-tool-io]"
    );
}

fn print_trace_export_usage() {
    println!(
        "Usage: mink trace export <session_ref_or_dir> [--format perfetto|otlp|html] [-o <path>] [--no-subagents] [--include-tool-io]"
    );
    println!();
    println!("Options:");
    println!("  --format perfetto|otlp|html  Output format (default: perfetto)");
    println!("  -o, --output PATH            Write output to PATH instead of stdout");
    println!("  --no-subagents               Exclude recursive subagents/ child sessions");
    println!("  --include-tool-io            Include bounded (4 KiB) tool input/output snippets");
    println!("  -h, --help                   Show this help");
}
