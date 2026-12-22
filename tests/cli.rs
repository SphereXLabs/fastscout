//! Runs the real binary against a local HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection};

type Hits = Arc<Mutex<Vec<String>>>;

struct Site {
    base: String,
    hits: Hits,
}

impl Site {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Hits::default();
        let seen = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let seen = seen.clone();
                std::thread::spawn(move || serve(stream, &seen));
            }
        });
        Self { base, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

fn serve(mut stream: TcpStream, hits: &Hits) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let path = request.split(' ').nth(1).unwrap_or_default().to_string();
    let mut header = String::new();
    while reader.read_line(&mut header).unwrap_or(0) > 2 {
        header.clear();
    }
    let earlier = {
        let mut hits = hits.lock().unwrap();
        let earlier = hits.iter().filter(|hit| **hit == path).count();
        hits.push(path.clone());
        earlier
    };

    let html = "Content-Type: text/html\r\n";
    let (status, headers, body): (&str, &str, Vec<u8>) = match path.as_str() {
        "/ok" => (
            "200 OK",
            html,
            b"<title>OK</title><p>fine</p><a href='/a'>A</a><a href='/b'>B</a>".to_vec(),
        ),
        "/a,b" => ("200 OK", html, b"<title>comma</title>".to_vec()),
        "/redirect" => ("302 Found", "Location: /ok\r\n", Vec::new()),
        "/to-blocked" => ("302 Found", "Location: /a,b\r\n", Vec::new()),
        "/loop" => ("302 Found", "Location: /loop\r\n", Vec::new()),
        "/flaky" if earlier == 0 => ("503 Service Unavailable", "Retry-After: 0\r\n", Vec::new()),
        "/flaky" => ("200 OK", html, b"<title>recovered</title>".to_vec()),
        "/pdf" => (
            "200 OK",
            "Content-Type: application/pdf\r\n",
            b"%PDF-1.4".to_vec(),
        ),
        "/turkish" => (
            "200 OK",
            html,
            b"<meta charset=windows-1254><title>\xde\xfd\xf0</title>".to_vec(),
        ),
        "/escape" => ("200 OK", html, b"<title>a\x1b[2Jb</title>".to_vec()),
        "/big" => ("200 OK", html, vec![b'x'; 2 * 1024 * 1024]),
        "/robots.txt" => (
            "200 OK",
            "Content-Type: text/plain\r\n",
            b"User-agent: *\nDisallow: /a,b\n".to_vec(),
        ),
        _ => ("404 Not Found", html, Vec::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // The client may hang up early, for example when a page is too large.
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

struct Workdir(PathBuf);

impl Workdir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fastscout"));
        command.current_dir(&self.0).env("NO_PROXY", "*").args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    async fn query(&self, sql: &'static str) -> Vec<String> {
        let options = SqliteConnectOptions::new().filename(self.path("fastscout.db"));
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::query_scalar(sql)
            .fetch_all(&mut connection)
            .await
            .unwrap()
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn json(output: &Output) -> Vec<Value> {
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn good_pages_are_saved_when_others_fail() {
    let (site, dir) = (Site::start(), Workdir::new());
    let urls = [site.url("/404"), site.url("/ok"), site.url("/pdf")].join(",");
    let output = dir.run(&["--url", &urls, "--format", "json"]);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json(&output).len(), 1);
    assert!(stderr(&output).contains("404"));
    assert!(stderr(&output).contains("application/pdf"));
    assert_eq!(dir.query("SELECT title FROM pages").await, ["OK"]);
}

#[tokio::test]
async fn links_are_stored_and_replaced_on_refetch() {
    let (site, dir) = (Site::start(), Workdir::new());
    for _ in 0..2 {
        assert!(dir.run(&["--url", &site.url("/ok")]).status.success());
    }
    assert_eq!(
        dir.query("SELECT url FROM links ORDER BY position").await,
        [site.url("/a"), site.url("/b")]
    );
}

#[test]
fn the_same_page_is_reported_once() {
    let (site, dir) = (Site::start(), Workdir::new());
    let urls = [
        site.url("/ok"),
        site.url("/ok#x"),
        site.url("/redirect"),
        site.url("/a,b"),
    ]
    .join(",");
    let output = dir.run(&["--url", &urls, "--format", "json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let pages = json(&output);
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[1]["title"], "comma");
    // One direct request and one through the redirect.
    assert_eq!(site.hits().iter().filter(|hit| *hit == "/ok").count(), 2);
}

#[test]
fn output_and_database_must_differ() {
    let (site, dir) = (Site::start(), Workdir::new());
    assert!(dir.run(&["--url", &site.url("/ok")]).status.success());
    let before = std::fs::read(dir.path("fastscout.db")).unwrap();

    for flag in ["--output", "--export-csv"] {
        let output = dir.run(&["--url", &site.url("/ok"), flag, "./fastscout.db"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr(&output).contains("same file"));
    }
    assert_eq!(std::fs::read(dir.path("fastscout.db")).unwrap(), before);
}

#[test]
fn unusable_paths_fail_before_any_request() {
    let (site, dir) = (Site::start(), Workdir::new());
    std::fs::write(dir.path("file"), "").unwrap();
    for args in [["--output", "file/x.json"], ["--db", "missing/x.db"]] {
        let output = dir.run(&["--url", &site.url("/ok"), args[0], args[1]]);
        assert_eq!(output.status.code(), Some(1));
    }
    assert!(site.hits().is_empty());
}

#[test]
fn output_file_survives_a_run_without_pages() {
    let (site, dir) = (Site::start(), Workdir::new());
    let run = |path| dir.run(&["--output", "out/pages.json", "--url", &site.url(path)]);

    assert!(run("/ok").status.success());
    let saved = std::fs::read_to_string(dir.path("out/pages.json")).unwrap();
    assert!(saved.contains("\"OK\""));
    assert!(!run("/404").status.success());
    assert_eq!(
        std::fs::read_to_string(dir.path("out/pages.json")).unwrap(),
        saved
    );
}

#[test]
fn csv_export_works_without_urls() {
    let (site, dir) = (Site::start(), Workdir::new());
    let missing = dir.run(&["--export-csv", "pages.csv"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(!dir.path("fastscout.db").exists());

    let urls = [site.url("/ok"), site.url("/turkish")].join(",");
    assert!(dir.run(&["--url", &urls]).status.success());
    let output = dir.run(&["--export-csv", "pages.csv"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let mut reader = csv::Reader::from_path(dir.path("pages.csv")).unwrap();
    let titles: Vec<String> = reader
        .records()
        .map(|record| record.unwrap()[1].to_string())
        .collect();
    assert_eq!(titles, ["OK", "Şığ"]);
}

#[test]
fn temporary_errors_are_retried() {
    let (site, dir) = (Site::start(), Workdir::new());
    let once = dir.run(&["--url", &site.url("/flaky"), "--retries", "0"]);
    assert_eq!(once.status.code(), Some(1));

    let (site, dir) = (Site::start(), Workdir::new());
    let output = dir.run(&["--url", &site.url("/flaky"), "--format", "json"]);
    assert_eq!(json(&output)[0]["title"], "recovered");
    assert_eq!(site.hits(), ["/flaky", "/flaky"]);
}

#[test]
fn delay_spaces_requests_to_one_host() {
    let (site, dir) = (Site::start(), Workdir::new());
    let urls = [site.url("/ok"), site.url("/a,b"), site.url("/turkish")].join(",");
    let start = Instant::now();
    assert!(dir
        .run(&["--url", &urls, "--delay", "300"])
        .status
        .success());
    assert!(start.elapsed() >= Duration::from_millis(600));
}

#[test]
fn robots_rules_apply_only_when_requested() {
    let (site, dir) = (Site::start(), Workdir::new());
    let url = site.url("/a,b");
    assert!(dir.run(&["--url", &url]).status.success());
    assert!(!site.hits().contains(&"/robots.txt".to_string()));

    let output = dir.run(&["--url", &url, "--respect-robots"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("robots.txt"));
    let allowed = dir.run(&["--url", &site.url("/ok"), "--respect-robots"]);
    assert!(allowed.status.success(), "{}", stderr(&allowed));
}

#[test]
fn every_redirect_hop_obeys_delay_and_robots() {
    let (site, dir) = (Site::start(), Workdir::new());
    let start = Instant::now();
    let output = dir.run(&["--url", &site.url("/redirect"), "--delay", "300"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(start.elapsed() >= Duration::from_millis(300));

    let output = dir.run(&["--url", &site.url("/to-blocked"), "--respect-robots"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("robots.txt"));
    assert!(!site.hits().contains(&"/a,b".to_string()));
}

#[test]
fn redirect_loops_end() {
    let (site, dir) = (Site::start(), Workdir::new());
    let output = dir.run(&["--url", &site.url("/loop")]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("redirects"));
    assert_eq!(site.hits().len(), 11);
}

#[test]
fn oversized_pages_are_rejected() {
    let (site, dir) = (Site::start(), Workdir::new());
    let output = dir.run(&["--url", &site.url("/big"), "--max-size", "1"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("larger than"));
}

#[test]
fn terminal_sequences_and_passwords_are_not_printed() {
    let (site, dir) = (Site::start(), Workdir::new());
    let output = dir.run(&["--url", &site.url("/escape")]);
    assert!(output.status.success());
    assert!(!output.stdout.contains(&0x1b));

    let url = site.url("/404").replace("http://", "http://user:s3cret@");
    let output = dir.run(&["--url", &url]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!stderr(&output).contains("s3cret"));
}

#[test]
fn closed_stdout_is_not_a_crash() {
    let (site, dir) = (Site::start(), Workdir::new());
    let mut child = dir
        .command(&["--url", &site.url("/big")])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut errors = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    assert!(child.wait().unwrap().success(), "{errors}");
    assert_eq!(errors, "");
}
