//! Which browser rssa says it is.
//!
//! # Why this exists
//!
//! A great many publishers reject an unrecognised `User-Agent` outright — a
//! 403 to anything that is not a browser, before robots.txt is even consulted.
//! For a reader that fetches public articles on a schedule that is the
//! difference between a source working and a source failing on every poll for
//! ever, and no amount of politeness elsewhere fixes it.
//!
//! # What it deliberately does not change
//!
//! **robots.txt still matches on rssa's own name.** The configured
//! `user_agent` is used for two different things in this codebase: the header
//! on a request, and the token `texting_robots` matches groups against. Only
//! the first rotates. So a publisher who writes a `User-agent: rssa` group
//! still gets it obeyed, and everyone else's `*` group applies as before —
//! rotation changes what a server is told, never which rules are followed.
//!
//! That asymmetry is the whole ethical content of this module, and it is worth
//! being plain about: presenting as a browser while obeying bot rules is more
//! conservative than the reverse, but it is still a publisher being told
//! something that is not strictly true. It is off by default for that reason.
//!
//! # Sticky per host, not random per request
//!
//! Rotation is per HOST and stable, not per request. Three different browsers
//! arriving from one address inside a second is a far stranger thing to see in
//! a log than one browser that keeps coming back, so per-request randomness is
//! *more* conspicuous, not less — and it makes a failure impossible to
//! reproduce, because the request that got the 403 was the only one that would
//! have.
//!
//! Derived from the host rather than stored, so it needs no state, no lock on
//! the fetch path, and no RNG — and a test can assert the same host gets the
//! same answer.
//!
//! # These rot
//!
//! A fixed list ages into a fingerprint: a Chrome version three years out of
//! date identifies a crawler as surely as `rssa/0.1` does, while being less
//! honest about it. Treat the shipped list as something to refresh, not as a
//! constant — and prefer configuring `http.user_agents` over relying on it.

/// A small spread of real desktop and mobile browsers.
///
/// Small on purpose. A pool of five hundred is not more convincing than a pool
/// of eight — no publisher is counting — and a long list is a long list to keep
/// current, which is the only property that actually matters here.
pub const SHIPPED: &[&str] = &[
    // Chrome, Windows and macOS — between them the majority of real traffic.
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
    // Firefox.
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:133.0) Gecko/20100101 Firefox/133.0",
    // Safari.
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Safari/605.1.15",
    // Edge.
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0",
    // Mobile, because some publishers serve a different and often much smaller
    // page to one — which is cheaper for them and for us.
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Mobile/15E148 Safari/604.1",
    "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Mobile Safari/536.36",
];

/// The pool a client picks from.
#[derive(Debug, Clone)]
pub struct UserAgents {
    /// What rssa calls itself when it is not pretending — and always the
    /// robots.txt token, whatever else is sent.
    declared: String,
    pool: Vec<String>,
}

impl UserAgents {
    /// `pool` empty means no rotation: every request carries `declared`, which
    /// is the default and the honest behaviour.
    pub fn new(declared: impl Into<String>, pool: Vec<String>) -> Self {
        Self {
            declared: declared.into(),
            pool,
        }
    }

    /// The shipped browsers, for an operator who asked for rotation without
    /// naming strings.
    pub fn shipped(declared: impl Into<String>) -> Self {
        Self::new(declared, SHIPPED.iter().map(|s| s.to_string()).collect())
    }

    pub fn rotates(&self) -> bool {
        !self.pool.is_empty()
    }

    /// What rssa calls itself. **Always** the robots.txt matching token.
    pub fn declared(&self) -> &str {
        &self.declared
    }

    /// The header for a request to this host.
    ///
    /// Stable for a host: the same site sees one browser, visit after visit.
    pub fn for_host(&self, host: &str) -> &str {
        if self.pool.is_empty() {
            return &self.declared;
        }
        // A hash rather than a counter, so there is no shared state on the
        // fetch path and no lock — and so the choice is reproducible, which a
        // counter's would not be.
        let hash = blake3::hash(host.to_ascii_lowercase().as_bytes());
        let bucket = u64::from_le_bytes(
            hash.as_bytes()[..8]
                .try_into()
                .expect("blake3 gives 32 bytes"),
        );
        &self.pool[(bucket % self.pool.len() as u64) as usize]
    }

    /// The header for a URL, or the declared name when it has no host.
    pub fn for_url(&self, url: &url::Url) -> &str {
        match url.host_str() {
            Some(host) => self.for_host(host),
            None => &self.declared,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> UserAgents {
        UserAgents::shipped("rssa/test")
    }

    #[test]
    fn one_host_always_gets_the_same_browser() {
        // The property that makes this less conspicuous than per-request
        // randomness, not more: a site sees one browser coming back, rather
        // than three different ones inside a second.
        let agents = pool();
        let first = agents.for_host("example.com").to_string();
        for _ in 0..10 {
            assert_eq!(agents.for_host("example.com"), first);
        }
    }

    #[test]
    fn the_host_is_matched_case_insensitively() {
        let agents = pool();
        assert_eq!(
            agents.for_host("Example.COM"),
            agents.for_host("example.com")
        );
    }

    #[test]
    fn different_hosts_do_not_all_get_the_same_one() {
        // A pool that collapsed to one entry would pass every other test here
        // and rotate nothing.
        let agents = pool();
        let hosts = [
            "bbc.co.uk",
            "npr.org",
            "reuters.com",
            "lemonde.fr",
            "spiegel.de",
            "asahi.com",
            "elpais.com",
            "globo.com",
        ];
        let distinct: std::collections::HashSet<&str> =
            hosts.iter().map(|h| agents.for_host(h)).collect();
        assert!(
            distinct.len() > 1,
            "every host got the same agent: {distinct:?}"
        );
    }

    #[test]
    fn an_empty_pool_is_no_rotation_at_all() {
        // The default, and the honest one.
        let agents = UserAgents::new("rssa/0.1", Vec::new());
        assert!(!agents.rotates());
        assert_eq!(agents.for_host("example.com"), "rssa/0.1");
    }

    #[test]
    fn the_declared_name_is_never_replaced_by_rotation() {
        // robots.txt matches on this. Rotation changes what a server is TOLD,
        // never which rules are followed — a publisher who writes a
        // `User-agent: rssa` group still gets it obeyed.
        let agents = pool();
        assert_eq!(agents.declared(), "rssa/test");
        assert_ne!(agents.for_host("example.com"), agents.declared());
    }

    #[test]
    fn every_shipped_agent_is_a_plausible_browser() {
        // A malformed entry would be sent verbatim and is exactly the kind of
        // thing that reads fine in a diff.
        for agent in SHIPPED {
            assert!(agent.starts_with("Mozilla/5.0 ("), "{agent}");
            assert!(agent.len() > 40, "{agent}");
            assert!(!agent.contains('\n') && !agent.contains('\r'), "{agent}");
        }
    }
}
