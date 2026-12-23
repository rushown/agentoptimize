use anyhow::Result;
use ao_core::{db::lock, sha256_hex, Db};
use regex::Regex;
use rusqlite::params;
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Default, Clone)]
pub struct IndexStats {
    pub files_seen: usize,
    pub files_reindexed: usize,
    pub files_removed: usize,
    pub symbols: usize,
}

#[derive(Debug, Clone)]
pub struct SymbolHit {
    pub path: String,
    pub line: u32,
    pub kind: String,
    pub name: String,
}

struct Pat {
    re: Regex,
    kind: Option<&'static str>,
}

fn pat(re: &str, kind: Option<&'static str>) -> Pat {
    Pat {
        re: Regex::new(re).expect("static regex"),
        kind,
    }
}

fn patterns(ext: &str) -> Option<&'static [Pat]> {
    static RUST: OnceLock<Vec<Pat>> = OnceLock::new();
    static PY: OnceLock<Vec<Pat>> = OnceLock::new();
    static JS: OnceLock<Vec<Pat>> = OnceLock::new();
    static GO: OnceLock<Vec<Pat>> = OnceLock::new();
    static GEN: OnceLock<Vec<Pat>> = OnceLock::new();
    Some(match ext {
        "rs" => RUST.get_or_init(|| vec![pat(
            r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|extern(?:\s+"[^"]*")?)\s+)*(?P<kind>fn|struct|enum|trait|type|mod|union)\s+(?P<name>[A-Za-z_]\w*)"#, None)]),
        "py" | "pyi" => PY.get_or_init(|| vec![pat(
            r"^\s*(?:async\s+)?(?P<kind>def|class)\s+(?P<name>[A-Za-z_]\w*)", None)]),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => JS.get_or_init(|| vec![
            pat(r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?P<kind>function\*?|class|interface|type|enum)\s+(?P<name>[A-Za-z_$][\w$]*)", None),
            pat(r"^\s*export\s+(?:default\s+)?(?P<kind>const|let|var)\s+(?P<name>[A-Za-z_$][\w$]*)", None)]),
        "go" => GO.get_or_init(|| vec![
            pat(r"^func\s+(?:\([^)]*\)\s*)?(?P<name>[A-Za-z_]\w*)", Some("func")),
            pat(r"^type\s+(?P<name>[A-Za-z_]\w*)\s+(?P<kind>struct|interface)", None)]),
        "java" | "kt" | "kts" | "cs" | "c" | "h" | "cc" | "cpp" | "hpp" | "swift" | "scala" | "php" | "rb" => {
            GEN.get_or_init(|| vec![
                pat(r"\b(?P<kind>class|interface|struct|enum|trait|object|protocol)\s+(?P<name>[A-Za-z_]\w*)", None),
                pat(r"^\s*(?P<kind>def)\s+(?P<name>[A-Za-z_]\w*[?!]?)", None)])
        }
        _ => return None,
    })
    .map(|v| v.as_slice())
}

fn extract(ext: &str, text: &str) -> Vec<(u32, String, String)> {
    let Some(pats) = patterns(ext) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.len() > 400 {
            continue;
        }
        // Test code is noise in a map that is sent on every request. Rust test
        // modules sit at the end of the file by convention.
        if ext == "rs" && line.trim_start().starts_with("#[cfg(test)]") {
            break;
        }
        for p in pats {
            if let Some(c) = p.re.captures(line) {
                let kind = p
                    .kind
                    .map(str::to_string)
                    .or_else(|| {
                        c.name("kind")
                            .map(|m| m.as_str().trim_end_matches('*').to_string())
                    })
                    .unwrap_or_default();
                if let Some(n) = c.name("name") {
                    let name = n.as_str();
                    if matches!(ext, "py" | "pyi") && name.starts_with("test_") {
                        break;
                    }
                    out.push((i as u32 + 1, kind, name.to_string()));
                    break;
                }
            }
        }
        if out.len() >= 60 {
            break;
        }
    }
    out
}

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
];

