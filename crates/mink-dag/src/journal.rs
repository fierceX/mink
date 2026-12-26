use super::*;
use std::io::{Read, Seek, SeekFrom, Write};
#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    run: String,
    seq: u64,
    offset: u64,
    tail: String,
    prefix: String,
    last: Map<String, Outcome>,
    keys: Map<String, String>,
    files: Map<String, Map<PathBuf, String>>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    seq: u64,
    run: String,
    id: String,
    key: String,
    value: Outcome,
    files: Map<PathBuf, String>,
    previous: String,
}
pub(super) struct Journal {
    _lock: fs::File,
    durable: u64,
    checkpoint_seq: u64,
    checksum: Sha256,
    file: fs::File,
    root: PathBuf,
    seq: u64,
    tail: String,
    run: String,
    pub last: Map<String, Outcome>,
    pub keys: Map<String, String>,
    files: Map<String, Map<PathBuf, String>>,
}
impl Journal {
    /// Take the exclusive run lease.
    ///
    /// `flock` belongs to the open file description, so a child forked by any
    /// thread of the host process inherits it until that child reaches `exec`.
    /// A run started right after the previous holder dropped its lease can
    /// therefore observe it briefly. Retry that bounded window instead of
    /// failing a legitimate sequential run; a genuinely concurrent run still
    /// fails closed.
    fn acquire(lease: &Path) -> Result<fs::File> {
        let lock = fs::File::create(lease)?;
        for _ in 0..50 {
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
                result => {
                    result.with_context(|| format!("lease {}", lease.display()))?;
                    return Ok(lock);
                }
            }
        }
        bail!("lease {} is held by another run", lease.display())
    }
    pub fn open(root: &Path, id: &str) -> Result<Self> {
        ensure!(!id.is_empty(), "empty run");
        fs::create_dir_all(root.join("artifacts"))?;
        let lock = Self::acquire(&root.join("lease"))?;
        let path = root.join("journal.jsonl");
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let mut j = Self {
            _lock: lock,
            durable: 0,
            checkpoint_seq: 0,
            checksum: Sha256::new(),
            file,
            root: root.into(),
            seq: 0,
            tail: hash("mink-dag/v1"),
            run: id.into(),
            last: Map::new(),
            keys: Map::new(),
            files: Map::new(),
        };
        let mut reader = fs::File::open(path)?;
        let mut offset = 0;
        let cp = root.join("checkpoint.json");
        if cp.exists() {
            let (state, digest): (Checkpoint, String) = serde_json::from_slice(&fs::read(cp)?)?;
            ensure!(
                state.version == 1
                    && state.run == id
                    && hash(serde_json::to_vec(&state)?) == digest,
                "checkpoint integrity"
            );
            offset = state.offset;
            ensure!(offset <= reader.metadata()?.len(), "journal truncated");
            // Verify committed bytes without decoding individual historical records.
            let mut buf = vec![0; 65536];
            let mut prefix = (&mut reader).take(offset);
            loop {
                let n = prefix.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                j.checksum.update(&buf[..n]);
            }
            ensure!(
                hash(j.checksum.clone().finalize()) == state.prefix,
                "journal prefix mismatch"
            );
            j.seq = state.seq;
            j.checkpoint_seq = j.seq;
            j.durable = j.seq;
            j.tail = state.tail;
            j.last = state.last;
            j.keys = state.keys;
            j.files = state.files;
        }
        reader.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        for line in bytes.split_inclusive(|b| *b == 10) {
            if !line.ends_with(b"\n") {
                j.file.set_len(offset)?;
                break;
            }
            let (r, digest): (Record, String) = serde_json::from_slice(line)?;
            ensure!(
                r.seq == j.seq + 1
                    && r.run == id
                    && r.previous == j.tail
                    && hash(serde_json::to_vec(&r)?) == digest,
                "journal integrity"
            );
            j.checksum.update(line);
            j.apply(r, digest);
            offset += line.len() as u64;
        }
        j.flush()?;
        Ok(j)
    }
    fn apply(&mut self, r: Record, digest: String) {
        self.seq = r.seq;
        self.tail = digest;
        self.keys.insert(r.id.clone(), r.key);
        self.files.insert(r.id.clone(), r.files);
        self.last.insert(r.id, r.value);
    }
    pub fn intact(&self, id: &str) -> bool {
        self.files[id].iter().all(|(p, d)| {
            d.len() == 64
                && d.bytes().all(|b| b.is_ascii_hexdigit())
                && p == &Path::new("artifacts").join(d)
                && fs::read(self.root.join(p)).is_ok_and(|b| hash(b) == *d)
        })
    }
    pub fn append(
        &mut self,
        id: &str,
        key: &str,
        value: Outcome,
        files: Map<PathBuf, String>,
    ) -> Result<u64> {
        let r = Record {
            seq: self.seq + 1,
            run: self.run.clone(),
            id: id.into(),
            key: key.into(),
            value,
            files,
            previous: self.tail.clone(),
        };
        let digest = hash(serde_json::to_vec(&r)?);
        let mut bytes = serde_json::to_vec(&(&r, &digest))?;
        bytes.push(10);
        self.file.write_all(&bytes)?;
        self.checksum.update(&bytes);
        self.apply(r, digest);
        Ok(self.seq)
    }
    pub fn flush(&mut self) -> Result<()> {
        if self.seq > self.durable {
            self.file.sync_data()?;
            self.durable = self.seq;
        }
        Ok(())
    }
    // A previous waiter may already have flushed this start. Later ordinary
    // completions need not force another sync before this attempt executes.
    pub fn before_execute(&mut self, start: u64) -> Result<()> {
        ensure!(start <= self.seq, "unrecorded start");
        if self.durable < start {
            self.barrier()?;
        }
        Ok(())
    }
    pub fn barrier(&mut self) -> Result<()> {
        self.flush()?;
        if self.seq - self.checkpoint_seq >= 2048 {
            self.checkpoint()?;
        }
        Ok(())
    }
    pub fn checkpoint(&mut self) -> Result<()> {
        self.flush()?;
        if self.seq == self.checkpoint_seq && self.root.join("checkpoint.json").is_file() {
            return Ok(());
        }
        let tmp = self.root.join("checkpoint.tmp");
        let state = Checkpoint {
            version: 1,
            run: self.run.clone(),
            seq: self.seq,
            offset: self.file.metadata()?.len(),
            tail: self.tail.clone(),
            prefix: hash(self.checksum.clone().finalize()),
            last: self.last.clone(),
            keys: self.keys.clone(),
            files: self.files.clone(),
        };
        let digest = hash(serde_json::to_vec(&state)?);
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec(&(state, digest))?)?;
        f.sync_all()?;
        fs::rename(tmp, self.root.join("checkpoint.json"))?;
        #[cfg(unix)]
        sync_root_dir(&self.root)?;
        self.checkpoint_seq = self.seq;
        Ok(())
    }
}

