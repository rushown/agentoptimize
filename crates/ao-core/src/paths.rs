use std::path::PathBuf;

/// Directory holding the SQLite database. `AO_DATA_DIR` overrides the default.
pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("AO_DATA_DIR") {
        return PathBuf::from(p);
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ao")
}

/// Config file path. `AO_CONFIG` overrides the default.
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("AO_CONFIG") {
        return PathBuf::from(p);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ao")
        .join("ao.toml")
}

pub fn db_path() -> PathBuf {
    data_dir().join("ao.db")
}

/// Private per-user directory used when an agent's sandbox makes `data_dir`
/// read-only. It lives in a shared temp directory, so anything there that is not
/// a directory only we can access is refused.
#[cfg(unix)]
pub fn spill_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("ao-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let m = std::fs::symlink_metadata(&dir)?;
    if m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0 {
        Ok(dir)
    } else {
        Err(std::io::Error::other(format!(
            "{} is not private to this user",
            dir.display()
        )))
    }
}

#[cfg(not(unix))]
pub fn spill_dir() -> std::io::Result<PathBuf> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Create a directory readable only by the current user.
pub fn ensure_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Stable key identifying a project: the git root above `dir` if there is one,
/// otherwise `dir` itself, canonicalised.
pub fn project_key(dir: &std::path::Path) -> String {
    project_root(dir).to_string_lossy().into_owned()
}

pub fn project_root(dir: &std::path::Path) -> PathBuf {
    let start = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut cur: &std::path::Path = &start;
    loop {
        if cur.join(".git").exists() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return start,
        }
    }
}
