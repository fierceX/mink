// Shared JSONL file helpers used by conversation, artifact and usage stores.
//
// All three stores append independent JSON values and must tolerate a torn
// final record (process crash between write and newline). The policy is
// identical everywhere: a complete valid unterminated tail record is kept
// and gets a newline, while an invalid partial tail is truncated.
// Lossy readers skip invalid lines instead of failing whole-file reads.
// Readers stream line by line: the total file size is unbounded, while a
// single oversized line is skipped to keep malformed records from exhausting
// memory.

use anyhow::Result;
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

const SCAN_CHUNK_BYTES: u64 = 8 * 1024;

pub(crate) fn repair_unterminated_tail(path: &Path) -> Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    let mut scan_end = len;
    let mut tail_start = 0;
    while scan_end > 0 {
        let scan_start = scan_end.saturating_sub(SCAN_CHUNK_BYTES);
        let chunk_len = usize::try_from(scan_end - scan_start)?;
        let mut chunk = vec![0u8; chunk_len];
        file.seek(SeekFrom::Start(scan_start))?;
        file.read_exact(&mut chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            tail_start = scan_start + index as u64 + 1;
            break;
        }
        scan_end = scan_start;
    }
    let tail_len = usize::try_from(len - tail_start)?;
    let mut tail = vec![0u8; tail_len];
    file.seek(SeekFrom::Start(tail_start))?;
    file.read_exact(&mut tail)?;
    if serde_json::from_slice::<Value>(&tail).is_ok() {
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
        file.flush()?;
    } else {
        file.set_len(tail_start)?;
    }
    Ok(())
}

pub(crate) enum AppendLineError {
    BeforeWrite(anyhow::Error),
    AfterWriteSyncFailed(anyhow::Error),
}

impl AppendLineError {
    pub(crate) fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::BeforeWrite(err) | Self::AfterWriteSyncFailed(err) => err,
        }
    }
}

pub(crate) fn append_line_checked(
    path: &Path,
    line: &[u8],
    sync: bool,
    tail_repaired: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    append_line_checked_status(path, line, sync, tail_repaired)
        .map_err(AppendLineError::into_anyhow)
}

pub(crate) fn append_line_checked_status(
    path: &Path,
    line: &[u8],
    sync: bool,
    tail_repaired: &std::sync::atomic::AtomicBool,
) -> std::result::Result<(), AppendLineError> {
    use std::sync::atomic::Ordering;

    if !tail_repaired.load(Ordering::Acquire) {
        repair_unterminated_tail(path).map_err(AppendLineError::BeforeWrite)?;
        tail_repaired.store(true, Ordering::Release);
    }
    if let Err(error) = write_line_raw_status(path, line, sync) {
        tail_repaired.store(false, Ordering::Release);
        return Err(error);
    }
    Ok(())
}

fn write_line_raw_status(
    path: &Path,
    line: &[u8],
    sync: bool,
) -> std::result::Result<(), AppendLineError> {
    #[cfg(test)]
    super::faults::step("open").map_err(|e| AppendLineError::BeforeWrite(e.into()))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| AppendLineError::BeforeWrite(e.into()))?;
    let original = file
        .metadata()
        .map_err(|e| AppendLineError::BeforeWrite(e.into()))?
        .len();
    fn append_bytes(file: &mut std::fs::File, line: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        {
            super::faults::partial_write(file, line)?;
            if let Err(error) = super::faults::step("write_tail") {
                file.write_all(&line[..line.len().saturating_sub(1)])?;
                return Err(error);
            }
        }
        file.write_all(line)
    }
    if let Err(error) = append_bytes(&mut file, line) {
        if let Err(rollback) = rollback_append(&file, original) {
            return Err(AppendLineError::AfterWriteSyncFailed(anyhow::anyhow!(
                "append failed: {error}; rollback failed: {rollback}"
            )));
        }
        return Err(AppendLineError::BeforeWrite(error.into()));
    }
    #[cfg(test)]
    super::faults::step("flush").map_err(|e| AppendLineError::AfterWriteSyncFailed(e.into()))?;
    file.flush()
        .map_err(|e| AppendLineError::AfterWriteSyncFailed(e.into()))?;
    if sync {
        #[cfg(test)]
        super::faults::step("sync_file")
            .map_err(|e| AppendLineError::AfterWriteSyncFailed(e.into()))?;
        file.sync_all()
            .map_err(|e| AppendLineError::AfterWriteSyncFailed(e.into()))?;
    }
    Ok(())
}

