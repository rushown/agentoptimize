//! TOML-driven output filters (see `filters/builtin.toml` for the format).

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use crate::text;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawFile {
    filters: BTreeMap<String, RawFilter>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawFilter {
    match_command: String,
    replace: Vec<RawReplace>,
    match_output: Vec<RawMatch>,
    strip_lines_matching: Vec<String>,
    keep_lines_matching: Vec<String>,
    truncate_lines_at: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    max_lines: Option<usize>,
    on_empty: Option<String>,
}

#[derive(Deserialize)]
struct RawReplace {
    pattern: String,
    with: String,
}

#[derive(Deserialize)]
struct RawMatch {
    pattern: String,
    message: String,
    unless: Option<String>,
}

pub struct Filter {
    pub name: String,
    command: Regex,
    raw: RawFilter,
    /// Compiled on first use: the hook only needs `command`, and compiling every
    /// filter's patterns would dominate its run time.
    patterns: OnceLock<Patterns>,
}

struct Patterns {
    replace: Vec<(Regex, String)>,
    short_circuit: Vec<(Regex, String, Option<Regex>)>,
    strip: Option<Regex>,
    keep: Option<Regex>,
}

fn join_alternation(parts: &[String]) -> Result<Option<Regex>> {
    if parts.is_empty() {
        return Ok(None);
    }
    for p in parts {
        Regex::new(p).with_context(|| format!("invalid pattern {p:?}"))?;
    }
    let joined = parts
        .iter()
        .map(|p| format!("(?:{p})"))
        .collect::<Vec<_>>()
        .join("|");
    Ok(Some(Regex::new(&joined)?))
}

impl Patterns {
    fn compile(name: &str, r: &RawFilter) -> Result<Self> {
        if !r.strip_lines_matching.is_empty() && !r.keep_lines_matching.is_empty() {
            bail!("filter '{name}': strip_lines_matching and keep_lines_matching are mutually exclusive");
        }
        let ctx = || format!("filter '{name}'");
        Ok(Self {
            replace: r
                .replace
                .iter()
                .map(|x| Ok((Regex::new(&x.pattern)?, x.with.clone())))
                .collect::<Result<_>>()
                .with_context(ctx)?,
            short_circuit: r
                .match_output
                .iter()
                .map(|m| {
                    Ok((
                        Regex::new(&m.pattern)?,
                        m.message.clone(),
                        m.unless.as_deref().map(Regex::new).transpose()?,
                    ))
                })
                .collect::<Result<_>>()
                .with_context(ctx)?,
            strip: join_alternation(&r.strip_lines_matching).with_context(ctx)?,
            keep: join_alternation(&r.keep_lines_matching).with_context(ctx)?,
        })
    }
}

impl Filter {
    fn new(name: &str, raw: RawFilter) -> Result<Self> {
        Ok(Self {
            name: name.to_string(),
            command: Regex::new(&raw.match_command).with_context(|| format!("filter '{name}'"))?,
            raw,
            patterns: OnceLock::new(),
        })
    }

    fn patterns(&self) -> &Patterns {
        self.patterns.get_or_init(|| {
            // User filters were compiled when loaded; built-ins are covered by a test.
            Patterns::compile(&self.name, &self.raw).expect("validated filter")
        })
    }

    /// Apply the filter. Returns the text and whether lines were omitted.
    pub fn apply(&self, input: &str, exit_code: i32) -> (String, bool) {
        let failed = exit_code != 0;
        let p = self.patterns();
        let line_cap = self.raw.truncate_lines_at.unwrap_or(usize::MAX / 16);
        let mut s = input.to_string();
        for (re, with) in &p.replace {
            s = re.replace_all(&s, with.as_str()).into_owned();
        }
        if !failed {
            for (re, msg, unless) in &p.short_circuit {
                if re.is_match(&s) && !unless.as_ref().is_some_and(|u| u.is_match(&s)) {
                    return (msg.clone(), false);
                }
            }
        }
        let mut lines: Vec<&str> = s.split('\n').collect();
        if let Some(re) = &p.strip {
            lines.retain(|l| !re.is_match(l));
        }
        if let Some(re) = &p.keep {
            lines.retain(|l| re.is_match(l));
        }
        let mut body = lines.join("\n");
        let mult = if failed { 3 } else { 1 };
        // A shortened line is lost text too, so the original must be kept.
        let mut omitted = body.split('\n').any(|l| l.chars().count() > line_cap);
        if let (Some(h), Some(t)) = (self.raw.head_lines, self.raw.tail_lines) {
            let (o, n) = text::head_tail(&body, h * mult, t * mult, line_cap);
            body = o;
            omitted |= n > 0;
        } else if let Some(t) = self.raw.tail_lines {
            let (o, n) = text::head_tail(&body, 0, t * mult, line_cap);
            body = o;
            omitted |= n > 0;
        } else if let Some(h) = self.raw.head_lines {
            let (o, n) = text::head_tail(&body, h * mult, 0, line_cap);
            body = o;
            omitted |= n > 0;
        } else if line_cap < usize::MAX / 16 {
            body = body
                .split('\n')
                .map(|l| text::truncate_line(l, line_cap))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if let Some(max) = self.raw.max_lines {
            let max = max * mult;
            let n = body.split('\n').count();
            if n > max {
                let (o, k) = text::head_tail(&body, max * 2 / 3, max / 3, line_cap);
                body = o;
                omitted |= k > 0;
            }
        }
        if body.trim().is_empty() {
            if let Some(msg) = &self.raw.on_empty {
                return (msg.clone(), false);
            }
        }
        (body, omitted)
    }
}

pub struct FilterSet {
    filters: Vec<Filter>,
}

const BUILTIN: &str = include_str!("../filters/builtin.toml");

fn segment_splitter() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"&&|\|\||;").unwrap())
}

