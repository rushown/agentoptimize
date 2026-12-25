use anyhow::Result;

fn pct(a: u64, b: u64) -> String {
    if b == 0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * (1.0 - a as f64 / b as f64))
    }
}

fn k(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=9_999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

pub fn run(json: bool, days: Option<u32>) -> Result<()> {
    let db = ao_core::db::open_for_reading()?;
    let since = days
        .map(|d| ao_core::now_secs() - i64::from(d) * 86_400)
        .unwrap_or(0);
    let mut s = ao_core::ledger::summary(&db, since)?;
    // Commands that ran inside an agent's sandbox are recorded separately.
    if let Ok(t) =
        ao_core::db::open_spill_for_reading().and_then(|db| ao_core::ledger::summary(&db, since))
    {
        s.commands += t.commands;
        s.command_raw_tokens_est += t.command_raw_tokens_est;
        s.command_out_tokens_est += t.command_out_tokens_est;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(());
    }
    let scope = days
        .map(|d| format!("last {d} days"))
        .unwrap_or_else(|| "all time".into());
    println!("ao gain — {scope}\n");
    println!("Command output filtering (hook)");
    println!("  commands filtered   {}", s.commands);
    println!(
        "  tokens (est.)       {} -> {}  ({} less)",
        k(s.command_raw_tokens_est),
        k(s.command_out_tokens_est),
        pct(s.command_out_tokens_est, s.command_raw_tokens_est)
    );
    println!("\nAPI traffic (proxy) — usage as reported by the provider");
    println!("  requests            {}", s.requests);
    println!(
        "  input / output      {} / {}",
        k(s.input_tokens),
        k(s.output_tokens)
    );
    println!(
        "  cache read / write  {} / {}   hit ratio {:.1}%",
        k(s.cache_read_tokens),
        k(s.cache_write_tokens),
        s.cache_hit_ratio * 100.0
    );
    println!("  routed elsewhere    {}", s.routed_requests);
    println!("\nProxy edits (estimates, ~4 bytes/token)");
    println!(
        "  tool output trimmed {} tokens (each block counted once)",
        k(s.tool_result_saved_tokens_est)
    );
    println!(
        "  re-sends avoided    {} tokens (same blocks on later requests; mostly cache-read price)",
        k(s.tool_result_resend_avoided_tokens_est)
    );
    println!(
        "  guidelines+memory   {} tokens added (summed over requests; mostly cache-read price)",
        k(s.injected_tokens_est)
    );
    match s.cost_usd {
        Some(c) => {
            println!("\nCost (models with a configured price)");
            println!("  spent               ${c:.4}");
            if let Some(e) = s.edits_saved_usd {
                let sign = if e < 0.0 { "-" } else { "" };
                println!(
                    "  net of proxy edits  {sign}${:.4}  (estimate: trimming minus injected text, cache-aware)",
                    e.abs()
                );
            }
            if let Some(r) = s.routing_saved_usd {
                println!("  saved by routing    ${r:.4}  (vs. the originally requested model)");
            }
        }
        None => println!(
            "\nCost: no prices configured — add [pricing.<model>] to ao.toml to see dollars."
        ),
    }
    Ok(())
}
