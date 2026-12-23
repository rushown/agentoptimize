mod doctor;
mod gain;
mod hook;
mod init;
mod launch;
mod perms;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ao", version, about = "Cost optimizer for AI coding agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the local API proxy.
    Proxy {
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run a shell command and filter its output (used by the hook).
    Run {
        #[arg(short = 'c', long)]
        command: String,
    },
    /// Claude Code hook entry points (read JSON on stdin).
    Hook {
        #[arg(value_enum)]
        which: hook::Kind,
    },
    /// Install (or remove) the Claude Code hooks.
    Init {
        /// Settings file to edit (default: ~/.claude/settings.json).
        #[arg(long)]
        settings: Option<PathBuf>,
        #[arg(long)]
        uninstall: bool,
    },
    /// Show measured usage and estimated savings.
    Gain {
        #[arg(long)]
        json: bool,
        /// Only the last N days.
        #[arg(long)]
        days: Option<u32>,
    },
    /// Print stored original output by id.
    Show {
        id: String,
        /// Only lines A-B (1-based), A- or A. Applied before --grep.
        #[arg(long)]
        lines: Option<String>,
        #[arg(long)]
        grep: Option<String>,
    },
    /// Save a fact, optionally bound to a file's current content.
    Remember {
        text: String,
        #[arg(long)]
        file: Option<String>,
    },
    /// Inspect and manage project memory.
    Memory {
        #[command(subcommand)]
        sub: MemCmd,
    },
    /// Inspect output filters.
    Filter {
        #[command(subcommand)]
        sub: FilterCmd,
    },
    /// Check the installation.
    Doctor,
    /// Exit 0 if the proxy answers (for container health checks).
    Health {
        #[arg(long)]
        addr: Option<String>,
    },
    /// Start Claude Code through the proxy (starting the proxy if needed).
    Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MemCmd {
    /// (Re)build the repo map for the current project.
    Index,
    /// List facts with their current verification status.
    List,
    /// Full-text search saved facts.
    Search { query: String },
    /// Look up a symbol in the repo map.
    Symbol { name: String },
    /// Delete a fact by id.
    Forget { id: i64 },
    /// Print the block that would be injected into the prompt.
    Render,
    /// Dependency diagram of the project (Mermaid).
    Graph {
        /// Collapse to directories above this many nodes.
        #[arg(long, default_value_t = 60)]
        max_nodes: usize,
    },
    /// Files FILE imports directly.
    Deps { file: String },
    /// Files affected if FILE changes (transitive dependents): what to re-check and test.
    Impact {
        file: String,
        #[arg(long, default_value_t = 2)]
        depth: u32,
    },
}

#[derive(Subcommand)]
enum FilterCmd {
    /// List active filters.
    List,
    /// Filter stdin as if it were the output of COMMAND.
    Test {
        command: String,
        #[arg(long, default_value_t = 0)]
        exit_code: i32,
    },
}

/// Keeps one query from flooding the agent's context.
const IMPACT_CAP: usize = 40;

fn rel_to(root: &std::path::Path, file: &str) -> String {
    let p = std::path::Path::new(file);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    abs.canonicalize()
        .ok()
        .and_then(|a| {
            a.strip_prefix(root)
                .ok()
                .map(|r| r.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| file.to_string())
}

fn is_test_path(p: &str) -> bool {
    let l = p.to_lowercase();
    l.contains("/tests/")
        || l.contains("/test/")
        || l.starts_with("tests/")
        || l.contains("_test.")
        || l.contains(".test.")
        || l.contains(".spec.")
        || l.rsplit('/').next().is_some_and(|f| f.starts_with("test_"))
}

fn project() -> PathBuf {
    ao_core::paths::project_root(&std::env::current_dir().unwrap_or_default())
}

fn main() {
    let code = match real_main() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ao: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    // Rust ignores SIGPIPE, which turns `ao show <id> | head` into a panic. The
    // proxy keeps that default: a client hanging up must not kill it.
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Proxy { .. }) {
        // SAFETY: restores the default disposition before any thread starts.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match cli.cmd {
        Cmd::Run { command } => Ok(ao_filters::runner::run(&command)?.exit_code),
        Cmd::Hook { which } => {
            hook::run(which);
            Ok(0)
        }
        Cmd::Proxy { bind, config } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .init();
            let path = config.unwrap_or_else(ao_core::paths::config_path);
            let mut cfg = ao_core::Config::load(&path)?;
            if let Some(b) = bind {
                cfg.server.bind = b;
            }
            let db = ao_core::db::open()?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(ao_proxy::serve(cfg, db))?;
            Ok(0)
        }
        Cmd::Init {
            settings,
            uninstall,
        } => {
            init::run(settings, uninstall)?;
            Ok(0)
        }
        Cmd::Gain { json, days } => {
            gain::run(json, days)?;
            Ok(0)
        }
        Cmd::Show { id, lines, grep } => {
            let db = ao_core::db::open()?;
            let text = ao_core::blobs::get(&db, &id)?.with_context(|| {
                format!("no stored output with id {id} (expired or never stored)")
            })?;
            let text = match lines {
                Some(r) => ao_proxy::server::line_range(&text, &r)?,
                None => text,
            };
            match grep {
                Some(p) => println!("{}", ao_proxy::server::grep_text(&text, &p)),
                None => print!("{text}"),
            }
            Ok(0)
        }
        Cmd::Remember { text, file } => {
            let db = ao_core::db::open()?;
            let root = project();
            let id = ao_memory::remember(&db, &root, &text, file.as_deref())?;
            println!("saved fact #{id} for {}", root.display());
            if file.is_none() {
                println!("note: no --file given, so this fact cannot be verified later and will be shown as UNVERIFIED");
            }
            Ok(0)
        }
        Cmd::Memory { sub } => memory(sub),
        Cmd::Filter { sub } => filter(sub),
        Cmd::Doctor => doctor::run(),
        Cmd::Health { addr } => Ok(launch::health(addr)),
        Cmd::Claude { args } => launch::claude(args),
    }
}

fn memory(sub: MemCmd) -> Result<i32> {
    let cfg = ao_core::Config::load_default()?;
    let db = ao_core::db::open()?;
    let root = project();
    match sub {
        MemCmd::Index => {
            let s =
                ao_memory::index_project(&db, &root, cfg.memory.max_files, cfg.memory.max_file_kb)?;
            println!(
                "{}: {} files seen, {} reindexed, {} removed, {} symbols added",
                root.display(),
                s.files_seen,
                s.files_reindexed,
                s.files_removed,
                s.symbols
            );
        }
        MemCmd::List => {
            let facts = ao_memory::list(&db, &root)?;
            if facts.is_empty() {
                println!("no facts for {}", root.display());
            }
            for f in facts {
                let st = match &f.status {
                    ao_memory::Status::Verified => "verified".to_string(),
                    ao_memory::Status::Unsourced => "unsourced".to_string(),
                    ao_memory::Status::Stale(r) => format!("STALE: {r}"),
                };
                println!(
                    "#{:<4} {:<8} [{st}] {}{}",
                    f.id,
                    f.kind,
                    f.text,
                    f.file
                        .as_deref()
                        .map(|p| format!("  ({p})"))
                        .unwrap_or_default()
                );
            }
        }
        MemCmd::Search { query } => {
            for f in ao_memory::search(&db, &root, &query, 10)? {
                println!("#{} {:?} {}", f.id, f.status, f.text);
            }
        }
        MemCmd::Symbol { name } => {
            for h in ao_memory::find_symbols(&db, &root.to_string_lossy(), &name, 30)? {
                println!("{}:{}  {} {}", h.path, h.line, h.kind, h.name);
            }
        }
        MemCmd::Forget { id } => {
            println!(
                "{}",
                if ao_memory::forget(&db, id)? {
                    "deleted"
                } else {
                    "no such fact"
                }
            );
        }
        MemCmd::Graph { max_nodes } => {
            print!(
                "{}",
                ao_memory::graph::mermaid(&db, &root.to_string_lossy(), max_nodes)?
            );
        }
        MemCmd::Deps { file } => {
            let f = rel_to(&root, &file);
            for d in ao_memory::graph::deps(&db, &root.to_string_lossy(), &f)? {
                println!("{d}");
            }
        }
        MemCmd::Impact { file, depth } => {
            let f = rel_to(&root, &file);
            let hits = ao_memory::graph::impact(&db, &root.to_string_lossy(), &f, depth)?;
            if hits.is_empty() {
                println!(
                    "no indexed file depends on {f} (or it is not indexed: run `ao memory index`)"
                );
            }
            for (p, d) in hits.iter().take(IMPACT_CAP) {
                println!("{p}  (distance {d})");
            }
            if hits.len() > IMPACT_CAP {
                println!(
                    "... +{} more (narrow with --depth 1)",
                    hits.len() - IMPACT_CAP
                );
            }
            let tests: Vec<_> = hits.iter().filter(|(p, _)| is_test_path(p)).collect();
            if !tests.is_empty() {
                println!(
                    "\ntests likely affected: {}",
                    tests
                        .iter()
                        .map(|(p, _)| p.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
        }
        MemCmd::Render => {
            match ao_memory::render(&db, &root, cfg.transform.memory_budget_tokens)? {
                Some(b) => println!("{b}"),
                None => println!("(nothing to inject — run `ao memory index`)"),
            }
        }
    }
    Ok(0)
}

fn filter(sub: FilterCmd) -> Result<i32> {
    let set = ao_filters::FilterSet::load();
    match sub {
        FilterCmd::List => {
            for n in set.names() {
                println!("{n}");
            }
        }
        FilterCmd::Test { command, exit_code } => {
            let mut raw = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut raw)?;
            let p = ao_filters::process::process(&set, None, &command, &raw, exit_code);
            print!("{}", p.text);
            eprintln!(
                "\n[filter: {} | {} -> {} bytes]",
                p.filter.as_deref().unwrap_or("generic"),
                p.raw_bytes,
                p.text.len()
            );
        }
    }
    Ok(0)
}