/// Incrementally (re)index `root`. Unchanged files (same size + mtime) are skipped.
pub fn index_project(
    db: &Db,
    root: &Path,
    max_files: usize,
    max_file_kb: u64,
) -> Result<IndexStats> {
    let project = root.to_string_lossy().into_owned();
    let mut stats = IndexStats::default();
    let mut seen: HashSet<String> = HashSet::new();

    let walker = ignore::WalkBuilder::new(root)
        .hidden(true)
        .git_global(false)
        .follow_links(false)
        .filter_entry(|e| {
            e.file_name()
                .to_str()
                .is_none_or(|n| !SKIP_DIRS.contains(&n))
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if patterns(ext).is_none() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > max_file_kb * 1024 {
            continue;
        }
        if stats.files_seen >= max_files {
            break;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().into_owned();
        stats.files_seen += 1;
        seen.insert(rel.clone());
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;

        let unchanged: bool = lock(db)
            .query_row(
                "SELECT size = ?3 AND mtime = ?4 FROM files WHERE project = ?1 AND path = ?2",
                params![project, rel, size, mtime],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if unchanged {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let syms = extract(ext, &text);
        let imports = crate::graph::extract_imports(ext, &text);
        let sha = sha256_hex(&bytes);

        let conn = lock(db);
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM symbols WHERE project = ?1 AND path = ?2",
            params![project, rel],
        )?;
        for (line, kind, name) in &syms {
            tx.execute(
                "INSERT INTO symbols(project, path, line, kind, name) VALUES (?1,?2,?3,?4,?5)",
                params![project, rel, line, kind, name],
            )?;
        }
        tx.execute(
            "DELETE FROM imports WHERE project = ?1 AND path = ?2",
            params![project, rel],
        )?;
        for spec in &imports {
            tx.execute(
                "INSERT INTO imports(project, path, spec) VALUES (?1,?2,?3)",
                params![project, rel, spec],
            )?;
        }
        tx.execute(
            "INSERT INTO files(project, path, sha, size, mtime) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(project, path) DO UPDATE SET sha=?3, size=?4, mtime=?5",
            params![project, rel, sha, size, mtime],
        )?;
        tx.commit()?;
        stats.files_reindexed += 1;
        stats.symbols += syms.len();
    }

    // Drop rows for files that no longer exist (only if we walked everything).
    if stats.files_seen < max_files {
        let conn = lock(db);
        let known: Vec<String> = {
            let mut st = conn.prepare("SELECT path FROM files WHERE project = ?1")?;
            let rows = st.query_map([&project], |r| r.get(0))?;
            rows.flatten().collect()
        };
        for p in known.into_iter().filter(|p| !seen.contains(p)) {
            conn.execute(
                "DELETE FROM files WHERE project = ?1 AND path = ?2",
                params![project, p],
            )?;
            conn.execute(
                "DELETE FROM symbols WHERE project = ?1 AND path = ?2",
                params![project, p],
            )?;
            stats.files_removed += 1;
        }
        if stats.files_removed > 0 {
            conn.execute(
                "DELETE FROM imports WHERE project = ?1
                 AND path NOT IN (SELECT path FROM files WHERE project = ?1)",
                [&project],
            )?;
        }
    }
    if stats.files_reindexed > 0 || stats.files_removed > 0 {
        crate::graph::rebuild_edges(db, &project)?;
    }
    Ok(stats)
}

/// Case-insensitive substring lookup of symbol names.
pub fn find_symbols(db: &Db, project: &str, name: &str, limit: usize) -> Result<Vec<SymbolHit>> {
    let conn = lock(db);
    let like = format!("%{}%", name.replace('%', "").replace('_', "\\_"));
    let mut st = conn.prepare(
        "SELECT path, line, kind, name FROM symbols
         WHERE project = ?1 AND name LIKE ?2 ESCAPE '\\'
         ORDER BY (name = ?3) DESC, length(name), path LIMIT ?4",
    )?;
    let rows = st.query_map(params![project, like, name, limit as i64], |r| {
        Ok(SymbolHit {
            path: r.get(0)?,
            line: r.get(1)?,
            kind: r.get(2)?,
            name: r.get(3)?,
        })
    })?;
    Ok(rows.flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_across_languages() {
        let rs = extract(
            "rs",
            "pub async fn serve() {}\n    struct Foo;\nimpl Foo {}\npub(crate) enum E {}",
        );
        let names: Vec<_> = rs.iter().map(|s| s.2.as_str()).collect();
        assert_eq!(names, ["serve", "Foo", "E"]);
        let with_tests = extract(
            "rs",
            "fn real() {}\n#[cfg(test)]\nmod tests {\n fn helper() {}\n}",
        );
        assert_eq!(with_tests.len(), 1, "test module excluded");
        let pyt = extract("py", "def real(): pass\ndef test_x(): pass");
        assert_eq!(pyt.len(), 1);
        let py = extract("py", "class A:\n    async def b(self):\n        pass\n");
        assert_eq!(
            py.iter().map(|s| s.2.as_str()).collect::<Vec<_>>(),
            ["A", "b"]
        );
        let ts = extract(
            "ts",
            "export default class K {}\nexport const x = 1;\nfunction* g() {}",
        );
        assert_eq!(
            ts.iter().map(|s| s.2.as_str()).collect::<Vec<_>>(),
            ["K", "x", "g"]
        );
        let go = extract("go", "func (s *S) Run() {}\ntype T struct {\n");
        assert_eq!(
            go.iter().map(|s| s.2.as_str()).collect::<Vec<_>>(),
            ["Run", "T"]
        );
    }

    #[test]
    fn incremental_index_detects_changes_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(root.join("b.py"), "import a\ndef beta(): pass\n").unwrap();
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        let s1 = index_project(&db, &root, 100, 512).unwrap();
        assert_eq!((s1.files_reindexed, s1.symbols), (2, 2));
        let s2 = index_project(&db, &root, 100, 512).unwrap();
        assert_eq!(s2.files_reindexed, 0);
        std::fs::remove_file(root.join("b.py")).unwrap();
        let s3 = index_project(&db, &root, 100, 512).unwrap();
        assert_eq!(s3.files_removed, 1);
        let imports: i64 = lock(&db)
            .query_row("SELECT COUNT(*) FROM imports", [], |r| r.get(0))
            .unwrap();
        assert_eq!(imports, 0, "imports of deleted files are dropped");
        let hits = find_symbols(&db, &root.to_string_lossy(), "alph", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.rs");
        assert!(find_symbols(&db, &root.to_string_lossy(), "beta", 5)
            .unwrap()
            .is_empty());
    }
}