fn env_prefix() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)+").unwrap())
}

impl FilterSet {
    pub fn parse(src: &str) -> Result<Vec<Filter>> {
        let filters = Self::parse_lazy(src)?;
        for f in &filters {
            let p = Patterns::compile(&f.name, &f.raw)?;
            let _ = f.patterns.set(p);
        }
        Ok(filters)
    }

    /// Like `parse`, but leaves output patterns unchecked until first used.
    fn parse_lazy(src: &str) -> Result<Vec<Filter>> {
        let raw: RawFile = toml::from_str(src)?;
        raw.filters
            .into_iter()
            .map(|(n, r)| Filter::new(&n, r))
            .collect()
    }

    /// Built-ins plus the user's `filters.toml` (user filters win). A broken
    /// user file never breaks the run; it is reported and skipped.
    pub fn load() -> Self {
        let mut filters = Vec::new();
        let user = ao_core::paths::config_path().with_file_name("filters.toml");
        if let Ok(src) = std::fs::read_to_string(&user) {
            match Self::parse(&src) {
                Ok(f) => filters.extend(f),
                Err(e) => eprintln!("ao: ignoring {}: {e:#}", user.display()),
            }
        }
        filters.extend(Self::parse_lazy(BUILTIN).expect("built-in filters are valid"));
        Self { filters }
    }

