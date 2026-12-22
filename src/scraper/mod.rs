mod html;
mod limiter;
mod robots;

use std::time::Duration;

use anyhow::{anyhow, Context};
use futures_util::stream::{self, Stream, StreamExt};
use reqwest::header::{CONTENT_TYPE, LOCATION, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::urls;
use limiter::HostLimiter;
use robots::RobotsCache;

pub(crate) const USER_AGENT: &str = concat!("FastScout/", env!("CARGO_PKG_VERSION"));

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PARSE_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub url: String,
    pub title: Option<String>,
    pub text: String,
    pub links: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub concurrency: usize,
    pub max_bytes: usize,
    pub retries: u32,
    /// Minimum time between two requests to the same host.
    pub delay: Duration,
    pub respect_robots: bool,
}

pub struct Scraper {
    /// Does not follow redirects: each hop must pass the limiter and robots.txt.
    client: Client,
    robots_client: Client,
    options: Options,
    limiter: HostLimiter,
    robots: RobotsCache,
}

enum Failure {
    Temporary(anyhow::Error, Option<Duration>),
    Permanent(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Permanent(error)
    }
}

impl Failure {
    fn from_request(error: reqwest::Error) -> Self {
        let temporary = error.is_connect() || error.is_timeout();
        let error = anyhow::Error::new(error);
        if temporary {
            Self::Temporary(error, None)
        } else {
            Self::Permanent(error)
        }
    }
}

impl Scraper {
    pub fn new(options: Options) -> Result<Self> {
        Ok(Self {
            client: http_client(Policy::none())?,
            robots_client: http_client(Policy::default())?,
            limiter: HostLimiter::new(options.delay),
            robots: RobotsCache::default(),
            options,
        })
    }

    /// Fetches every URL and yields one result per URL, in input order.
    pub fn fetch_all<'a>(&'a self, urls: &'a [String]) -> impl Stream<Item = Result<Page>> + 'a {
        stream::iter(urls)
            .map(move |url| async move {
                self.fetch(url)
                    .await
                    .with_context(|| format!("failed to fetch page: {}", urls::redact(url)))
            })
            .buffered(self.options.concurrency.max(1))
    }

    async fn fetch(&self, url: &str) -> Result<Page> {
        let target = urls::parse_target(url)?;

        let mut attempt = 0;
        loop {
            match self.try_fetch(&target).await {
                Ok(page) => return Ok(page),
                Err(Failure::Temporary(_, retry_after)) if attempt < self.options.retries => {
                    let backoff = FIRST_BACKOFF.saturating_mul(2_u32.saturating_pow(attempt));
                    tokio::time::sleep(retry_after.unwrap_or(backoff).min(MAX_BACKOFF)).await;
                    attempt += 1;
                }
                Err(Failure::Temporary(error, _) | Failure::Permanent(error)) => return Err(error),
            }
        }
    }

    async fn try_fetch(&self, target: &Url) -> std::result::Result<Page, Failure> {
        let response = self.follow(target).await?;
        let final_url = page_url(response.url());
        let status = response.status();
        if !status.is_success() {
            let error = anyhow!("HTTP {status} — {final_url}");
            return Err(if is_temporary(status) {
                Failure::Temporary(error, retry_after(&response))
            } else {
                Failure::Permanent(error)
            });
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        if let Some(value) = &content_type {
            if !html::is_html(value) {
                return Err(anyhow!("not an HTML page (Content-Type: {value})").into());
            }
        }

        let body = read_body(response, self.options.max_bytes).await?;
        // Parsing is CPU work: keep it off the threads that drive the network.
        let page = tokio::task::spawn_blocking(move || {
            html::parse_page(&body, content_type.as_deref(), &final_url, PARSE_TIMEOUT)
        })
        .await
        .context("HTML parser stopped unexpectedly")??;
        Ok(page)
    }

    /// Requests the page and follows redirects until another kind of response arrives.
    async fn follow(&self, target: &Url) -> std::result::Result<Response, Failure> {
        let mut url = target.clone();
        for _ in 0..=MAX_REDIRECTS {
            self.check_robots(&url).await?;
            self.limiter.wait(&url).await;
            let response = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(Failure::from_request)?;
            match redirect_target(&response, &url)? {
                Some(next) => url = next,
                None => return Ok(response),
            }
        }
        Err(anyhow!("more than {MAX_REDIRECTS} redirects").into())
    }

    async fn check_robots(&self, url: &Url) -> Result<()> {
        if self.options.respect_robots
            && !self
                .robots
                .allows(&self.robots_client, &self.limiter, url)
                .await
        {
            anyhow::bail!("blocked by robots.txt: {}", page_url(url));
        }
        Ok(())
    }
}

fn http_client(redirects: Policy) -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirects)
        .build()
        .context("failed to build HTTP client")
}

/// Returns the next address when the response is a redirect.
fn redirect_target(response: &Response, current: &Url) -> Result<Option<Url>> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = response.headers().get(LOCATION) else {
        return Ok(None);
    };
    let location = String::from_utf8_lossy(location.as_bytes());
    let mut next = current
        .join(&location)
        .context("invalid redirect address")?;
    if !urls::is_http(&next) {
        anyhow::bail!("redirect to an unsupported URL scheme: {}", next.scheme());
    }
    // Credentials stay with their own site and never reach another one.
    if next.origin() == current.origin() && next.username().is_empty() {
        let _ = next.set_username(current.username());
        let _ = next.set_password(current.password());
    }
    Ok(Some(next))
}

/// The URL that identifies a page: no fragment and no credentials.
fn page_url(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    // These only fail for URLs without a host, which http(s) URLs always have.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url
}

fn is_temporary(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse().ok().map(Duration::from_secs)
}

async fn read_body(
    mut response: Response,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Failure::from_request)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(anyhow!("page is larger than the {max_bytes} byte limit").into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