fn rollback_append(file: &std::fs::File, original: u64) -> std::io::Result<()> {
    // Windows append handles lack FILE_WRITE_DATA. Reopen the same object
    // only on failure so a rename cannot redirect the truncation.
    #[cfg(windows)]
    let file = {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
        };

        // SAFETY: file stays open for the call. ReOpenFile returns a new,
        // independently owned handle on success.
        let handle = unsafe {
            ReOpenFile(
                file.as_raw_handle(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: transfer the sole ownership of the new file handle.
        unsafe { std::fs::File::from_raw_handle(handle) }
    };
    file.set_len(original)?;
    file.sync_all()
}

pub(crate) const MAX_SESSION_JSON_BYTES: u64 = 4 * 1024 * 1024;

/// Per-line cap for streaming JSONL readers.
///
/// Sessions are append-only and may legitimately outgrow any whole-file
/// limit, so readers stream instead of rejecting a large file. A single
/// oversized line is skipped rather than buffered, which keeps a malformed
/// record from exhausting memory without truncating the rest of the log.
pub(crate) const MAX_SESSION_JSONL_LINE_BYTES: usize = 16 * 1024 * 1024;

/// One line read by [`read_line_capped`].
pub(crate) struct CappedLine {
    /// Total bytes consumed from the underlying reader, including a skipped
    /// oversized line.
    pub(crate) bytes: u64,
    /// Whether the line ended with `\n`. A partial trailing line is reported
    /// so callers can leave it for the next append.
    pub(crate) terminated: bool,
    /// The line exceeded the per-line cap and its bytes were discarded.
    pub(crate) oversized: bool,
}

/// Read one line with a hard per-line byte cap.
///
/// Bytes past `max_bytes` are consumed but not buffered, so an oversized line
/// costs I/O rather than memory. `out` holds the line including its trailing
/// newline when the line fits; it is cleared for an oversized line.
pub(crate) fn read_line_capped<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<CappedLine>> {
    out.clear();
    let mut consumed = 0u64;
    let mut oversized = false;
    let mut saw_bytes = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buf.is_empty() {
            break;
        }
        saw_bytes = true;
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buf.len(), |index| index + 1);
        if !oversized {
            if out.len().saturating_add(take) <= max_bytes {
                out.extend_from_slice(&buf[..take]);
            } else {
                oversized = true;
                out.clear();
            }
        }
        consumed = consumed.saturating_add(take as u64);
        reader.consume(take);
        if newline.is_some() {
            return Ok(Some(CappedLine {
                bytes: consumed,
                terminated: true,
                oversized,
            }));
        }
    }
    if !saw_bytes {
        return Ok(None);
    }
    Ok(Some(CappedLine {
        bytes: consumed,
        terminated: false,
        oversized,
    }))
}

/// Streaming reader for an append-only JSONL file.
pub(crate) struct JsonlLines {
    reader: BufReader<std::fs::File>,
    line: Vec<u8>,
    line_number: usize,
    max_line_bytes: usize,
}

/// One physical line produced by [`JsonlLines`].
pub(crate) struct JsonlLine<'a> {
    /// 1-based physical line number.
    pub(crate) number: usize,
    pub(crate) bytes: &'a [u8],
    /// Whether the line ended with `\n`.
    pub(crate) terminated: bool,
    /// The line exceeded the per-line cap; `bytes` is empty.
    pub(crate) oversized: bool,
}

impl JsonlLine<'_> {
    pub(crate) fn text(&self) -> std::result::Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(self.bytes)
    }
}

impl JsonlLines {
    pub(crate) fn open(path: &Path) -> std::io::Result<Self> {
        Self::with_max_line_bytes(path, MAX_SESSION_JSONL_LINE_BYTES)
    }

