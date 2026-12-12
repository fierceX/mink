use super::help::{pad_display, truncate_display};
use super::*;

pub(super) async fn read_session_alias(session: &crate::runtime::SessionInfo) -> Option<String> {
    let metadata_path = session.events_path.with_file_name("session.json");
    let text = tokio::fs::read_to_string(&metadata_path).await.ok()?;
    let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    value.get("alias")?.as_str().map(|s| s.to_string())
}

pub(super) fn list_skills() {
    crate::local::print_skills();
}

pub(super) async fn list_sessions(home: &Path, cwd: &Path) -> Result<()> {
    let mut rows = crate::session::metadata::list_project_sessions(home, cwd).await?;
    if rows.is_empty() {
        println!("No sessions found.");
        return Ok(());
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.modified));
    println!(
        "{} {} {} ID",
        pad_display("ALIAS", 20),
        pad_display("TITLE", 32),
        pad_display("UPDATED", 16),
    );
    let alias_width = 20;
    let title_width = 32;
    let updated_width = 16;
    for row in rows {
        let alias = row.alias.as_deref().unwrap_or("-");
        let title = resolve_session_title(&row.path, &row).await;
        let alias = truncate_display(alias, alias_width);
        let title = truncate_display(&title, title_width);
        let dt: time::OffsetDateTime = row.modified.into();
        let formatted = {
            use time::macros::format_description;
            static FMT: &[time::format_description::FormatItem<'_>] =
                format_description!("[year]-[month]-[day] [hour]:[minute]");
            dt.format(FMT)
                .unwrap_or_else(|_| format!("{:?}", row.modified))
        };
        println!(
            "{} {} {} {}",
            pad_display(&alias, alias_width),
            pad_display(&title, title_width),
            pad_display(&formatted, updated_width),
            row.id,
        );
    }
    Ok(())
}

/// Return the session title, lazily deriving it from the first user
/// conversation turn when session.json has no title (strictly read-only).
async fn resolve_session_title(
    session_dir: &Path,
    meta: &crate::session::metadata::SessionRecord,
) -> String {
    if let Some(title) = meta.title.as_deref().filter(|t| !t.is_empty()) {
        return title.to_string();
    }
    if let Some(summary) = meta.summary.as_deref().filter(|s| !s.is_empty()) {
        return summary.to_string();
    }
    crate::runtime::session::SessionReader::new(session_dir)
        .derive_title()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "-".to_string())
}

pub(super) fn is_check(args: &[String]) -> bool {
    matches!(args,[first,second,..] if first=="session" && second=="check")
}

pub(super) async fn check(args: &[String], home: &Path, cwd: &Path) -> Result<CliExit> {
    const USAGE: &str = "Usage: mink session check <session_ref_or_dir> [--json]";
    let mut json = false;
    let mut target = None;
    for arg in &args[2..] {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(CliExit { code: 0 });
            }
            "--json" if !json => json = true,
            s if !s.starts_with('-') && target.is_none() => target = Some(s),
            _ => anyhow::bail!("{USAGE}"),
        }
    }
    let dir =
        super::trace::resolve_session_dir(target.ok_or_else(|| anyhow::anyhow!(USAGE))?, home, cwd)
            .await?;
    let report = tokio::task::spawn_blocking(move || {
        crate::runtime::SessionReader::new(dir).integrity_check()
    })
    .await??;
    if json {
        println!("{}", serde_json::to_string(&report)?)
    } else {
        println!(
            "{:?} ({} sessions, {} messages, {} lines)",
            report.status, report.sessions, report.messages, report.physical_lines
        );
        for f in &report.findings {
            let location = f.line.map(|n| format!(":{n}")).unwrap_or_default();
            println!("{:?} {:?}{location} {}", f.status, f.file, f.code);
        }
        if report.omitted > 0 {
            println!("{} additional findings omitted", report.omitted)
        }
    }
    Ok(CliExit {
        code: if report.status == crate::runtime::IntegrityStatus::Ok {
            0
        } else {
            2
        },
    })
}
