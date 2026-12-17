//! In-process CPython WASI sandbox PTC runtime (`python-sandbox` feature).
//!
//! Bridges the NDJSON control protocol over WASI stdin/stdout duplex streams
//! to `PtcBindingDispatcher`, sharing the cached Wasmtime Engine/Module and
//! epoch-interruption mechanism from `tools::sandbox_python`.

use super::PtcConfig;
use super::protocol::{finalize_run_result, resolve_timeout_and_cwd, run_control_loop};
use super::runtime::{
    PtcBindingDispatcher, PtcFailureKind, PtcRunFailure, PtcRunRequest, PtcRunResult, PtcRunSpec,
    PtcRuntime,
};
use crate::config::SandboxPythonConfig;
use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::BufReader;
use wasmtime::{Linker, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::cli::{AsyncStdinStream, AsyncStdoutStream};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtxBuilder};

use super::protocol::WORKER_BOOTSTRAP_PY;
const EPOCH_INTERRUPT_GRACE: Duration = Duration::from_secs(2);

struct WasiStoreState {
    wasi: WasiP1Ctx,
    limits: StoreLimits,
}

fn build_wasi_store_limits(max_memory_mb: usize) -> StoreLimits {
    if max_memory_mb == 0 {
        StoreLimitsBuilder::new().build()
    } else {
        StoreLimitsBuilder::new()
            .memory_size(max_memory_mb.saturating_mul(1024 * 1024))
            .build()
    }
}

#[derive(Clone)]
pub struct WasiPythonPtcRuntime {
    config: PtcConfig,
    sandbox_python: SandboxPythonConfig,
}

impl WasiPythonPtcRuntime {
    pub fn new(config: PtcConfig, sandbox_python: SandboxPythonConfig) -> Self {
        Self {
            config,
            sandbox_python,
        }
    }
}