    fn with_max_line_bytes(path: &Path, max_line_bytes: usize) -> std::io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(open_regular_file_readonly(path)?),
            line: Vec::new(),
            line_number: 0,
            max_line_bytes,
        })
    }

    /// Return the next physical line, including oversized lines.
    ///
    /// Oversized lines carry `oversized = true` with empty `bytes`; callers
    /// skip them while still counting the physical line. A partial trailing
    /// line is returned once with `terminated = false`; the next call reports
    /// end of file.
    pub(crate) fn next_line(&mut self) -> std::io::Result<Option<JsonlLine<'_>>> {
        let Some(read) = read_line_capped(&mut self.reader, &mut self.line, self.max_line_bytes)?
        else {
            return Ok(None);
        };
        self.line_number += 1;
        let number = self.line_number;
        Ok(Some(JsonlLine {
            number,
            bytes: self.line.as_slice(),
            terminated: read.terminated,
            oversized: read.oversized,
        }))
    }
}

pub(crate) fn open_regular_file_readonly(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let sym = std::fs::symlink_metadata(path)?;
        if sym.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing symlink {}", path.display()),
            ));
        }
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(file)
    }
}

pub(crate) fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Result<String> {
    use std::io::Read as _;

    let file = open_regular_file_readonly(path)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        anyhow::bail!("{} exceeds {} byte limit", path.display(), max_bytes);
    }
    let mut bytes = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        anyhow::bail!("{} exceeds {} byte limit", path.display(), max_bytes);
    }
    String::from_utf8(bytes)
        .map_err(|err| anyhow::anyhow!("{} is not valid UTF-8: {err}", path.display()))
}

/// Formal history cannot silently skip oversized or damaged interior rows.
/// Sequence positions include empty physical lines. Readers tolerate a torn
/// final record while a live writer may still be appending it.
pub(crate) fn scan_history(
    path: &Path,
    mut row: impl FnMut(usize, Value) -> Result<()>,
) -> Result<usize> {
    use anyhow::Context;
    let file = open_regular_file_readonly(path)
        .with_context(|| format!("open history {}", path.display()))?;
    #[cfg(test)]
    let file = super::faults::HistoryFile(file);
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut seq = 0;
    loop {
        buf.clear();
        let read = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("read history {} at line {}", path.display(), seq + 1))?;
        if read == 0 {
            break;
        }
        let terminated = buf.last() == Some(&b'\n');
        if buf.iter().all(u8::is_ascii_whitespace) {
            if !terminated {
                break;
            }
            seq += 1;
            continue;
        }
        match serde_json::from_slice::<Value>(&buf) {
            Ok(msg) if msg.is_object() => {
                seq += 1;
                row(seq, msg)?;
            }
            Ok(_) => anyhow::bail!(
                "invalid JSONL in {} at line {}: expected object",
                path.display(),
                seq + 1
            ),
            Err(_) if !terminated => break,
            Err(e) => anyhow::bail!(
                "invalid JSONL in {} at line {}: {e}",
                path.display(),
                seq + 1
            ),
        }
    }
    Ok(seq)
}

