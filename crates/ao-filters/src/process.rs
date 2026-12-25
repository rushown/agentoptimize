//! The full output pipeline: normalise, filter, cap, and keep the original
//! recoverable whenever anything was dropped.

use crate::{engine::FilterSet, text};
use ao_core::Db;

pub struct Processed {
    pub text: String,
    pub filter: Option<String>,
    pub raw_bytes: usize,
    /// Id under which the complete original output is stored, if truncated.
    pub blob_id: Option<String>,
}

/// Generic cap for commands without a dedicated filter.
const GENERIC_HEAD: usize = 150;
const GENERIC_TAIL: usize = 100;
const GENERIC_LINE_CAP: usize = 600;

pub fn process(
    set: &FilterSet,
    db: Option<&Db>,
    command: &str,
    raw: &str,
    exit_code: i32,
) -> Processed {
    let raw_bytes = raw.len();
    let normalized = text::normalize(raw);
    let filter = set.find(command);
    let (mut out, omitted, name) = match filter {
        Some(f) => {
            let (o, om) = f.apply(&normalized, exit_code);
            (o, om, Some(f.name.clone()))
        }
        None => {
            let (o, n) = text::head_tail(&normalized, GENERIC_HEAD, GENERIC_TAIL, GENERIC_LINE_CAP);
            let long = normalized
                .split('\n')
                .any(|l| l.chars().count() > GENERIC_LINE_CAP);
            (o, n > 0 || long, None)
        }
    };
    // Never make things worse, and never hide a failure behind a smaller blob.
    if out.len() >= raw_bytes && !omitted {
        return Processed {
            text: raw.to_string(),
            filter: name,
            raw_bytes,
            blob_id: None,
        };
    }
    let mut blob_id = None;
    if omitted {
        match db.map(|db| ao_core::blobs::put(db, "command", raw)) {
            Some(Ok(id)) => {
                out.push_str(&format!(
                    "\n[ao: output truncated — full text: `ao show {id}` (part: `--lines A-B`, search: `--grep PATTERN`)]"
                ));
                blob_id = Some(id);
            }
            // Nowhere to keep the original, so cutting would lose it for good.
            _ => out = normalized,
        }
    }
    if out.len() >= raw_bytes + 200 {
        return Processed {
            text: raw.to_string(),
            filter: name,
            raw_bytes,
            blob_id,
        };
    }
    Processed {
        text: out,
        filter: name,
        raw_bytes,
        blob_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        ao_core::db::open_at(std::path::Path::new(":memory:")).unwrap()
    }

    #[test]
    fn small_unfiltered_output_is_untouched() {
        let set = FilterSet::builtin_only();
        let p = process(&set, None, "echo hi", "hello\nworld", 0);
        assert_eq!(p.text, "hello\nworld");
        assert!(p.filter.is_none());
    }

    #[test]
    fn nothing_is_cut_when_the_original_cannot_be_stored() {
        let set = FilterSet::builtin_only();
        let big: String = (0..2000).map(|i| format!("row {i}\n")).collect();
        let p = process(&set, None, "some-tool", &big, 0);
        assert!(p.text.contains("row 1000") && !p.text.contains("[ao:"));
    }

    #[test]
    fn truncation_stores_original_and_points_to_it() {
        let set = FilterSet::builtin_only();
        let db = db();
        let big: String = (0..2000)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let p = process(&set, Some(&db), "some-tool", &big, 0);
        let id = p.blob_id.expect("blob stored");
        assert!(p.text.contains(&format!("ao show {id}")));
        assert!(p.text.len() < big.len() / 3);
        assert_eq!(ao_core::blobs::get(&db, &id).unwrap().unwrap(), big);
    }

    #[test]
    fn filtered_output_is_smaller_and_keeps_errors() {
        let set = FilterSet::builtin_only();
        let mut raw = String::new();
        for i in 0..300 {
            raw.push_str(&format!("   Compiling crate{i} v1.0.0\n"));
        }
        raw.push_str("error[E0308]: mismatched types\n --> src/main.rs:3:5\n");
        let p = process(&set, None, "cargo build", &raw, 101);
        assert!(p.text.contains("E0308"));
        assert!(!p.text.contains("Compiling crate10 "));
        assert!(p.text.len() < raw.len() / 5);
    }
}