    pub fn builtin_only() -> Self {
        Self {
            filters: Self::parse_lazy(BUILTIN).expect("built-in filters are valid"),
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.filters.iter().map(|f| f.name.as_str()).collect()
    }

    /// Find the filter for a shell command. For `a && b` the *last* matching
    /// segment decides, since it normally produces the bulk of the output.
    pub fn find(&self, command: &str) -> Option<&Filter> {
        let segs: Vec<&str> = segment_splitter().split(command).collect();
        for seg in segs.into_iter().rev() {
            let seg = seg.trim();
            let seg = env_prefix().replace(seg, "");
            if let Some(f) = self.filters.iter().find(|f| f.command.is_match(&seg)) {
                return Some(f);
            }
        }
        None
    }

    /// Whether the hook may safely wrap `command` in `ao run`.
    ///
    /// Deliberately conservative: only plain finite commands that a filter
    /// knows. Anything that could change shell state, stream interactively or
    /// whose output is piped/redirected is left alone.
    pub fn should_filter(&self, command: &str) -> bool {
        let c = command.trim();
        if c.is_empty() || c.starts_with("ao ") || c.contains("ao run") {
            return false;
        }
        if c.contains(['|', '>', '<', '\n', '`', '$']) || c.replace("&&", "").contains('&') {
            return false;
        }
        for seg in segment_splitter().split(c) {
            let first = seg.split_whitespace().next().unwrap_or("");
            if matches!(
                first,
                "cd" | "export"
                    | "source"
                    | "."
                    | "pushd"
                    | "popd"
                    | "unset"
                    | "alias"
                    | "set"
                    | "exec"
                    | "eval"
            ) {
                return false;
            }
        }
        self.find(c).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_compile() {
        assert!(FilterSet::parse(BUILTIN).unwrap().len() >= 15);
    }

    #[test]
    fn strip_and_keep_are_exclusive() {
        let src = "[filters.x]\nmatch_command='^x'\nstrip_lines_matching=['a']\nkeep_lines_matching=['b']\n";
        assert!(FilterSet::parse(src).is_err());
    }

    #[test]
    fn finds_last_segment_and_env_prefix() {
        let set = FilterSet::builtin_only();
        assert_eq!(
            set.find("echo hi && RUST_LOG=x cargo test -q")
                .unwrap()
                .name,
            "cargo"
        );
        assert!(set.find("echo hello").is_none());
    }

    #[test]
    fn wrap_rules_are_conservative() {
        let set = FilterSet::builtin_only();
        assert!(set.should_filter("cargo test"));
        assert!(set.should_filter("git status && cargo build"));
        assert!(!set.should_filter("cargo test | tee out.txt"));
        assert!(!set.should_filter("cargo test > out.txt"));
        assert!(!set.should_filter("cd sub && cargo test"));
        assert!(!set.should_filter("cargo run &"));
        assert!(!set.should_filter("ao run -c 'cargo test'"));
        assert!(!set.should_filter("echo hi"));
        assert!(!set.should_filter("cargo test $(whoami)"));
    }

    #[test]
    fn cargo_filter_drops_noise_but_keeps_failures() {
        let set = FilterSet::builtin_only();
        let f = set.find("cargo test").unwrap();
        let out = "   Compiling foo v0.1.0\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n    b\ntest result: FAILED. 1 passed; 1 failed";
        let (s, _) = f.apply(out, 101);
        assert!(!s.contains("Compiling"));
        assert!(!s.contains("a ... ok"));
        assert!(s.contains("b ... FAILED"));
        assert!(s.contains("test result: FAILED"));
    }

    #[test]
    fn short_circuit_only_on_success() {
        let src = "[filters.x]\nmatch_command='^x'\n[[filters.x.match_output]]\npattern='all good'\nmessage='ok'\n";
        let f = &FilterSet::parse(src).unwrap()[0];
        assert_eq!(f.apply("all good here", 0).0, "ok");
        assert_eq!(f.apply("all good here", 1).0, "all good here");
    }

    #[test]
    fn shortened_lines_count_as_omitted() {
        let set = FilterSet::builtin_only();
        let diff = format!("+{}", "x".repeat(1000));
        assert!(set.find("git diff").unwrap().apply(&diff, 0).1);
        assert!(!set.find("git diff").unwrap().apply("+short", 0).1);
    }

    #[test]
    fn curl_drops_progress_but_keeps_rows_of_numbers() {
        let set = FilterSet::builtin_only();
        let meter =
            "100  1256  100  1256    0     0   5000      0 --:--:-- --:--:-- --:--:--  5000";
        let data = "1 2 3 4 5";
        let (s, _) = set
            .find("curl x")
            .unwrap()
            .apply(&format!("{meter}\n{data}"), 0);
        assert_eq!(s, data);
    }

    #[test]
    fn max_lines_caps_and_reports_omission() {
        let f = &FilterSet::parse("[filters.x]\nmatch_command='^x'\nmax_lines=10\n").unwrap()[0];
        let big: String = (0..500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (s, omitted) = f.apply(&big, 0);
        assert!(omitted);
        assert!(s.split('\n').count() < 20);
        assert!(s.contains("line 0") && s.contains("line 499"));
    }
}