pub(crate) fn parse_lossy_lines<F>(path: &Path, data: &str, warn: &mut F) -> Vec<Value>
where
    F: FnMut(String),
{
    let mut values = Vec::new();
    for (idx, line) in data.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(value) => values.push(value),
            Err(error) => warn(format!(
                "invalid JSONL in {} at line {} skipped by lossy read: {}",
                path.display(),
                idx + 1,
                error
            )),
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mink-jsonl-{name}-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn streaming_reader_skips_oversized_lines_and_keeps_later_records() {
        let path = temp_path("oversized");
        let mut data = Vec::new();
        data.extend(std::iter::repeat_n(b'x', 64));
        data.push(b'\n');
        data.extend_from_slice(b"{\"ok\":true}\n");
        data.extend_from_slice(b"{\"tail\":");
        std::fs::write(&path, data).unwrap();

        let mut lines = JsonlLines::with_max_line_bytes(&path, 16).unwrap();
        let oversized = lines.next_line().unwrap().unwrap();
        assert_eq!(oversized.number, 1);
        assert!(oversized.terminated);
        assert!(oversized.oversized);
        assert!(oversized.bytes.is_empty());

        let first = lines.next_line().unwrap().unwrap();
        assert_eq!(first.number, 2);
        assert!(first.terminated);
        assert!(!first.oversized);
        assert_eq!(first.text().unwrap().trim(), "{\"ok\":true}");

        let tail = lines.next_line().unwrap().unwrap();
        assert_eq!(tail.number, 3);
        assert!(!tail.terminated);
        assert_eq!(tail.text().unwrap(), "{\"tail\":");
        assert!(lines.next_line().unwrap().is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn every_byte_cut_preserves_complete_history_and_recovers_once() {
        let path = temp_path("cuts");
        let base = b"{\"role\":\"user\",\"content\":\"ok\"}\n";
        let message = "{\"role\":\"user\",\"content\":\"中🦀é\"}\n".as_bytes();
        for cut in 0..=message.len() {
            let data = [base.as_slice(), &message[..cut]].concat();
            std::fs::write(&path, data).unwrap();
            for _ in 0..2 {
                repair_unterminated_tail(&path).unwrap();
                let expected = if cut >= message.len() - 1 {
                    [base.as_slice(), message].concat()
                } else {
                    base.to_vec()
                };
                assert_eq!(std::fs::read(&path).unwrap(), expected, "cut={cut}");
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn read_faults_abort_history_without_accepting_short_input() {
        use crate::session::faults;
        let path = temp_path("read-faults");
        let bytes = format!(
            "{{\"id\":1}}\n{{\"id\":2,\"body\":\"{}\"}}\n{{\"id\":3}}\n",
            "中".repeat(32_768)
        );
        std::fs::write(&path, &bytes).unwrap();
        for sticky in [false, true] {
            let mut interrupted_second = false;
            let mut finished = false;
            for nth in 1..=64 {
                let mut seen = vec![];
                let (result, hit) = faults::inject(nth, sticky, || {
                    scan_history(&path, |seq, row| {
                        assert_eq!(row["id"], seq);
                        seen.push(seq);
                        Ok(())
                    })
                });
                let Some(_) = hit else {
                    assert_eq!(result.unwrap(), 3);
                    assert_eq!(seen, [1, 2, 3]);
                    finished = true;
                    break;
                };
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains(&path.display().to_string()), "{error}");
                assert!(
                    error.contains(&format!("line {}", seen.len() + 1)),
                    "{error}"
                );
                interrupted_second |= seen == [1];
                assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes());
            }
            assert!(interrupted_second && finished);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn append_faults_repair_partial_write_before_next_record() {
        use crate::session::faults;
        use std::sync::atomic::AtomicBool;
        let path = temp_path("append");
        for sticky in [false, true] {
            let mut observed = Vec::new();
            for nth in 1..=16 {
                std::fs::write(&path, b"{\"id\":0}\n").unwrap();
                let flag = AtomicBool::new(false);
                let (result, hit) = faults::inject(nth, sticky, || {
                    append_line_checked_status(&path, b"{\"id\":1}\n", true, &flag)
                });
                let Some(op) = hit else {
                    assert!(result.is_ok());
                    break;
                };
                observed.push(op);
                if matches!(op, "flush" | "sync_file") {
                    assert!(matches!(
                        result,
                        Err(AppendLineError::AfterWriteSyncFailed(_))
                    ));
                } else {
                    assert!(matches!(result, Err(AppendLineError::BeforeWrite(_))));
                    assert_eq!(std::fs::read(&path).unwrap(), b"{\"id\":0}\n");
                }
                append_line_checked(&path, b"{\"id\":2}\n", true, &flag).unwrap();
                let mut ids = Vec::new();
                scan_history(&path, |_, v| {
                    ids.push(v["id"].as_u64().unwrap());
                    Ok(())
                })
                .unwrap();
                assert_eq!(
                    ids,
                    if matches!(op, "flush" | "sync_file") {
                        vec![0, 1, 2]
                    } else {
                        vec![0, 2]
                    }
                );
            }
            assert_eq!(
                observed,
                ["open", "write", "write_tail", "flush", "sync_file"]
            );
        }
        std::fs::remove_file(path).unwrap();
    }
}
