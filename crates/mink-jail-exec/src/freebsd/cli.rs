use std::path::PathBuf;

#[derive(Debug, Default)]
pub struct Args {
    pub ro_binds: Vec<PathBuf>,
    pub binds: Vec<PathBuf>,
    pub bridge_dir: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub chdir: Option<PathBuf>,
    pub allow_net: bool,
    pub max_memory_mb: Option<u64>,
    pub max_pids: Option<u32>,
    pub exe: PathBuf,
    pub cmd_args: Vec<String>,
}

pub fn parse(raw: &[String]) -> Result<Args, String> {
    let mut args = Args::default();
    let mut i = 0;
    let mut saw_sep = false;

    while i < raw.len() {
        let arg = &raw[i];
        if arg == "--" {
            saw_sep = true;
            i += 1;
            break;
        }
        match arg.as_str() {
            "--ro-bind" => {
                args.ro_binds
                    .push(PathBuf::from(take_value(raw, &mut i, "--ro-bind")?));
            }
            "--bind" => {
                args.binds
                    .push(PathBuf::from(take_value(raw, &mut i, "--bind")?));
            }
            "--bridge-dir" => {
                args.bridge_dir = Some(PathBuf::from(take_value(raw, &mut i, "--bridge-dir")?));
            }
            "--env-file" => {
                args.env_file = Some(PathBuf::from(take_value(raw, &mut i, "--env-file")?));
            }
            "--uid" => {
                let v = take_value(raw, &mut i, "--uid")?;
                args.uid = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("invalid --uid: {v}"))?,
                );
            }
            "--gid" => {
                let v = take_value(raw, &mut i, "--gid")?;
                args.gid = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("invalid --gid: {v}"))?,
                );
            }
            "--chdir" => {
                args.chdir = Some(PathBuf::from(take_value(raw, &mut i, "--chdir")?));
            }
            "--allow-net" => {
                args.allow_net = true;
            }
            "--max-memory-mb" => {
                let v = take_value(raw, &mut i, "--max-memory-mb")?;
                args.max_memory_mb = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid --max-memory-mb: {v}"))?,
                );
            }
            "--max-pids" => {
                let v = take_value(raw, &mut i, "--max-pids")?;
                args.max_pids = Some(
                    v.parse::<u32>()
                        .map_err(|_| format!("invalid --max-pids: {v}"))?,
                );
            }
            "-h" | "--help" => {
                return Err(
                    "usage: mink-jail-exec [--ro-bind <dir|file>]... [--bind <dir>]... \
                     [--bridge-dir <dir>] [--env-file <path>] [--uid <u32>] [--gid <u32>] \
                     --chdir <dir> [--allow-net] [--max-memory-mb <n>] [--max-pids <n>] \
                     -- <exe> [args...]"
                        .into(),
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    if !saw_sep || i >= raw.len() {
        return Err("missing `-- <exe> [args...]` command".into());
    }
    args.exe = PathBuf::from(&raw[i]);
    args.cmd_args = raw[i..].to_vec();

    if !args.exe.is_absolute() {
        return Err(format!(
            "executable path must be absolute: {}",
            args.exe.display()
        ));
    }
    if args.chdir.is_none() {
        return Err("missing required --chdir <dir>".into());
    }
    Ok(args)
}

fn take_value<'a>(raw: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    let val = raw
        .get(*i)
        .ok_or_else(|| format!("missing value for {flag}"))?;
    if val.is_empty() {
        return Err(format!("empty value for {flag}"));
    }
    Ok(val.as_str())
}
