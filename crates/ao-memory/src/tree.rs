use ao_core::sha256_hex;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Fingerprint of the working tree: HEAD plus the identity (size, mtime) of
/// every changed or untracked file. `None` outside a git repository.
///
/// It changes whenever tracked content is committed, edited or created, which
/// is exactly when a recorded test/build result stops being evidence.
pub fn tree_hash(root: &Path) -> Option<String> {
    let head = git(root, &["rev-parse", "--verify", "-q", "HEAD"])
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_else(|| "no-head".into());
    // Confirm we are inside a work tree at all.
    git(root, &["rev-parse", "--is-inside-work-tree"])?;
    let status = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let mut acc = String::new();
    acc.push_str(&head);
    let mut parts = status.split(|b| *b == 0).filter(|p| !p.is_empty());
    let mut n = 0;
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let code = &entry[..2];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if code[0] == b'R' || code[0] == b'C' {
            parts.next(); // original path of a rename/copy
        }
        n += 1;
        if n > 5000 {
            acc.push_str("|overflow");
            break;
        }
        let meta = std::fs::metadata(root.join(&path))
            .map(|m| {
                let mt = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}:{}", m.len(), mt)
            })
            .unwrap_or_else(|_| "gone".into());
        acc.push_str(&format!(
            "|{}:{}:{}",
            String::from_utf8_lossy(code),
            path,
            meta
        ));
    }
    Some(sha256_hex(acc.as_bytes())[..16].to_string())
}
