//! File-level dependency graph, built while indexing.
//!
//! Purpose: let an agent ask "what depends on this?" in one cheap call instead
//! of grepping and reading its way to the answer. Imports are extracted with
//! per-language regexes (approximate, deliberately conservative: an edge is only
//! recorded when the target resolves to a file that exists in the index).

use anyhow::Result;
use ao_core::{db::lock, Db};
use regex::Regex;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

struct Pats {
    rs_mod: Regex,
    rs_use: Regex,
    py_import: Regex,
    py_from: Regex,
    js_from: Regex,
    js_require: Regex,
}

fn pats() -> &'static Pats {
    static P: OnceLock<Pats> = OnceLock::new();
    P.get_or_init(|| Pats {
        rs_mod: Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;").unwrap(),
        rs_use: Regex::new(
            r"^\s*(?:pub(?:\([^)]*\))?\s+)?use\s+((?:crate|[A-Za-z_]\w*)(?:::[A-Za-z_]\w*)*)",
        )
        .unwrap(),
        py_import: Regex::new(r"^\s*import\s+([\w.]+(?:\s*,\s*[\w.]+)*)").unwrap(),
        py_from: Regex::new(r"^\s*from\s+(\.*[\w.]*)\s+import\b").unwrap(),
        js_from: Regex::new(r#"(?:from|import)\s*\(?\s*['"](\.{1,2}(?:/[^'"]*)?)['"]"#).unwrap(),
        js_require: Regex::new(r#"require\(\s*['"](\.{1,2}(?:/[^'"]*)?)['"]\s*\)"#).unwrap(),
    })
}

/// Raw import specs of one file, as `kind:value` strings.
pub fn extract_imports(ext: &str, text: &str) -> Vec<String> {
    let p = pats();
    let mut out: BTreeSet<String> = BTreeSet::new();
    for line in text.lines().take(5000) {
        if line.len() > 500 {
            continue;
        }
        match ext {
            "rs" => {
                if let Some(c) = p.rs_mod.captures(line) {
                    out.insert(format!("rs-mod:{}", &c[1]));
                } else if let Some(c) = p.rs_use.captures(line) {
                    out.insert(format!("rs-use:{}", &c[1]));
                }
            }
            "py" | "pyi" => {
                if let Some(c) = p.py_from.captures(line) {
                    out.insert(format!("py:{}", &c[1]));
                } else if let Some(c) = p.py_import.captures(line) {
                    for m in c[1].split(',') {
                        out.insert(format!("py:{}", m.trim()));
                    }
                }
            }
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => {
                for re in [&p.js_from, &p.js_require] {
                    if let Some(c) = re.captures(line) {
                        out.insert(format!("js:{}", &c[1]));
                    }
                }
            }
            _ => {}
        }
        if out.len() >= 300 {
            break;
        }
    }
    out.into_iter().collect()
}

fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

fn join(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        normalize(rest)
    } else {
        normalize(&format!("{dir}/{rest}"))
    }
}

/// crate name (underscored) -> its `src` dir, for every `<dir>/src/lib.rs`.
fn crate_map(files: &HashSet<String>) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for f in files {
        if let Some(src) = f.strip_suffix("/lib.rs") {
            if src.ends_with("/src") || src == "src" {
                let krate = src.trim_end_matches("src").trim_end_matches('/');
                let name = krate.rsplit('/').next().unwrap_or("");
                if !name.is_empty() {
                    m.insert(name.replace('-', "_"), src.to_string());
                }
            }
        }
    }
    m
}

fn first_existing(files: &HashSet<String>, cands: &[String]) -> Option<String> {
    cands.iter().find(|c| files.contains(*c)).cloned()
}

fn rust_target(files: &HashSet<String>, base: &str, segs: &[&str]) -> Option<String> {
    for k in (1..=segs.len()).rev() {
        let p = join(base, &segs[..k].join("/"));
        if let Some(f) = first_existing(files, &[format!("{p}.rs"), format!("{p}/mod.rs")]) {
            return Some(f);
        }
    }
    let lib = join(base, "lib.rs");
    files.contains(&lib).then_some(lib)
}

