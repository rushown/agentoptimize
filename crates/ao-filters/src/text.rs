//! Pure text normalisation. Every function here is a deterministic function of
//! its input alone: the proxy relies on that so repeated turns produce
//! byte-identical output and the provider's prompt cache keeps hitting.

use regex::Regex;
use std::sync::OnceLock;

fn ansi_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
            .unwrap()
    })
}

pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    ansi_re().replace_all(s, "").into_owned()
}

/// Progress bars redraw a line with `\r`; keep only the final state.
pub fn collapse_cr(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for (i, line) in s.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = line.trim_end_matches('\r');
        if let Some(seg) = line.rsplit('\r').find(|seg| !seg.is_empty()) {
            out.push_str(seg);
        }
    }
    out
}

/// Collapse runs of 3+ identical non-empty lines into `line  [×N]`.
pub fn dedup_lines(s: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut lines = s.split('\n').peekable();
    while let Some(line) = lines.next() {
        let mut n = 1usize;
        while !line.is_empty() && lines.peek() == Some(&line) {
            lines.next();
            n += 1;
        }
        if n >= 3 {
            out.push(format!("{line}  [×{n}]"));
        } else {
            for _ in 0..n {
                out.push(line.to_string());
            }
        }
    }
    out.join("\n")
}

/// Normalisation applied to every tool result: invisible noise only.
pub fn normalize(s: &str) -> String {
    dedup_lines(&collapse_cr(&strip_ansi(s)))
}

/// Cut a single line to `max` chars (char-boundary safe).
pub fn truncate_line(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let cut: String = line.chars().take(max).collect();
    format!("{cut}…")
}

fn important_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)\b(error|errors|fail|failed|failure|failures|fatal|panic|panicked|exception|traceback|assertion|segfault|denied|abort(ed)?)\b|✗|✘|❌").unwrap()
    })
}

/// Max error-like lines rescued from an omitted region.
const KEEP_IMPORTANT: usize = 40;

/// Keep `head` first and `tail` last lines. Error/failure-looking lines from
/// the omitted middle are kept (up to a cap) so a failure buried in a huge log
/// is never silently dropped. Returns the text and how many lines were
/// omitted. When the text has few lines but is enormous (minified JSON,
/// one-line logs) falls back to a character window.
pub fn head_tail(text: &str, head: usize, tail: usize, line_cap: usize) -> (String, usize) {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > head + tail + 1 {
        let middle = &lines[head..lines.len() - tail];
        let kept: Vec<&str> = middle
            .iter()
            .copied()
            .filter(|l| important_re().is_match(l))
            .take(KEEP_IMPORTANT)
            .collect();
        let omitted = middle.len() - kept.len();
        let mut out: Vec<String> = lines[..head]
            .iter()
            .map(|l| truncate_line(l, line_cap))
            .collect();
        if kept.is_empty() {
            out.push(format!("[… {omitted} lines omitted …]"));
        } else {
            out.push(format!(
                "[… {omitted} lines omitted; {} error/fail lines from that region kept below …]",
                kept.len()
            ));
            out.extend(kept.iter().map(|l| truncate_line(l, line_cap)));
            out.push("[… end of kept lines …]".to_string());
        }
        out.extend(
            lines[lines.len() - tail..]
                .iter()
                .map(|l| truncate_line(l, line_cap)),
        );
        return (out.join("\n"), omitted.max(1));
    }
    let total: usize = text.len();
    let window = line_cap * 8;
    if total > window * 2 {
        let start: String = text.chars().take(window).collect();
        let end: String = {
            let n = text.chars().count();
            text.chars().skip(n.saturating_sub(window / 2)).collect()
        };
        return (
            format!(
                "{start}\n[… {} chars omitted …]\n{end}",
                total - window - window / 2
            ),
            1,
        );
    }
    (
        lines
            .iter()
            .map(|l| truncate_line(l, line_cap))
            .collect::<Vec<_>>()
            .join("\n"),
        0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_and_osc_removed() {
        assert_eq!(
            strip_ansi("\x1b[31mred\x1b[0m \x1b]0;title\x07ok"),
            "red ok"
        );
    }

    #[test]
    fn carriage_return_progress_collapses() {
        assert_eq!(collapse_cr("10%\r50%\r100%\ndone"), "100%\ndone");
        assert_eq!(collapse_cr("a\r\nb"), "a\nb");
    }

    #[test]
    fn dedup_only_three_or_more() {
        assert_eq!(dedup_lines("a\na\nb"), "a\na\nb");
        assert_eq!(dedup_lines("a\na\na\na\nb"), "a  [×4]\nb");
        assert_eq!(dedup_lines("\n\n\n\nx"), "\n\n\n\nx");
    }

    #[test]
    fn normalize_is_idempotent() {
        let s = "\x1b[1mhi\x1b[0m\nx\nx\nx\nx\n10%\r100%";
        let once = normalize(s);
        assert_eq!(normalize(&once), once);
    }

    #[test]
    fn head_tail_keeps_ends() {
        let t: String = (0..100)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (o, n) = head_tail(&t, 3, 2, 100);
        assert_eq!(n, 95);
        assert!(o.starts_with("l0\nl1\nl2\n[… 95 lines"));
        assert!(o.ends_with("l98\nl99"));
    }

    #[test]
    fn failure_buried_in_the_middle_is_kept() {
        let t: String = (0..2000)
            .map(|i| {
                if i == 1234 {
                    "FAIL: test_1234 expected 5 got 4".to_string()
                } else {
                    format!("test_{i} ... ok")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (o, n) = head_tail(&t, 10, 10, 200);
        assert!(o.contains("FAIL: test_1234 expected 5 got 4"));
        assert!(o.contains("1 error/fail lines"));
        assert!(n > 1900 && o.lines().count() < 40);
    }

    #[test]
    fn important_lines_are_capped() {
        let t: String = (0..5000)
            .map(|i| format!("error number {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (o, _) = head_tail(&t, 5, 5, 200);
        assert!(o.lines().count() < 70, "{}", o.lines().count());
    }

    #[test]
    fn head_tail_handles_single_giant_line() {
        let t = "x".repeat(100_000);
        let (o, n) = head_tail(&t, 5, 5, 100);
        assert_eq!(n, 1);
        assert!(o.len() < 3000);
    }

    #[test]
    fn multibyte_truncation_is_safe() {
        assert_eq!(truncate_line("ééééé", 3), "ééé…");
    }
}
