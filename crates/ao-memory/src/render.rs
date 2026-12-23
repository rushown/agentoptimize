use crate::facts::{notes, Status};
use anyhow::Result;
use ao_core::{db::lock, tokens, Db};
use std::fmt::Write;
use std::path::Path;

/// Render the memory block injected into the system prompt.
///
/// Deterministic for a given index + note state (no timestamps). The proxy
/// renders it once per conversation, so it holds nothing that is only true for a
/// moment: test/build outcomes are left to `ao memory list`. Returns `None` when there is nothing worth saying.
pub fn render(db: &Db, root: &Path, budget_tokens: u64) -> Result<Option<String>> {
    let mut out = String::from("<ao-memory>\n");
    let facts = notes(db, root)?;

    let mut head = String::new();
    let verified: Vec<_> = facts
        .iter()
        .filter(|f| f.status == Status::Verified)
        .collect();
    if !verified.is_empty() {
        head.push_str(
            "Verified notes (source file unchanged from recording to conversation start):\n",
        );
        for f in verified.iter().take(20) {
            let _ = writeln!(head, "- [{}] {}", f.file.as_deref().unwrap_or("?"), f.text);
        }
    }
    let stale: Vec<_> = facts
        .iter()
        .filter(|f| f.status != Status::Verified)
        .collect();
    if !stale.is_empty() {
        head.push_str(
            "UNVERIFIED notes (source changed or missing — leads only, re-check before relying):\n",
        );
        for f in stale.iter().take(8) {
            let _ = writeln!(
                head,
                "- {}{}",
                f.text,
                f.file
                    .as_deref()
                    .map(|p| format!(" [{p}]"))
                    .unwrap_or_default()
            );
        }
    }
    // Hubs: the few files most of the code depends on. One short line: enough to
    // make the agent check dependents before editing, without dumping the graph.
    if let Ok(h) = crate::graph::hubs(db, &root.to_string_lossy(), 6) {
        let h: Vec<String> = h
            .into_iter()
            .filter(|(_, n)| *n >= 3)
            .map(|(p, n)| format!("{p}({n})"))
            .collect();
        if !h.is_empty() {
            let _ = writeln!(
                head,
                "Most depended-on files (change with care): {}",
                h.join(" ")
            );
        }
    }
    out.push_str(&head);

    // Repo map: most recently modified files first, until the budget is spent.
    let project = root.to_string_lossy().into_owned();
    let conn = lock(db);
    let mut files: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT path FROM files WHERE project = ?1
             AND EXISTS (SELECT 1 FROM symbols s WHERE s.project = files.project AND s.path = files.path)
             ORDER BY mtime DESC, path LIMIT 400",
        )?;
        let rows = st.query_map([&project], |r| r.get::<_, String>(0))?;
        rows.flatten().collect()
    };
    let total_files: i64 = conn.query_row(
        "SELECT COUNT(*) FROM files WHERE project = ?1",
        [&project],
        |r| r.get(0),
    )?;
    let mut map_lines: Vec<(String, String)> = Vec::new();
    let mut spent = tokens::estimate(&out) + 40;
    let mut cut = 0usize;
    let mut st = conn.prepare(
        "SELECT kind, name, line FROM symbols WHERE project = ?1 AND path = ?2 ORDER BY line",
    )?;
    for (i, path) in files.drain(..).enumerate() {
        let syms: Vec<String> = st
            .query_map([&project, &path], |r| {
                Ok(format!(
                    "{}:{}",
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?
                ))
            })?
            .flatten()
            .take(25)
            .collect();
        let line = format!("{path}: {}", syms.join(" "));
        let cost = tokens::estimate(&line);
        if spent + cost > budget_tokens {
            cut = i;
            break;
        }
        spent += cost;
        map_lines.push((path, line));
        cut = i + 1;
    }
    let omitted = (total_files as usize).saturating_sub(cut);
    if !map_lines.is_empty() {
        map_lines.sort();
        out.push_str(
            "Repo map (paths and symbols as indexed at session start; name:line). \
Names not listed here may still exist — search before concluding they do not.\n",
        );
        for (_, l) in &map_lines {
            out.push_str(l);
            out.push('\n');
        }
        if omitted > 0 {
            let _ = writeln!(out, "(+{omitted} more files not shown)");
        }
    }
    if head.is_empty() && map_lines.is_empty() {
        return Ok(None);
    }
    out.push_str("</ao-memory>");
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_map_notes_and_respects_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..40 {
            std::fs::write(
                root.join(format!("m{i}.rs")),
                format!("pub fn f{i}() {{}}\npub struct S{i};\n"),
            )
            .unwrap();
        }
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        crate::index_project(&db, &root, 1000, 512).unwrap();
        crate::remember(&db, &root, "m1 is hot path", Some("m1.rs")).unwrap();
        let big = render(&db, &root, 5000).unwrap().unwrap();
        assert!(big.contains("Verified notes") && big.contains("m1.rs: f1:1 S1:2"));
        let small = render(&db, &root, 150).unwrap().unwrap();
        assert!(
            tokens::estimate(&small) < 260,
            "{}",
            tokens::estimate(&small)
        );
        assert!(small.contains("more files not shown"));
        assert_eq!(
            render(&db, &root, 5000).unwrap().unwrap(),
            big,
            "deterministic"
        );
    }

    #[test]
    fn command_outcomes_are_not_rendered() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init", "-q"])
            .status();
        assert!(git.unwrap().success());
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        crate::index_project(&db, &root, 1000, 512).unwrap();
        let before = render(&db, &root, 1000).unwrap();
        crate::record_command_outcome(&db, &root, "cargo test", 0).unwrap();
        assert_eq!(crate::list(&db, &root).unwrap().len(), 1, "still recorded");
        assert_eq!(render(&db, &root, 1000).unwrap(), before);
    }

    #[test]
    fn empty_project_renders_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        assert!(render(&db, dir.path(), 1000).unwrap().is_none());
    }
}