fn resolve(
    files: &HashSet<String>,
    crates: &HashMap<String, String>,
    src: &str,
    spec: &str,
) -> Option<String> {
    let (kind, val) = spec.split_once(':')?;
    match kind {
        "rs-mod" => {
            let stem = src.rsplit('/').next()?.trim_end_matches(".rs");
            let dir = if matches!(stem, "lib" | "main" | "mod") {
                parent(src).to_string()
            } else {
                join(parent(src), stem)
            };
            first_existing(
                files,
                &[
                    join(&dir, &format!("{val}.rs")),
                    join(&dir, &format!("{val}/mod.rs")),
                ],
            )
        }
        "rs-use" => {
            let segs: Vec<&str> = val.split("::").collect();
            let (first, rest) = (segs[0], &segs[1..]);
            let base = if first == "crate" {
                // Nearest enclosing `.../src` directory of the importing file.
                let mut cur = parent(src);
                loop {
                    if cur.ends_with("/src") || cur == "src" {
                        break cur.to_string();
                    }
                    if cur.is_empty() {
                        return None;
                    }
                    cur = parent(cur);
                }
            } else {
                crates.get(first)?.clone()
            };
            rust_target(files, &base, rest)
        }
        "py" => {
            let dots = val.chars().take_while(|c| *c == '.').count();
            let name = val.trim_start_matches('.').replace('.', "/");
            let roots: Vec<String> = if dots > 0 {
                let mut d = parent(src).to_string();
                for _ in 1..dots {
                    d = parent(&d).to_string();
                }
                vec![d]
            } else {
                vec![String::new(), "src".to_string()]
            };
            for r in roots {
                let mut n = name.clone();
                loop {
                    let base = if n.is_empty() {
                        r.clone()
                    } else {
                        join(&r, &n)
                    };
                    if let Some(f) = first_existing(
                        files,
                        &[format!("{base}.py"), format!("{base}/__init__.py")],
                    ) {
                        return Some(f);
                    }
                    match n.rsplit_once('/') {
                        Some((p, _)) => n = p.to_string(),
                        None => break,
                    }
                }
            }
            None
        }
        "js" => {
            let base = join(parent(src), val);
            let mut cands = vec![base.clone()];
            for e in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
                cands.push(format!("{base}.{e}"));
                cands.push(format!("{base}/index.{e}"));
            }
            first_existing(files, &cands)
        }
        _ => None,
    }
}

