# 🚀 FastScout

> An asynchronous web scraper and page archive, written in Rust.

## 📌 About The Project

**FastScout** is a command-line tool that fetches a web page, extracts its title, visible text, and links, then stores the result in SQLite. The HTTP client and database pool run on Tokio. The finished program is one binary; it does not need Python or Node.js installed to run.

---

## ⚡ Key Features

* **Asynchronous I/O:** `tokio` and `reqwest` fetch pages without blocking the runtime.
* **Concurrent fetches:** `--url` takes several pages and `--concurrency` caps how many run at once.
* **Single binary:** `cargo build --release` produces one executable.
* **Polite fetching:** `--delay` spaces out requests to one host, `--respect-robots` follows `robots.txt`, and temporary errors are retried.
* **DOM parsing:** `scraper` reads the title, skips hidden text, and collects absolute `http` and `https` links. The page's own character encoding is detected.
* **SQLite archive:** `sqlx` stores each URL with its title, body, and links. `--export-csv` exports the saved pages.
* **Clear failures:** every failed URL is reported on stderr. The other pages are still saved, and the exit code is non-zero.
* **CLI output:** `clap` parses the flags. Text mode is colorized with `colored`. JSON mode prints a JSON array so it can be piped.

---

## 🛠️ Tech Stack

* **Language:** [Rust](https://www.rust-lang.org/) (Edition 2021)
* **Async runtime:** `tokio`
* **HTTP client:** `reqwest`
* **Concurrency:** `futures-util`
* **HTML parser:** `scraper`, with `encoding_rs` for character encodings
* **Database:** `sqlx` (SQLite)
* **CLI parser:** `clap`
* **Errors:** `anyhow`
* **Serialization:** `serde`, `serde_json`, and `csv`
* **Terminal color:** `colored`

---

## ⚙️ Installation & Getting Started

Install Rust 1.94 or newer from [rustup.rs](https://rustup.rs/). On Windows, the SQLite driver compiles bundled SQLite, so the Visual Studio C++ build tools are required for the first build.

1. **Clone the repository:**

   ```bash
   git clone https://github.com/SphereXLabs/fastscout.git
   cd fastscout
   ```

2. **Build the project in release mode:**

   ```bash
   cargo build --release
   ```

3. **Run the binary:**

   ```bash
   ./target/release/fastscout --url "https://example.com,https://www.rust-lang.org" --format json
   ```

   On Windows:

   ```powershell
   .\target\release\fastscout.exe --url "https://example.com,https://www.rust-lang.org" --format json
   ```

A successful run writes `fastscout.db` in the working directory. Pass `--db path\to\archive.db` to choose another file.

---

## 💡 Usage

```text
fastscout [--url <URL[,URL...]>] [--file <PATH>] [OPTIONS]
```

Provide `--url`, `--file`, or both. `--url` splits at a comma that is followed by another `http://` or `https://` address. `--file` reads one URL per line and ignores blank lines and `#` comments. URLs that differ only after `#` are fetched once.

| Flag | Required | Default | Purpose |
| --- | --- | --- | --- |
| `--url` | one of `--url` or `--file`, unless only exporting | — | Page URLs, separated by commas |
| `--file` | see `--url` | — | Text file of URLs |
| `--format` | no | `text` | `text` for a colorized report, `json` for pretty JSON |
| `--db` | no | `fastscout.db` | SQLite file |
| `--concurrency` | no | `10` | Maximum pages fetched at the same time |
| `--delay` | no | `0` | Minimum milliseconds between two requests to the same host |
| `--retries` | no | `2` | Extra attempts after a connection error, a timeout, or HTTP 429, 502, 503, or 504 |
| `--max-size` | no | `10` | Largest page accepted, in megabytes |
| `--respect-robots` | no | off | Skip pages that `robots.txt` disallows |
| `--output` | no | — | Also write the pages to a JSON file |
| `--export-csv` | no | — | Export every page saved in the database to a CSV file |

Only HTML pages are accepted. `--db`, `--file`, `--output`, and `--export-csv` must be different files.

Text mode prints the URL, title, link count, each link, and the visible page text. JSON mode prints an array of objects with `url`, `title`, `text`, and `links`.

```bash
cargo run -- --url "https://example.com" --format text
cargo run -- --url "https://example.com,https://www.rust-lang.org" --concurrency 10 --format json
cargo run -- --file urls.txt --output pages.json
cargo run -- --file urls.txt --delay 1000 --respect-robots
cargo run -- --export-csv pages.csv
```

Example JSON shape:

```json
[
  {
    "url": "https://example.com/",
    "title": "Example Domain",
    "text": "Example Domain\nThis domain is for use in documentation examples...",
    "links": [
      "https://iana.org/domains/example"
    ]
  }
]
```

The `pages` table stores `url` (unique), `title`, `body`, and `fetched_at`. The `links` table stores each page's links as `page_id`, `position`, and `url`. Fetching the same URL again updates its row and replaces its links.

The CSV file has the columns `url`, `title`, `body`, and `fetched_at`. Its text comes unchanged from the web, so import it as plain text if you open it in a spreadsheet program: a cell that starts with `=` could run as a formula.

---

## 🗺️ Roadmap

- [x] SQLite persistence with `sqlx`
- [x] Fetch many URLs concurrently
- [x] Rate limiting, retries, and `robots.txt` support
- [x] Export saved pages to CSV

---

## 🤝 Contributing

Contributions, issues, and feature requests are welcome. Open an issue on the [repository](https://github.com/SphereXLabs/fastscout).

---

## 📜 License

Distributed under the MIT License. See [LICENSE](LICENSE) for the full text.
