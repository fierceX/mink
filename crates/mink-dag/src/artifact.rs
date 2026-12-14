use super::*;
fn relative(path: &Path) -> Result<()> {
    ensure!(
        path.components().next().is_some()
            && path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "expected relative artifact path"
    );
    Ok(())
}
fn store(root: &Path, p: &Path, files: &mut Map<PathBuf, String>) -> Result<String> {
    ensure!(p.symlink_metadata()?.is_file(), "regular file required");
    let bytes = fs::read(p)?;
    let digest = hash(&bytes);
    let dest = root.join("artifacts").join(&digest);
    if !fs::read(&dest).is_ok_and(|b| hash(b) == digest) {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new_in(root.join("artifacts"))?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&dest)?;
    }
    files.insert(dest.strip_prefix(root)?.into(), digest.clone());
    Ok(digest)
}
fn walk(
    root: &Path,
    base: &Path,
    p: &Path,
    files: &mut Map<PathBuf, String>,
    manifest: &mut Values,
) -> Result<()> {
    for entry in fs::read_dir(p)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(root, base, &path, files, manifest)?
        } else {
            let name = path.strip_prefix(base)?.to_str().context("non UTF8 path")?;
            manifest.insert(name.into(), json!(store(root, &path, files)?));
        }
    }
    Ok(())
}
pub(super) fn publish(
    root: &Path,
    dir: &Path,
    name: &str,
    kind: &str,
    files: &mut Map<PathBuf, String>,
) -> Result<V> {
    let path = Path::new(name);
    relative(path)?;
    let mut p = dir.to_owned();
    for part in path.components() {
        p.push(part);
        ensure!(!p.symlink_metadata()?.is_symlink(), "symlink output")
    }
    ensure!(
        p.canonicalize()?.starts_with(dir.canonicalize()?),
        "outside workspace"
    );
    if kind == "file" {
        return Ok(json!(store(root, &p, files)?));
    }
    let mut manifest = Values::new();
    walk(root, &p, &p, files, &mut manifest)?;
    Ok(json!(manifest))
}
fn copy(root: &Path, to: &Path, digest: &V) -> Result<()> {
    let d = digest.as_str().context("expected artifact digest")?;
    ensure!(
        d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()),
        "bad digest"
    );
    let bytes = fs::read(root.join("artifacts").join(d))?;
    ensure!(hash(&bytes) == d, "input digest mismatch");
    fs::create_dir_all(to.parent().unwrap())?;
    fs::write(to, bytes)?;
    let mut perms = to.metadata()?.permissions();
    perms.set_readonly(true);
    fs::set_permissions(to, perms)?;
    Ok(())
}
pub(super) fn materialize(root: &Path, dir: &Path, n: &Node, args: &Values) -> Result<Values> {
    let mut inputs = args.clone();
    for name in &n.mounts {
        let dest = dir.join("inputs").join(name);
        let value = &args[name];
        if value.is_null() && n.inputs[name].ends_with('?') {
            continue;
        }
        if let Some(entries) = value.as_object() {
            fs::create_dir_all(&dest)?;
            for (name, digest) in entries {
                relative(Path::new(name))?;
                copy(root, &dest.join(name), digest)?;
            }
        } else {
            copy(root, &dest, value)?;
        }
        inputs.insert(name.clone(), json!(dest.canonicalize()?));
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_escape_and_modified_input() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let dir = root.join("work");
        fs::create_dir(&dir)?;
        fs::create_dir(root.join("artifacts"))?;
        fs::write(root.join("outside"), "private")?;
        let mut files = Map::new();
        assert!(publish(root, &dir, "../outside", "file", &mut files).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside"), dir.join("link"))?;
            assert!(publish(root, &dir, "link", "file", &mut files).is_err());
        }
        fs::write(dir.join("ok"), "data")?;
        let digest = publish(root, &dir, "ok", "file", &mut files)?;
        fs::write(root.join(files.keys().next().unwrap()), "changed")?;
        assert!(copy(root, &dir.join("copy"), &digest).is_err());
        assert!(!dir.join("copy").exists());
        Ok(())
    }
}

#[test]
fn concurrent_publish_preserves_digest() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("artifacts"))?;
    let barrier = std::sync::Barrier::new(32);
    std::thread::scope(|scope| {
        for id in 0..32 {
            let barrier = &barrier;
            scope.spawn(move || {
                let p = root.join(id.to_string());
                let bytes = vec![id % 8; 32768];
                fs::write(&p, &bytes).unwrap();
                barrier.wait();
                let mut files = Map::new();
                let digest = store(root, &p, &mut files).unwrap();
                assert_eq!(
                    fs::read(root.join("artifacts").join(digest)).unwrap(),
                    bytes
                );
                assert!(files.keys().all(|p| p.is_relative()));
            });
        }
    });
    assert_eq!(fs::read_dir(root.join("artifacts"))?.count(), 8);
    Ok(())
}
