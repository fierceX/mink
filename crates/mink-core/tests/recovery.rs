use mink::runtime::{AgentOptions, AgentRuntime, SessionPolicy};
struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new(s: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "mink-recovery-{}-{s}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn opts(&self, s: &str) -> AgentOptions {
        AgentOptions::new(self.0.join(s), &self.0)
            .with_session(SessionPolicy::UseOrCreate(s.into()))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
use mink::runtime::llm::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[path = "recovery/request.rs"]
mod request;

#[path = "recovery/session.rs"]
mod session;