/// Recompute all edges for a project from stored imports + the file set.
pub fn rebuild_edges(db: &Db, project: &str) -> Result<usize> {
    let conn = lock(db);
    let files: HashSet<String> = {
        let mut st = conn.prepare("SELECT path FROM files WHERE project = ?1")?;
        let rows = st.query_map([project], |r| r.get::<_, String>(0))?;
        rows.flatten().collect()
    };
    let crates = crate_map(&files);
    let imports: Vec<(String, String)> = {
        let mut st = conn.prepare("SELECT path, spec FROM imports WHERE project = ?1")?;
        let rows = st.query_map([project], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.flatten().collect()
    };
    let mut edges: BTreeSet<(String, String)> = BTreeSet::new();
    for (src, spec) in &imports {
        if let Some(dst) = resolve(&files, &crates, src, spec) {
            if &dst != src {
                edges.insert((src.clone(), dst));
            }
        }
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM edges WHERE project = ?1", [project])?;
    for (s, d) in &edges {
        tx.execute(
            "INSERT INTO edges(project, src, dst) VALUES (?1,?2,?3)",
            params![project, s, d],
        )?;
    }
    tx.commit()?;
    Ok(edges.len())
}

/// Files this file imports directly.
pub fn deps(db: &Db, project: &str, file: &str) -> Result<Vec<String>> {
    let conn = lock(db);
    let mut st =
        conn.prepare("SELECT dst FROM edges WHERE project = ?1 AND src = ?2 ORDER BY dst")?;
    let rows = st.query_map(params![project, file], |r| r.get::<_, String>(0))?;
    Ok(rows.flatten().collect())
}

/// Files that depend on `file`, directly or transitively (BFS), with distance.
pub fn impact(db: &Db, project: &str, file: &str, max_depth: u32) -> Result<Vec<(String, u32)>> {
    let conn = lock(db);
    let mut rev: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut st = conn.prepare("SELECT src, dst FROM edges WHERE project = ?1")?;
        for (s, d) in st
            .query_map([project], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
        {
            rev.entry(d).or_default().push(s);
        }
    }
    let mut seen: HashSet<String> = HashSet::from([file.to_string()]);
    let mut q: VecDeque<(String, u32)> = VecDeque::from([(file.to_string(), 0)]);
    let mut out = Vec::new();
    while let Some((f, d)) = q.pop_front() {
        if d >= max_depth {
            continue;
        }
        let mut next = rev.get(&f).cloned().unwrap_or_default();
        next.sort();
        for n in next {
            if seen.insert(n.clone()) {
                out.push((n.clone(), d + 1));
                q.push_back((n, d + 1));
            }
        }
    }
    Ok(out)
}

/// Most depended-on files: (path, number of direct dependents).
pub fn hubs(db: &Db, project: &str, n: usize) -> Result<Vec<(String, u32)>> {
    let conn = lock(db);
    let mut st = conn.prepare(
        "SELECT dst, COUNT(*) c FROM edges WHERE project = ?1 GROUP BY dst ORDER BY c DESC, dst LIMIT ?2",
    )?;
    let rows = st.query_map(params![project, n as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.flatten().collect())
}

/// Mermaid flowchart. Above `max_nodes` files, nodes are aggregated to directories.
pub fn mermaid(db: &Db, project: &str, max_nodes: usize) -> Result<String> {
    let conn = lock(db);
    let mut edges: Vec<(String, String)> = Vec::new();
    {
        let mut st =
            conn.prepare("SELECT src, dst FROM edges WHERE project = ?1 ORDER BY src, dst")?;
        edges.extend(
            st.query_map([project], |r| Ok((r.get(0)?, r.get(1)?)))?
                .flatten(),
        );
    }
    let nodes: BTreeSet<&String> = edges.iter().flat_map(|(s, d)| [s, d]).collect();
    let aggregate = nodes.len() > max_nodes;
    let name = |p: &str| -> String {
        if aggregate {
            let d = parent(p);
            if d.is_empty() {
                "(root)".into()
            } else {
                d.to_string()
            }
        } else {
            p.to_string()
        }
    };
    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (s, d) in &edges {
        let (a, b) = (name(s), name(d));
        if a != b {
            pairs.insert((a, b));
        }
    }
    let ids: BTreeMap<String, usize> = pairs
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
        .map(|(i, n)| (n, i))
        .collect();
    let mut out = String::from("graph LR\n");
    for (n, i) in &ids {
        out.push_str(&format!("  n{i}[\"{}\"]\n", n.replace('"', "'")));
    }
    for (a, b) in &pairs {
        out.push_str(&format!("  n{} --> n{}\n", ids[a], ids[b]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn extracts_specs_per_language() {
        assert_eq!(
            extract_imports(
                "rs",
                "pub mod util;\nuse crate::a::B;\nuse std::io;\nuse ao_core::{x, y};"
            ),
            [
                "rs-mod:util",
                "rs-use:ao_core",
                "rs-use:crate::a::B",
                "rs-use:std::io"
            ]
        );
        assert_eq!(
            extract_imports(
                "py",
                "import os, a.b\nfrom .util import f\nfrom pkg.m import g"
            ),
            ["py:.util", "py:a.b", "py:os", "py:pkg.m"]
        );
        assert_eq!(
            extract_imports(
                "ts",
                "import {x} from './b';\nconst c = require('../c');\nimport d from 'react';"
            ),
            ["js:../c", "js:./b"]
        );
    }

    #[test]
    fn builds_edges_impact_hubs_and_mermaid() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(
            &root,
            "crates/a/src/lib.rs",
            "pub mod util;\nuse b::thing::Foo;\n",
        );
        write(&root, "crates/a/src/util.rs", "use crate::helper;\n");
        write(&root, "crates/a/src/helper.rs", "");
        write(&root, "crates/b/src/lib.rs", "pub mod thing;\n");
        write(&root, "crates/b/src/thing.rs", "pub struct Foo;\n");
        write(
            &root,
            "app/main.py",
            "from .util import f\nimport app.models\n",
        );
        write(&root, "app/util.py", "");
        write(&root, "app/models.py", "");
        write(&root, "web/a.ts", "import {x} from './b';\n");
        write(&root, "web/b.ts", "");
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        crate::index_project(&db, &root, 1000, 512).unwrap();
        let p = root.to_string_lossy().to_string();

        assert_eq!(
            deps(&db, &p, "crates/a/src/lib.rs").unwrap(),
            ["crates/a/src/util.rs", "crates/b/src/thing.rs"]
        );
        assert_eq!(
            deps(&db, &p, "crates/a/src/util.rs").unwrap(),
            ["crates/a/src/helper.rs"]
        );
        assert_eq!(
            deps(&db, &p, "app/main.py").unwrap(),
            ["app/models.py", "app/util.py"]
        );
        assert_eq!(deps(&db, &p, "web/a.ts").unwrap(), ["web/b.ts"]);

        let imp = impact(&db, &p, "crates/a/src/helper.rs", 4).unwrap();
        assert_eq!(
            imp,
            [
                ("crates/a/src/util.rs".to_string(), 1),
                ("crates/a/src/lib.rs".to_string(), 2)
            ]
        );
        assert!(impact(&db, &p, "crates/a/src/lib.rs", 4)
            .unwrap()
            .is_empty());
        assert_eq!(
            impact(&db, &p, "crates/b/src/thing.rs", 1).unwrap().len(),
            2
        );

        let h = hubs(&db, &p, 3).unwrap();
        assert_eq!(h[0], ("crates/b/src/thing.rs".to_string(), 2));

        let m = mermaid(&db, &p, 100).unwrap();
        assert!(
            m.starts_with("graph LR") && m.contains("crates/b/src/thing.rs") && m.contains("-->")
        );
        let agg = mermaid(&db, &p, 3).unwrap();
        assert!(agg.contains("crates/a/src") && !agg.contains("helper.rs"));
    }

    #[test]
    fn edges_follow_file_changes_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write(&root, "m.py", "import n\n");
        write(&root, "n.py", "");
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        let p = root.to_string_lossy().to_string();
        crate::index_project(&db, &root, 100, 512).unwrap();
        assert_eq!(deps(&db, &p, "m.py").unwrap(), ["n.py"]);
        std::fs::remove_file(root.join("n.py")).unwrap();
        crate::index_project(&db, &root, 100, 512).unwrap();
        assert!(
            deps(&db, &p, "m.py").unwrap().is_empty(),
            "dangling edge removed"
        );
    }
}
