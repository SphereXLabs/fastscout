use std::collections::HashSet;

use anyhow::Context;
use reqwest::Url;

use crate::error::Result;

/// Splits a `--url` value at each comma that is followed by a new `http(s)://` URL,
/// so commas inside a URL survive.
pub fn split_url_list(value: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut start = 0;
    for (comma, _) in value.match_indices(',') {
        if starts_with_http_scheme(value[comma + 1..].trim_start()) {
            urls.push(&value[start..comma]);
            start = comma + 1;
        }
    }
    urls.push(&value[start..]);
    urls.into_iter()
        .map(|url| url.trim().trim_end_matches(',').to_string())
        .filter(|url| !url.is_empty())
        .collect()
}

/// Reads one URL per line. Blank lines, `#` comments, and a leading BOM are ignored.
pub fn parse_url_file(contents: &str) -> Vec<String> {
    contents
        .strip_prefix('\u{feff}')
        .unwrap_or(contents)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Merges both sources and keeps the first copy of each page. URLs that differ only
/// in their fragment are the same page.
pub fn gather_urls(cli_urls: &[String], file_contents: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    cli_urls
        .iter()
        .flat_map(|value| split_url_list(value))
        .chain(file_contents.map(parse_url_file).unwrap_or_default())
        .filter(|url| {
            let key = parse_target(url).map_or_else(|_| url.clone(), String::from);
            seen.insert(key)
        })
        .collect()
}

/// Parses a page URL, drops its fragment, and accepts only http and https.
pub fn parse_target(value: &str) -> Result<Url> {
    let mut url = Url::parse(value)
        .context("invalid URL (a full address such as https://example.com is required)")?;
    if !is_http(&url) {
        anyhow::bail!("unsupported URL scheme: only http and https are supported");
    }
    url.set_fragment(None);
    Ok(url)
}

pub fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Hides `user:password@` so credentials never reach messages.
pub fn redact(value: &str) -> String {
    let start = value.find("://").map_or(0, |index| index + 3);
    let end = value[start..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |index| start + index);
    match value[start..end].rfind('@') {
        Some(at) => format!("{}***{}", &value[..start], &value[start + at..]),
        None => value.to_string(),
    }
}

fn starts_with_http_scheme(value: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        value
            .get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_url_list_splits_only_before_a_new_url() {
        assert_eq!(
            split_url_list(" https://example.com/a,b , HTTPS://example.com/c,"),
            ["https://example.com/a,b", "HTTPS://example.com/c"]
        );
        assert!(split_url_list(" , ").is_empty());
    }

    #[test]
    fn parse_url_file_skips_bom_blank_lines_and_comments() {
        let contents =
            "\u{feff}https://example.com/a,b\r\n\n# comment\n  https://example.com/c  \n";
        assert_eq!(
            parse_url_file(contents),
            ["https://example.com/a,b", "https://example.com/c"]
        );
    }

    #[test]
    fn gather_urls_merges_sources_and_ignores_fragments() {
        let cli = ["https://example.com/a#one,https://example.com/a#two".to_string()];
        let file = "https://example.com/a\nhttps://example.com/b\nnot-a-url\nnot-a-url\n";
        assert_eq!(
            gather_urls(&cli, Some(file)),
            [
                "https://example.com/a#one",
                "https://example.com/b",
                "not-a-url"
            ]
        );
    }

    #[test]
    fn parse_target_requires_http() {
        assert!(parse_target("example.com").is_err());
        assert!(parse_target("file:///etc/passwd").is_err());
        assert_eq!(
            parse_target("https://example.com/#x").unwrap().as_str(),
            "https://example.com/"
        );
    }

    #[test]
    fn redact_hides_credentials_only() {
        assert_eq!(redact("https://u:p@ex.com/a@b"), "https://***@ex.com/a@b");
        assert_eq!(redact("https://ex.com/a@b"), "https://ex.com/a@b");
        assert_eq!(redact("u:p@ex.com"), "***@ex.com");
    }
}
