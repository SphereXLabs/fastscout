mod db;
mod error;
mod scraper;
mod urls;

use std::collections::HashSet;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use colored::Colorize;
use futures_util::StreamExt;

use crate::error::Result;
use crate::scraper::{Options, Page, Scraper};

#[derive(Parser, Debug)]
#[command(
    name = "fastscout",
    version,
    about = "Asynchronous web scraper and page archive",
    arg_required_else_help = true
)]
struct Cli {
    /// Page URLs, separated by commas. Repeat the flag to add more.
    #[arg(long, value_name = "URL")]
    url: Vec<String>,

    /// Text file with one URL per line. Blank lines and # comments are ignored.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,

    /// Stdout format: a colorized report or pretty JSON.
    #[arg(long, value_enum, default_value = "text")]
    format: OutputFormat,

    /// SQLite database file.
    #[arg(long, value_name = "PATH", default_value = "fastscout.db")]
    db: PathBuf,

    /// Maximum number of pages fetched at the same time.
    #[arg(long, value_name = "N", default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,

    /// Minimum time between two requests to the same host, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 0, value_parser = clap::value_parser!(u64).range(..=3_600_000))]
    delay: u64,

    /// Extra attempts after a connection error, a timeout, or HTTP 429, 502, 503, or 504.
    #[arg(long, value_name = "N", default_value_t = 2)]
    retries: u32,

    /// Largest page accepted, in megabytes.
    #[arg(long, value_name = "MB", default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=1024))]
    max_size: u32,

    /// Skip pages that the site's robots.txt disallows.
    #[arg(long)]
    respect_robots: bool,

    /// Write the scraped pages to this JSON file.
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Export every page saved in the database to this CSV file. Works without URLs.
    #[arg(long, value_name = "PATH")]
    export_csv: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[tokio::main]
async fn main() {
    let code = match run(Cli::parse()).await {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(error) => {
            print_error(&error);
            1
        }
    };
    std::process::exit(code);
}

/// Returns `false` when at least one page failed.
async fn run(cli: Cli) -> Result<bool> {
    check_distinct_paths(&cli)?;
    let file_contents = cli.file.as_deref().map(read_url_file).transpose()?;
    let targets = urls::gather_urls(&cli.url, file_contents.as_deref());
    let export_only =
        targets.is_empty() && cli.url.is_empty() && cli.file.is_none() && cli.export_csv.is_some();
    if targets.is_empty() && !export_only {
        anyhow::bail!("provide at least one URL via --url or --file");
    }

    // Find unusable paths before spending time on the network.
    for path in [&cli.output, &cli.export_csv].into_iter().flatten() {
        prepare_output_file(path)?;
    }
    let pool = db::connect(&cli.db, !export_only).await?;

    let mut all_ok = true;
    let mut pages = Vec::new();
    if !export_only {
        let scraper = Scraper::new(Options {
            concurrency: cli.concurrency as usize,
            max_bytes: cli.max_size as usize * 1024 * 1024,
            retries: cli.retries,
            delay: Duration::from_millis(cli.delay),
            respect_robots: cli.respect_robots,
        })?;
        let mut seen = HashSet::new();
        let mut results = std::pin::pin!(scraper.fetch_all(&targets));
        while let Some(result) = results.next().await {
            match result {
                // Two addresses can redirect to the same page.
                Ok(page) if !seen.insert(page.url.clone()) => {}
                Ok(page) => {
                    if let Err(error) = db::save_page(&pool, &page).await {
                        print_error(&error.context(format!("page not saved: {}", page.url)));
                        all_ok = false;
                    }
                    pages.push(page);
                }
                Err(error) => {
                    print_error(&error);
                    all_ok = false;
                }
            }
        }
    }

    // Keep an earlier output file when this run fetched nothing.
    if let (Some(path), false) = (&cli.output, pages.is_empty()) {
        write_pages_json(path, &pages)?;
    }
    if let Some(path) = &cli.export_csv {
        db::export_csv(&pool, path).await?;
    }
    pool.close().await;

    if !export_only {
        match print_pages(&pages, cli.format) {
            // The reader (for example `head`) has seen enough.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
            result => result.context("failed to write to stdout")?,
        }
    }
    Ok(all_ok)
}

fn print_error(error: &anyhow::Error) {
    let message = printable(&format!("{error:#}"));
    let message = if io::stderr().is_terminal() {
        message.red().to_string()
    } else {
        message
    };
    let _ = writeln!(io::stderr(), "{message}");
}

fn read_url_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("failed to read URL file: {}", path.display()))
}

