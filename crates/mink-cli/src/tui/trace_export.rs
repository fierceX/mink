use crate::tui::state::{TuiState, TuiUiEvent};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use std::sync::atomic::{AtomicU64, Ordering};

static TRACE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn export_session_trace_html(session_dir: &Path) -> Result<PathBuf, String> {
    if !session_dir.is_dir() {
        return Err(format!(
            "session directory not found: {}",
            session_dir.display()
        ));
    }
    let graph = mink_trace::load_trace(session_dir, &mink_trace::LoadOptions::default())
        .map_err(|error| format!("{error:#}"))?;
    let html = mink_trace::to_html(&graph).map_err(|error| format!("{error:#}"))?;

    let dest = session_dir.join("trace.html");
    let seq = TRACE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = session_dir.join(format!("trace.html.tmp.{}.{seq}", std::process::id()));
    std::fs::write(&tmp, html.as_bytes()).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("write temporary trace html: {error}")
    })?;
    if let Err(error) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("finalize trace html: {error}"));
    }
    Ok(dest)
}

fn open_in_browser(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler").arg(path);
        c
    };
    #[cfg(not(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "windows"
    )))]
    {
        let _ = path;
        return Err("browser launch unsupported on this platform".into());
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "windows"
    ))]
    {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("launch browser: {error}"))?;
        Ok(())
    }
}

fn run_export_and_maybe_open(dir: &Path, open: bool) -> Result<(PathBuf, bool), String> {
    let path = export_session_trace_html(dir)?;
    if open && cfg!(not(test)) {
        if let Err(error) = open_in_browser(&path) {
            return Err(format!(
                "Trace saved to {}, failed to open browser: {error}",
                path.display()
            ));
        }
        return Ok((path, true));
    }
    Ok((path, false))
}

pub(crate) fn run_trace_export<F>(tx: &tokio::sync::mpsc::UnboundedSender<TuiUiEvent>, export: F)
where
    F: FnOnce() -> Result<(PathBuf, bool), String>,
{
    let fallback_tx = tx.clone();
    crate::tui::run_with_unwind_fallback(
        || {
            let result = export();
            let _ = tx.send(TuiUiEvent::TraceExported(result));
        },
        || {
            let _ = fallback_tx.send(TuiUiEvent::TraceExported(Err(
                "trace export panicked".into()
            )));
        },
    );
}

impl TuiState {
    pub(crate) fn export_trace(&mut self, open: bool) {
        if self.mirrors.session_dir.as_os_str().is_empty() || !self.mirrors.session_dir.is_dir() {
            self.admission.input_notice =
                Some("Trace export unavailable: no session directory.".into());
            return;
        }
        if self.async_load.trace_export_running {
            self.admission.input_notice = Some("Trace export already running…".into());
            return;
        }

        let dir = self.mirrors.session_dir.clone();
        if let Some(tx) = self.async_load.ui_tx.clone() {
            self.async_load.trace_export_running = true;
            self.admission.input_notice = Some("Exporting trace HTML…".into());
            crate::tui::spawn_blocking_work(move || {
                run_trace_export(&tx, || run_export_and_maybe_open(&dir, open));
            });
        } else {
            let result = run_export_and_maybe_open(&dir, open);
            self.apply_ui_event(TuiUiEvent::TraceExported(result));
        }
    }
}
