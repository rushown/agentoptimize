use crate::config::{Config, Price};

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    pub fn merge_max(&mut self, other: Usage) {
        self.input = self.input.max(other.input);
        self.output = self.output.max(other.output);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_write = self.cache_write.max(other.cache_write);
    }
}

fn find_price<'a>(cfg: &'a Config, model: &str) -> Option<&'a Price> {
    let m = model.to_lowercase();
    cfg.pricing
        .iter()
        .filter(|(k, _)| m.contains(&k.to_lowercase()))
        .max_by_key(|(k, _)| k.len())
        .map(|(_, p)| p)
}

/// USD cost for `usage` on `model`, or `None` when no price is configured.
pub fn cost(cfg: &Config, model: &str, u: Usage) -> Option<f64> {
    let p = find_price(cfg, model)?;
    Some(
        (u.input as f64 * p.input
            + u.output as f64 * p.output
            + u.cache_read as f64 * p.cache_read
            + u.cache_write as f64 * p.cache_write)
            / 1_000_000.0,
    )
}

/// Estimated USD effect of the proxy's own edits on one request (negative when
/// what it injected cost more than what it trimmed).
///
/// Text sent for the first time would have been billed as fresh input (or a
/// cache write). Text re-sent on later turns, and the injected blocks, are
/// billed at the cache-read rate whenever the request hit the cache.
pub fn edits_saved(
    cfg: &Config,
    model: &str,
    u: Usage,
    saved_new: u64,
    saved_resent: u64,
    added: u64,
) -> Option<f64> {
    let p = find_price(cfg, model)?;
    let fresh = if u.cache_write > 0 {
        p.cache_write
    } else {
        p.input
    };
    let resent = if u.cache_read > 0 {
        p.cache_read
    } else {
        fresh
    };
    Some((saved_new as f64 * fresh + (saved_resent as f64 - added as f64) * resent) / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_are_priced_by_how_the_request_was_cached() {
        let cfg: Config = toml::from_str(
            "[pricing.m]\ninput=10.0\noutput=1.0\ncache_read=1.0\ncache_write=12.0\n",
        )
        .unwrap();
        let cached = Usage {
            cache_read: 5,
            cache_write: 5,
            ..Default::default()
        };
        let m = 1_000_000;
        assert_eq!(edits_saved(&cfg, "m", cached, m, 2 * m, m), Some(13.0));
        assert_eq!(edits_saved(&cfg, "m", cached, 0, 0, m), Some(-1.0));
        let uncached = Usage::default();
        assert_eq!(edits_saved(&cfg, "m", uncached, m, 2 * m, m), Some(20.0));
        assert_eq!(edits_saved(&cfg, "x", cached, m, 0, 0), None);
    }

    #[test]
    fn longest_key_wins_and_none_without_price() {
        let cfg: Config = toml::from_str(
            "[pricing.sonnet]\ninput=3.0\noutput=15.0\n[pricing.\"sonnet-x\"]\ninput=1.0\noutput=2.0\n",
        )
        .unwrap();
        let u = Usage {
            input: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        assert_eq!(cost(&cfg, "claude-sonnet-x-1", u), Some(3.0));
        assert_eq!(cost(&cfg, "claude-sonnet-1", u), Some(18.0));
        assert_eq!(cost(&cfg, "other", u), None);
    }
}