#[cfg(unix)]
fn tolerate_unsupported_dir_sync(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        other => other.map_err(anyhow::Error::from),
    }
}

#[cfg(unix)]
fn sync_root_dir(root: &Path) -> Result<()> {
    let dir = fs::File::open(root)?;
    tolerate_unsupported_dir_sync(dir.sync_all())
}

#[cfg(unix)]
#[test]
fn unsupported_dir_sync_is_tolerated() {
    for kind in [
        std::io::ErrorKind::InvalidInput,
        std::io::ErrorKind::Unsupported,
    ] {
        assert!(
            tolerate_unsupported_dir_sync(Err(std::io::Error::new(kind, "unsupported"))).is_ok()
        );
    }
    assert!(tolerate_unsupported_dir_sync(Err(std::io::Error::other("real io failure"))).is_err());
}

#[test]
fn transient_lease_holder_is_retried() -> Result<()> {
    let d = tempfile::tempdir()?;
    let root = d.path();
    fs::create_dir_all(root.join("artifacts"))?;
    let holder = fs::File::create(root.join("lease"))?;
    fs2::FileExt::try_lock_exclusive(&holder)?;
    // Stands in for a forked child that still owns the inherited description.
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(holder);
    });
    let journal = Journal::open(root, "retry")?;
    release.join().unwrap();
    assert!(journal.last.is_empty());
    Ok(())
}

#[test]
fn held_lease_fails_closed() -> Result<()> {
    let d = tempfile::tempdir()?;
    let root = d.path();
    fs::create_dir_all(root.join("artifacts"))?;
    let holder = fs::File::create(root.join("lease"))?;
    fs2::FileExt::try_lock_exclusive(&holder)?;
    assert!(Journal::open(root, "held").is_err());
    Ok(())
}

#[test]
fn durable_batch_covers_later_waiters() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "batch")?;
    let first = j.append("a", "a", outcome(Status::Running), Map::new())?;
    let second = j.append("b", "b", outcome(Status::Running), Map::new())?;
    j.before_execute(first)?;
    assert_eq!(j.durable, second);
    j.append("a", "a", outcome(Status::Succeeded), Map::new())?;
    j.before_execute(second)?;
    assert_eq!(j.durable, second);
    j.checkpoint()?;
    assert_eq!(j.durable, j.seq);
    drop(j);
    let j = Journal::open(d.path(), "batch")?;
    assert_eq!(j.last["a"].status, Status::Succeeded);
    assert_eq!(j.last["b"].status, Status::Running);
    Ok(())
}
