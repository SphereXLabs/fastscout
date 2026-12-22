use std::collections::HashMap;
use std::sync::Arc;

use reqwest::{Client, Url};
use tokio::sync::{Mutex, OnceCell};

use super::limiter::HostLimiter;

const AGENT: &str = "fastscout";
const MAX_BYTES: usize = 500 * 1024;

#[derive(Default)]
pub struct RobotsCache {
    sites: Mutex<HashMap<String, Arc<OnceCell<Rules>>>>,
}

impl RobotsCache {
    pub async fn allows(&self, client: &Client, limiter: &HostLimiter, url: &Url) -> bool {
        let Ok(robots_url) = url.join("/robots.txt") else {
            return false;
        };
        let site = self
            .sites
            .lock()
            .await
            .entry(robots_url.to_string())
            .or_default()
            .clone();
        let rules = site
            .get_or_init(|| async {
                limiter.wait(&robots_url).await;
                load(client, robots_url.clone()).await
            })
            .await;
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        rules.allows(&path)
    }
}

/// RFC 9309: a missing file allows everything, an unreachable one blocks everything.
async fn load(client: &Client, url: Url) -> Rules {
    let Ok(mut response) = client.get(url).send().await else {
        return Rules::block_all();
    };
    if response.status().is_server_error() {
        return Rules::block_all();
    }
    if !response.status().is_success() {
        return Rules::default();
    }
    let mut body = Vec::new();
    while body.len() < MAX_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(_) => return Rules::block_all(),
        }
    }
    body.truncate(MAX_BYTES);
    Rules::parse(&String::from_utf8_lossy(&body))
}

#[derive(Debug, Default)]
struct Rules {
    /// `(is_allow, pattern)`
    rules: Vec<(bool, String)>,
}

impl Rules {
    fn block_all() -> Self {
        Self {
            rules: vec![(false, "/".to_string())],
        }
    }

    /// Keeps the groups that name FastScout, or the `*` groups when none does.
    fn parse(contents: &str) -> Self {
        let mut own = None;
        let mut any = Vec::new();
        let (mut names_us, mut names_all, mut in_rules) = (false, false, false);

        for line in contents.trim_start_matches('\u{feff}').lines() {
            let line = line.split('#').next().unwrap_or_default();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            let allow = match key.trim().to_ascii_lowercase().as_str() {
                "user-agent" => {
                    if in_rules {
                        (names_us, names_all, in_rules) = (false, false, false);
                    }
                    let agent = value.split('/').next().unwrap_or_default().trim();
                    if agent.eq_ignore_ascii_case(AGENT) {
                        names_us = true;
                        own.get_or_insert_with(Vec::new);
                    }
                    names_all |= agent == "*";
                    continue;
                }
                "allow" => true,
                "disallow" => false,
                _ => continue,
            };
            in_rules = true;
            if value.is_empty() {
                continue;
            }
            if names_us {
                own.get_or_insert_with(Vec::new)
                    .push((allow, value.to_string()));
            }
            if names_all {
                any.push((allow, value.to_string()));
            }
        }
        Self {
            rules: own.unwrap_or(any),
        }
    }

    /// The longest matching pattern wins; `Allow` wins a tie.
    fn allows(&self, path: &str) -> bool {
        self.rules
            .iter()
            .filter(|(_, pattern)| matches(pattern, path))
            .max_by_key(|(allow, pattern)| (pattern.len(), *allow))
            .is_none_or(|(allow, _)| *allow)
    }
}

/// Prefix match with `*` wildcards and an optional `$` end anchor.
fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(pattern) => (pattern, true),
        None => (pattern, false),
    };
    let mut parts = pattern.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or_default()) else {
        return false;
    };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return !anchored || rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if anchored && parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(index) => rest = &rest[index + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_supports_wildcards_and_end_anchor() {
        assert!(matches("/a", "/abc"));
        assert!(!matches("/a", "/b"));
        assert!(matches("/*.pdf$", "/x/y.pdf"));
        assert!(!matches("/*.pdf$", "/x/y.pdf?z"));
        assert!(matches("/a$", "/a"));
        assert!(!matches("/a$", "/ab"));
        assert!(matches("/a*b*c", "/a1b2c3"));
    }

    #[test]
    fn own_group_replaces_the_wildcard_group() {
        let rules = Rules::parse(
            "User-agent: *\nDisallow: /\n\nUser-agent: other\nUser-agent: FastScout/1.0\nDisallow: /private # x\nAllow: /private/ok\n",
        );
        assert!(rules.allows("/page"));
        assert!(!rules.allows("/private/x"));
        assert!(rules.allows("/private/ok"));
    }

    #[test]
    fn wildcard_group_applies_and_empty_disallow_allows_all() {
        assert!(!Rules::parse("User-agent: *\nDisallow: /a").allows("/a"));
        assert!(Rules::parse("User-agent: *\nDisallow:").allows("/a"));
        assert!(Rules::parse("").allows("/a"));
        assert!(!Rules::block_all().allows("/a"));
    }
}