fn resolve_abs(dir: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(dir);
    if p.is_absolute() {
        p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
    } else {
        cwd.join(p).canonicalize().unwrap_or_else(|_| cwd.join(p))
    }
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl PtcRuntime for WasiPythonPtcRuntime {
    fn kind(&self) -> super::PtcBackendKind {
        super::PtcBackendKind::WasiPython
    }

    fn resolve(&self, request: PtcRunRequest) -> Result<PtcRunSpec> {
        let mut spec = resolve_timeout_and_cwd(&self.config, request)?;
        if let Ok(canonical) = spec.cwd.canonicalize() {
            spec.cwd = canonical;
        }
        Ok(spec)
    }

    async fn run(
        &self,
        spec: PtcRunSpec,
        dispatcher: Arc<dyn PtcBindingDispatcher>,
    ) -> Result<PtcRunResult> {
        let wasm_path = Path::new(&self.sandbox_python.wasm_path);
        if !wasm_path.exists() {
            return Ok(PtcRunResult {
                output: Vec::new(),
                output_truncated: false,
                error: Some(PtcRunFailure {
                    kind: PtcFailureKind::SandboxUnavailable,
                    message: format!("python.wasm not found at {}", self.sandbox_python.wasm_path),
                }),
            });
        }

        let wasm_path_owned = wasm_path.to_path_buf();
        let (engine, module) = tokio::task::spawn_blocking(move || {
            crate::tools::sandbox_python::load_compiled_wasm(&wasm_path_owned)
        })
        .await
        .map_err(|e| anyhow::anyhow!("WASI Python load task failed: {e}"))??;
        let (host_to_guest_w, guest_stdin_r) = tokio::io::duplex(64 * 1024);
        let (guest_stdout_w, host_from_guest_r) = tokio::io::duplex(64 * 1024);
        let stderr_pipe = MemoryOutputPipe::new(256 * 1024);

        let mut builder = WasiCtxBuilder::new();
        builder
            .stdin(AsyncStdinStream::new(guest_stdin_r))
            .stdout(AsyncStdoutStream::new(1024 * 1024, guest_stdout_w))
            .stderr(stderr_pipe.clone());

        let wasm_argv = [
            "python.wasm".to_string(),
            "-B".to_string(),
            "-W".to_string(),
            "ignore".to_string(),
            "-c".to_string(),
            WORKER_BOOTSTRAP_PY.to_string(),
        ];
        builder.args(&wasm_argv.iter().map(String::as_str).collect::<Vec<_>>());
        let canonical_cwd = spec.cwd.canonicalize().unwrap_or_else(|_| spec.cwd.clone());
        builder
            .env("PWD", canonical_cwd.to_string_lossy())
            .env("PYTHONUTF8", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("MINK_PTC_STDIO_CTRL", "1")
            .env("MINK_PTC_NO_THREADS", "1");

        let stdlib_dir = Path::new(&self.sandbox_python.stdlib_dir);
        if stdlib_dir.exists() {
            builder.preopened_dir(stdlib_dir, "/usr/local", DirPerms::READ, FilePerms::READ)?;
        }
        for dir in &self.sandbox_python.write_dirs {
            let abs = resolve_abs(dir, &spec.cwd);
            if abs.exists() {
                builder.preopened_dir(
                    &abs,
                    abs.to_string_lossy(),
                    DirPerms::all(),
                    FilePerms::all(),
                )?;
            }
        }
        for dir in &self.sandbox_python.read_dirs {
            let abs = resolve_abs(dir, &spec.cwd);
            if abs.exists() {
                builder.preopened_dir(
                    &abs,
                    abs.to_string_lossy(),
                    DirPerms::READ,
                    FilePerms::READ,
                )?;
            }
        }
        let cwd_is_writable = self.sandbox_python.write_dirs.iter().any(|d| {
            let abs = resolve_abs(d, &canonical_cwd);
            abs.exists() && (abs == canonical_cwd || canonical_cwd.starts_with(&abs))
        });
        if !cwd_is_writable && canonical_cwd.exists() {
            builder.preopened_dir(
                &canonical_cwd,
                canonical_cwd.to_string_lossy(),
                DirPerms::READ,
                FilePerms::READ,
            )?;
        }
        let mut pythonpath = Vec::new();
        for (index, dir) in self.sandbox_python.package_dirs.iter().enumerate() {
            let p = Path::new(dir);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                spec.cwd.join(p)
            };
            if abs.exists() {
                let guest_path = format!("/packages/{index}");
                builder.preopened_dir(&abs, &guest_path, DirPerms::READ, FilePerms::READ)?;
                pythonpath.push(guest_path);
            }
        }
        if !pythonpath.is_empty() {
            builder.env("PYTHONPATH", pythonpath.join(":"));
        }

        let wasi = builder.build_p1();
        let limits = build_wasi_store_limits(self.sandbox_python.max_memory_mb);
        let mut store = Store::new(&engine, WasiStoreState { wasi, limits });
        if self.sandbox_python.max_memory_mb > 0 {
            store.limiter(|state| &mut state.limits);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let store_stop = stop.clone();
        store.epoch_deadline_callback(move |_| {
            Ok(if store_stop.load(Ordering::Acquire) {
                wasmtime::UpdateDeadline::Interrupt
            } else {
                wasmtime::UpdateDeadline::Continue(1)
            })
        });
        store.set_epoch_deadline(1);
        let mut linker: Linker<WasiStoreState> = Linker::new(&engine);
        p1::add_to_linker_sync(&mut linker, |ctx| &mut ctx.wasi)?;

        let instance = linker.instantiate(&mut store, &module)?;
        let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;

        let (wasm_done_tx, mut wasm_done_rx) = tokio::sync::oneshot::channel();
        let wasm_thread = std::thread::spawn(move || {
            let result = start.call(&mut store, ());
            let _ = wasm_done_tx.send(result);
        });

        let mut outcome = run_control_loop(
            &self.config,
            &spec,
            &dispatcher,
            BufReader::new(host_from_guest_r),
            host_to_guest_w,
            None,
        )
        .await;

        let mut thread_exited = tokio::time::timeout(Duration::from_millis(300), &mut wasm_done_rx)
            .await
            .is_ok();
        if !thread_exited {
            stop.store(true, Ordering::Release);
            let interrupt_deadline = tokio::time::Instant::now() + EPOCH_INTERRUPT_GRACE;
            loop {
                engine.increment_epoch();
                if tokio::time::timeout(Duration::from_millis(20), &mut wasm_done_rx)
                    .await
                    .is_ok()
                {
                    thread_exited = true;
                    break;
                }
                if tokio::time::Instant::now() >= interrupt_deadline {
                    break;
                }
            }
        }
        if thread_exited {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = wasm_thread.join();
            })
            .await;
        } else {
            let msg = "WASI PTC guest failed to unwind within epoch interrupt grace period";
            if outcome.ledger.push_text(msg) {
                outcome.output_truncated = true;
            }
        }

        let stderr = String::from_utf8_lossy(&stderr_pipe.contents()).to_string();
        if !stderr.trim().is_empty() && outcome.ledger.push_text(&stderr) {
            outcome.output_truncated = true;
        }

        Ok(finalize_run_result(
            outcome,
            "WASI PTC guest exited without reporting completion".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::{CancellationToken, InterruptSignal};
    use crate::ptc::runtime::{PtcBindingError, PtcBindingSuccess, PtcOutputItem};

    struct SmokeDispatcher;

    #[async_trait]
    impl PtcBindingDispatcher for SmokeDispatcher {
        async fn invoke(
            &self,
            tool_name: &str,
            args: serde_json::Value,
        ) -> std::result::Result<PtcBindingSuccess, PtcBindingError> {
            Ok(PtcBindingSuccess {
                value: serde_json::json!({ "tool": tool_name, "echo": args }),
                inspection_text: None,
                image: None,
            })
        }
    }

    #[tokio::test]
    async fn missing_wasm_returns_sandbox_unavailable() {
        let rt = WasiPythonPtcRuntime::new(
            PtcConfig::default(),
            SandboxPythonConfig {
                wasm_path: "/nonexistent/python.wasm".into(),
                ..Default::default()
            },
        );
        let spec = rt
            .resolve(PtcRunRequest {
                code: "inspect('hi')".into(),
                cwd: std::env::current_dir().unwrap(),
                tool_names: vec!["Echo".into()],
                timeout_secs: Some(5),
                cancel: CancellationToken::new(),
                interrupt: InterruptSignal::new(),
                sandbox: None,
            })
            .unwrap();
        let res = rt.run(spec, Arc::new(SmokeDispatcher)).await.unwrap();
        assert_eq!(
            res.error.as_ref().map(|e| e.kind),
            Some(PtcFailureKind::SandboxUnavailable),
            "{:?}",
            res.error
        );
    }

    #[cfg_attr(not(feature = "slow-tests"), ignore)]
    #[tokio::test]
    async fn wasi_ptc_e2e_smoke_runs_sleep_tool_call_and_gather() {
        let wasm_path = std::env::var("MINK_SANDBOX_PYTHON_WASM")
            .unwrap_or_else(|_| "cpython-wasi/python.wasm".to_string());
        if !Path::new(&wasm_path).exists() {
            eprintln!("skip: python.wasm not found at {wasm_path}");
            return;
        }
        let stdlib_dir = std::env::var("MINK_SANDBOX_PYTHON_STDLIB")
            .unwrap_or_else(|_| "cpython-wasi".to_string());
        let rt = WasiPythonPtcRuntime::new(
            PtcConfig::default(),
            SandboxPythonConfig {
                wasm_path,
                stdlib_dir,
                ..Default::default()
            },
        );
        let spec = rt
            .resolve(PtcRunRequest {
                code: r#"
import asyncio
await asyncio.sleep(0.01)
a, b = await gather(tools.Echo(k=1), tools.Echo(k=2))
inspect(f"wasi:{a['echo']['k']}:{b['echo']['k']}")
"#
                .to_string(),
                cwd: std::env::current_dir().unwrap(),
                tool_names: vec!["Echo".into()],
                timeout_secs: Some(30),
                cancel: CancellationToken::new(),
                interrupt: InterruptSignal::new(),
                sandbox: None,
            })
            .unwrap();
        let res = rt.run(spec, Arc::new(SmokeDispatcher)).await.unwrap();
        assert!(res.error.is_none(), "{:?} {:?}", res.error, res.output);
        let text: String = res
            .output
            .iter()
            .filter_map(|item| match item {
                PtcOutputItem::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains("wasi:1:2"), "{text}");
    }
}