/// Refuses to run when one file would overwrite another.
fn check_distinct_paths(cli: &Cli) -> Result<()> {
    let mut used: Vec<(&str, PathBuf)> = Vec::new();
    for (flag, path) in [
        ("--db", Some(&cli.db)),
        ("--file", cli.file.as_ref()),
        ("--output", cli.output.as_ref()),
        ("--export-csv", cli.export_csv.as_ref()),
    ] {
        let Some(path) = path else { continue };
        let resolved = resolve_path(path);
        if let Some((other, _)) = used.iter().find(|(_, used)| *used == resolved) {
            anyhow::bail!(
                "{other} and {flag} point to the same file: {}",
                path.display()
            );
        }
        used.push((flag, resolved));
    }
    Ok(())
}

/// Resolves links and `..` as far as the path exists.
fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => resolve_path(parent).join(name),
        _ => absolute,
    }
}

/// Creates the parent directory and checks that the file can be written, without
/// changing an existing file.
fn prepare_output_file(path: &Path) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create output directory: {}", parent.display()))?;
    }
    let existed = path.exists();
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .with_context(|| format!("cannot write output file: {}", path.display()))?;
    if !existed {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

fn pages_json(pages: &[Page]) -> Result<String> {
    Ok(serde_json::to_string_pretty(pages)?)
}

fn write_pages_json(path: &Path, pages: &[Page]) -> Result<()> {
    std::fs::write(path, pages_json(pages)?)
        .with_context(|| format!("failed to write output file: {}", path.display()))
}

fn print_pages(pages: &[Page], format: OutputFormat) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    match format {
        OutputFormat::Json => {
            serde_json::to_writer_pretty(&mut out, pages)?;
            writeln!(out)?;
        }
        OutputFormat::Text => {
            for (index, page) in pages.iter().enumerate() {
                if index > 0 {
                    writeln!(out)?;
                }
                print_text(&mut out, page)?;
            }
        }
    }
    out.flush()
}

fn print_text(out: &mut impl Write, page: &Page) -> io::Result<()> {
    writeln!(out, "{} {}", "URL:".cyan().bold(), page.url)?;
    match &page.title {
        Some(title) => writeln!(
            out,
            "{} {}",
            "Title:".cyan().bold(),
            printable(title).green().bold()
        )?,
        None => writeln!(out, "{}", "Title not found".yellow())?,
    }
    writeln!(
        out,
        "{} {}",
        "Links:".cyan().bold(),
        page.links.len().to_string().yellow()
    )?;
    for link in &page.links {
        writeln!(out, "  {}", link.yellow())?;
    }
    writeln!(out, "{}", "─".repeat(40).bright_black())?;
    writeln!(out, "{}", printable(&page.text))
}

/// Removes control and text-direction characters that a page could use to
/// manipulate the terminal.
fn printable(value: &str) -> String {
    value
        .chars()
        .filter(|character| {
            *character == '\n'
                || !(character.is_control()
                    || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_json_is_an_array() {
        let page = Page {
            url: "https://example.com/".to_string(),
            title: Some("Example".to_string()),
            text: "Hello".to_string(),
            links: vec!["https://example.com/a".to_string()],
        };
        let json = pages_json(std::slice::from_ref(&page)).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Page>>(&json).unwrap(), [page]);
    }

    #[test]
    fn printable_removes_terminal_sequences() {
        assert_eq!(
            printable("a\x1b[2J\x07\u{9b}b\nğ\u{202e}"),
            "a[2Jb\nğ".to_string()
        );
    }
}
