//! Deterministic I/O failures scoped to one synchronous test thread.
use std::{cell::Cell, io};
#[derive(Clone, Copy)]
struct Injection {
    remaining: usize,
    sticky: bool,
    first: Option<&'static str>,
}
thread_local! {
    static CURRENT:Cell<Option<Injection>>=const{Cell::new(None)};
}

pub(super) type SavedInjection = Option<(usize, bool, Option<&'static str>)>;

pub(super) fn take_injection() -> SavedInjection {
    CURRENT.take().map(|s| (s.remaining, s.sticky, s.first))
}

pub(super) fn restore_injection(saved: SavedInjection) {
    CURRENT.set(saved.map(|(remaining, sticky, first)| Injection {
        remaining,
        sticky,
        first,
    }));
}

pub(super) fn run_with_injection<T>(
    saved: SavedInjection,
    f: impl FnOnce() -> T,
) -> (T, SavedInjection) {
    let prev = take_injection();
    restore_injection(saved);
    let out = f();
    let after = take_injection();
    restore_injection(prev);
    (out, after)
}
pub(super) fn inject<T>(
    nth: usize,
    sticky: bool,
    f: impl FnOnce() -> T,
) -> (T, Option<&'static str>) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.set(None)
        }
    }
    assert!(nth > 0 && CURRENT.get().is_none());
    let _reset = Reset;
    CURRENT.set(Some(Injection {
        remaining: nth,
        sticky,
        first: None,
    }));
    let result = f();
    (result, CURRENT.get().unwrap().first)
}

pub(super) fn step(op: &'static str) -> io::Result<()> {
    if op == "open" && EXIT_ON_INDEX.get() {
        std::process::exit(76);
    }
    let Some(mut state) = CURRENT.get() else {
        return Ok(());
    };
    state.remaining = state.remaining.saturating_sub(1);
    if state.remaining == 0 && (state.sticky || state.first.is_none()) {
        state.first.get_or_insert(op);
        CURRENT.set(Some(state));
        return Err(io::Error::other(format!("injected {op} failure")));
    }
    CURRENT.set(Some(state));
    Ok(())
}

pub(super) fn partial_write(file: &mut impl io::Write, bytes: &[u8]) -> io::Result<()> {
    if let Err(error) = step("write") {
        let cut = bytes.len() / 2;
        file.write_all(&bytes[..cut])?;
        return Err(error);
    }
    Ok(())
}

// Only armed in the subprocess test, after the body file is selected.
thread_local! {
    static EXIT_ON_INDEX:Cell<bool>=const{Cell::new(false)};
}
pub(super) fn exit_before_index() {
    EXIT_ON_INDEX.set(true);
}

/// Fail actual buffer refills, including reads in the middle of a record.
pub(super) struct HistoryFile(pub std::fs::File);
impl io::Read for HistoryFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        step("read")?;
        self.0.read(buf)
    }
}
