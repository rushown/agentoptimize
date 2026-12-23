use crate::tree::tree_hash;
use anyhow::{bail, Context, Result};
use ao_core::{db::lock, now_secs, sha256_hex, Db};
use regex::Regex;
use rusqlite::params;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Source file unchanged since the fact was recorded / tree identical.
    Verified,
    /// Source changed or vanished. The reason is human readable.
    Stale(String),
    /// Recorded without a source file: cannot be checked.
    Unsourced,
}

#[derive(Debug, Clone)]
pub struct Fact {
    pub id: i64,
    pub kind: String,
    pub text: String,
    pub file: Option<String>,
    pub exit_code: Option<i32>,
    pub status: Status,
}

fn resolve_inside(root: &Path, file: &str) -> Result<(String, std::path::PathBuf)> {
    let root_c = root
        .canonicalize()
        .with_context(|| format!("project root {}", root.display()))?;
    let joined = if Path::new(file).is_absolute() {
        Path::new(file).to_path_buf()
    } else {
        root_c.join(file)
    };
    let canon = joined
        .canonicalize()
        .with_context(|| format!("file not found: {file}"))?;
    if !canon.starts_with(&root_c) {
        bail!("{file} is outside the project root");
    }
    let rel = canon.strip_prefix(&root_c)?.to_string_lossy().into_owned();
    Ok((rel, canon))
}

/// Save a note. With `file`, it is bound to that file's current content hash.
pub fn remember(db: &Db, root: &Path, text: &str, file: Option<&str>) -> Result<i64> {
    let text = text.trim();
    if text.is_empty() {
        bail!("empty fact");
    }
    if text.len() > 600 {
        bail!(
            "fact too long ({} bytes, max 600): store one claim at a time",
            text.len()
        );
    }
    let project = root.to_string_lossy().into_owned();
    let (rel, sha) = match file {
        Some(f) => {
            let (rel, abs) = resolve_inside(root, f)?;
            let sha = sha256_hex(&std::fs::read(&abs)?);
            (Some(rel), Some(sha))
        }
        None => (None, None),
    };
    let key = sha256_hex(format!("{text}\0{}", rel.as_deref().unwrap_or("")).as_bytes())[..16]
        .to_string();
    let conn = lock(db);
    let id: i64 = conn.query_row(
        "INSERT INTO facts(project, kind, key, text, file, file_sha, created)
         VALUES (?1,'note',?2,?3,?4,?5,?6)
         ON CONFLICT(project, kind, key) DO UPDATE SET file_sha=?5, created=?6
         RETURNING id",
        params![project, key, text, rel, sha, now_secs()],
        |r| r.get(0),
    )?;
    conn.execute("DELETE FROM facts_fts WHERE fid = ?1", [id])?;
    conn.execute(
        "INSERT INTO facts_fts(text, project, fid) VALUES (?1, ?2, ?3)",
        params![text, project, id],
    )?;
    Ok(id)
}

pub fn forget(db: &Db, id: i64) -> Result<bool> {
    let conn = lock(db);
    conn.execute("DELETE FROM facts_fts WHERE fid = ?1", [id])?;
    Ok(conn.execute("DELETE FROM facts WHERE id = ?1", [id])? > 0)
}

fn verification_cmd() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"\b(test|tests|build|check|clippy|lint|tsc|pytest|vet|mypy|ruff|fmt)\b")
            .unwrap()
    })
}

/// Record the exit code of a test/build/lint command against the current tree
/// state. Called by `ao run`; ignored for other commands and non-git projects.
pub fn record_command_outcome(db: &Db, cwd: &Path, command: &str, exit_code: i32) -> Result<()> {
    if !verification_cmd().is_match(command) {
        return Ok(());
    }
    let root = ao_core::paths::project_root(cwd);
    let Some(tree) = tree_hash(&root) else {
        return Ok(());
    };
    let project = root.to_string_lossy().into_owned();
    let cmd: String = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let key = sha256_hex(cmd.as_bytes())[..16].to_string();
    lock(db).execute(
        "INSERT INTO facts(project, kind, key, text, tree_hash, exit_code, created)
         VALUES (?1,'outcome',?2,?3,?4,?5,?6)
         ON CONFLICT(project, kind, key) DO UPDATE SET tree_hash=?4, exit_code=?5, created=?6, text=?3",
        params![project, key, cmd.chars().take(200).collect::<String>(), tree, exit_code, now_secs()],
    )?;
    Ok(())
}

fn check_note(root: &Path, file: &Option<String>, sha: &Option<String>) -> Status {
    match (file, sha) {
        (Some(f), Some(sha)) => match std::fs::read(root.join(f)) {
            Ok(b) if &sha256_hex(&b) == sha => Status::Verified,
            Ok(_) => Status::Stale(format!("{f} changed since this was recorded")),
            Err(_) => Status::Stale(format!("{f} no longer exists")),
        },
        _ => Status::Unsourced,
    }
}

/// All facts for a project with their *current* verification status.
pub fn list(db: &Db, root: &Path) -> Result<Vec<Fact>> {
    // Fingerprinting the tree runs git; only outcomes need it.
    let tree = tree_hash(root);
    load(db, root, "%", tree)
}

/// Saved notes only, with their current status. Never runs git.
pub fn notes(db: &Db, root: &Path) -> Result<Vec<Fact>> {
    load(db, root, "note", None)
}

fn load(db: &Db, root: &Path, kind_like: &str, tree: Option<String>) -> Result<Vec<Fact>> {
    let project = root.to_string_lossy().into_owned();
    let conn = lock(db);
    let mut st = conn.prepare(
        "SELECT id, kind, text, file, file_sha, tree_hash, exit_code FROM facts
         WHERE project = ?1 AND kind LIKE ?2 ORDER BY kind, id",
    )?;
    let rows = st.query_map([project.as_str(), kind_like], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<i32>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for (id, kind, text, file, sha, th, exit) in rows.flatten() {
        let status = if kind == "outcome" {
            match (&th, &tree) {
                (Some(a), Some(b)) if a == b => Status::Verified,
                _ => Status::Stale("working tree changed since this ran".into()),
            }
        } else {
            check_note(root, &file, &sha)
        };
        out.push(Fact {
            id,
            kind,
            text,
            file,
            exit_code: exit,
            status,
        });
    }
    Ok(out)
}

/// Full-text search over saved notes.
pub fn search(db: &Db, root: &Path, query: &str, limit: usize) -> Result<Vec<Fact>> {
    let terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(|w| format!("\"{w}\""))
        .collect();
    if terms.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<i64> = {
        let conn = lock(db);
        let mut st = conn.prepare(
            "SELECT fid FROM facts_fts WHERE facts_fts MATCH ?1 AND project = ?2 ORDER BY rank LIMIT ?3",
        )?;
        let rows = st.query_map(
            params![terms.join(" OR "), root.to_string_lossy(), limit as i64],
            |r| r.get::<_, i64>(0),
        )?;
        rows.flatten().collect()
    };
    Ok(list(db, root)?
        .into_iter()
        .filter(|f| ids.contains(&f.id))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, Db) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        (dir, root, db)
    }

    #[test]
    fn note_goes_stale_when_file_changes() {
        let (_d, root, db) = setup();
        std::fs::write(root.join("auth.rs"), "fn check() {}").unwrap();
        remember(&db, &root, "token expiry uses < not <=", Some("auth.rs")).unwrap();
        assert_eq!(list(&db, &root).unwrap()[0].status, Status::Verified);
        std::fs::write(root.join("auth.rs"), "fn check() { /* changed */ }").unwrap();
        assert!(matches!(
            list(&db, &root).unwrap()[0].status,
            Status::Stale(_)
        ));
        std::fs::remove_file(root.join("auth.rs")).unwrap();
        match &list(&db, &root).unwrap()[0].status {
            Status::Stale(r) => assert!(r.contains("no longer exists")),
            s => panic!("{s:?}"),
        }
    }

    #[test]
    fn sourceless_notes_are_flagged_unsourced() {
        let (_d, root, db) = setup();
        remember(&db, &root, "deploys happen on tag push", None).unwrap();
        assert_eq!(list(&db, &root).unwrap()[0].status, Status::Unsourced);
    }

    #[test]
    fn rejects_files_outside_root_and_long_facts() {
        let (_d, root, db) = setup();
        assert!(remember(&db, &root, "x", Some("/etc/passwd")).is_err());
        assert!(remember(&db, &root, &"y".repeat(601), None).is_err());
        assert!(remember(&db, &root, "  ", None).is_err());
    }

    #[test]
    fn remember_is_idempotent_and_searchable() {
        let (_d, root, db) = setup();
        let a = remember(&db, &root, "cache layer uses sqlite wal", None).unwrap();
        let b = remember(&db, &root, "cache layer uses sqlite wal", None).unwrap();
        assert_eq!(a, b);
        assert_eq!(search(&db, &root, "sqlite", 5).unwrap().len(), 1);
        assert!(search(&db, &root, "nothing-here", 5).unwrap().is_empty());
        assert!(forget(&db, a).unwrap());
        assert!(search(&db, &root, "sqlite", 5).unwrap().is_empty());
    }

    #[test]
    fn outcome_is_valid_only_for_the_same_tree() {
        let (_d, root, db) = setup();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "1").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        record_command_outcome(&db, &root, "cargo test", 0).unwrap();
        let facts = list(&db, &root).unwrap();
        assert_eq!((facts.len(), &facts[0].status), (1, &Status::Verified));
        std::fs::write(root.join("a.txt"), "22").unwrap();
        assert!(matches!(
            list(&db, &root).unwrap()[0].status,
            Status::Stale(_)
        ));
        // non-verification commands are ignored
        record_command_outcome(&db, &root, "ls -la", 0).unwrap();
        assert_eq!(list(&db, &root).unwrap().len(), 1);
    }
}
