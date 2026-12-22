//! Turns a response body into a [`Page`].

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use ego_tree::iter::Edge;
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use html5ever::driver::ParseOpts;
use html5ever::tendril::TendrilSink;
use reqwest::Url;
use scraper::node::Element;
use scraper::{Html, HtmlTreeSink, Node, Selector};

use super::Page;
use crate::error::Result;
use crate::urls;

const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";
/// How much of the page is searched for a `<meta charset>`.
const CHARSET_SCAN_BYTES: usize = 4096;
/// The parse deadline is checked after each chunk.
const PARSE_CHUNK_BYTES: usize = 4096;

static TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| selector("title"));
static BASE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| selector("base[href]"));
static LINK_SELECTOR: LazyLock<Selector> = LazyLock::new(|| selector("a[href]"));
static META_SELECTOR: LazyLock<Selector> = LazyLock::new(|| selector("meta"));

fn selector(css: &str) -> Selector {
    Selector::parse(css).expect("valid CSS selector")
}

pub fn is_html(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    mime.is_empty()
        || mime.eq_ignore_ascii_case("text/html")
        || mime.eq_ignore_ascii_case("application/xhtml+xml")
}

pub fn parse_page(
    body: &[u8],
    content_type: Option<&str>,
    url: &Url,
    timeout: Duration,
) -> Result<Page> {
    let document = parse_document(&decode(body, content_type), timeout)?;
    Ok(Page {
        url: url.to_string(),
        title: extract_title(&document),
        text: visible_text(&document),
        links: extract_links(&document, url),
    })
}

/// Parses in chunks: deeply nested markup takes quadratic time, so a small page
/// could otherwise keep a thread busy for minutes.
fn parse_document(source: &str, timeout: Duration) -> Result<Html> {
    let deadline = Instant::now() + timeout;
    let sink = HtmlTreeSink::new(Html::new_document());
    let mut parser = html5ever::parse_document(sink, ParseOpts::default());
    let mut rest = source;
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rest.floor_char_boundary(PARSE_CHUNK_BYTES));
        parser.process(chunk.into());
        rest = tail;
        if Instant::now() > deadline {
            anyhow::bail!("page is too complex: parsing took longer than {timeout:?}");
        }
    }
    Ok(parser.finish())
}

/// Order: byte order mark, HTTP header, `<meta>`, then UTF-8 or windows-1252.
fn decode(body: &[u8], content_type: Option<&str>) -> String {
    let encoding = content_type
        .and_then(charset)
        .or_else(|| meta_encoding(body))
        .unwrap_or_else(|| {
            if std::str::from_utf8(body).is_ok() {
                UTF_8
            } else {
                WINDOWS_1252
            }
        });
    encoding.decode(body).0.into_owned()
}

/// Reads the `charset=` parameter of a content type.
fn charset(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        Encoding::for_label(value.trim().trim_matches(['"', '\'']).as_bytes())
    })
}

fn meta_encoding(body: &[u8]) -> Option<&'static Encoding> {
    let prefix = &body[..body.len().min(CHARSET_SCAN_BYTES)];
    let document = Html::parse_document(&WINDOWS_1252.decode_without_bom_handling(prefix).0);
    let encoding = document.select(&META_SELECTOR).find_map(|meta| {
        let meta = meta.value();
        if let Some(label) = meta.attr("charset") {
            return Encoding::for_label(label.as_bytes());
        }
        meta.attr("http-equiv")
            .filter(|value| value.trim().eq_ignore_ascii_case("content-type"))
            .and_then(|_| meta.attr("content"))
            .and_then(charset)
    })?;
    // The tag was readable as ASCII, so the page cannot be UTF-16.
    Some(if encoding == UTF_16LE || encoding == UTF_16BE {
        UTF_8
    } else {
        encoding
    })
}

fn extract_title(document: &Html) -> Option<String> {
    document
        .select(&TITLE_SELECTOR)
        // SVG icons have <title> elements too.
        .find(|node| &*node.value().name.ns == HTML_NAMESPACE)
        .map(|node| collapse_whitespace(&node.text().collect::<String>()))
        .filter(|title| !title.is_empty())
}

/// Collects rendered text: inline elements stay on one line, blocks start a new one.
fn visible_text(document: &Html) -> String {
    let mut text = String::new();
    let mut gap = Gap::None;
    let mut hidden_depth = 0_usize;

    for edge in document.tree.root().traverse() {
        let (node, opening) = match &edge {
            Edge::Open(node) => (node.value(), true),
            Edge::Close(node) => (node.value(), false),
        };
        match node {
            Node::Element(element) if is_hidden(element) => {
                if opening {
                    hidden_depth += 1;
                } else {
                    hidden_depth -= 1;
                }
            }
            Node::Element(element) if hidden_depth == 0 && breaks_line(element.name()) => {
                gap = Gap::Line;
            }
            Node::Text(content) if opening && hidden_depth == 0 => {
                for character in content.chars() {
                    if character.is_whitespace() {
                        gap = gap.max(Gap::Space);
                        continue;
                    }
                    if !text.is_empty() {
                        match gap {
                            Gap::None => {}
                            Gap::Space => text.push(' '),
                            Gap::Line => text.push('\n'),
                        }
                    }
                    gap = Gap::None;
                    text.push(character);
                }
            }
            _ => {}
        }
    }
    text
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Gap {
    None,
    Space,
    Line,
}

fn is_hidden(element: &Element) -> bool {
    matches!(
        element.name(),
        "script" | "style" | "noscript" | "template" | "svg" | "head" | "title" | "iframe"
    ) || element.attr("hidden").is_some()
        || element.attr("style").is_some_and(has_display_none)
}

fn has_display_none(style: &str) -> bool {
    style.split(';').any(|declaration| {
        declaration.split_once(':').is_some_and(|(name, value)| {
            let value = value.split('!').next().unwrap_or_default();
            name.trim().eq_ignore_ascii_case("display") && value.trim().eq_ignore_ascii_case("none")
        })
    })
}

fn breaks_line(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "body"
            | "br"
            | "caption"
            | "dd"
            | "details"
            | "dialog"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "legend"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "pre"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

fn extract_links(document: &Html, page_url: &Url) -> Vec<String> {
    let base = document
        .select(&BASE_SELECTOR)
        .next()
        .and_then(|node| page_url.join(node.value().attr("href")?.trim()).ok())
        .unwrap_or_else(|| page_url.clone());

    let mut seen = HashSet::new();
    document
        .select(&LINK_SELECTOR)
        .filter_map(|anchor| anchor.value().attr("href"))
        .map(str::trim)
        .filter(|href| !href.is_empty() && !href.starts_with('#'))
        .filter_map(|href| base.join(href).ok())
        .filter(urls::is_http)
        .map(String::from)
        .filter(|link| seen.insert(link.clone()))
        .collect()
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(source: &str) -> Html {
        parse_document(source, Duration::from_secs(60)).unwrap()
    }

    fn links(source: &str) -> Vec<String> {
        let url = Url::parse("https://www.example.com/dir/page").unwrap();
        extract_links(&document(source), &url)
    }

    #[test]
    fn visible_text_omits_head_and_keeps_title_separate() {
        let document = document(
            "<html><head><title>Başlık</title><meta name=\"d\" content=\"gizli\"><style>body{}</style></head><body><p>Görünen</p><script>alert(1)</script></body></html>",
        );
        assert_eq!(visible_text(&document), "Görünen");
        assert_eq!(extract_title(&document).as_deref(), Some("Başlık"));
    }

    #[test]
    fn visible_text_joins_inline_and_splits_blocks() {
        let document = document(
            "<p>Hel<b>lo</b> \n wor<i>ld</i> </p><ul><li>one<li>two</ul>a<br>b<div hidden>x<p>y</p></div><p style='color:red; DISPLAY : none !important'>z</p><span>c</span>",
        );
        assert_eq!(visible_text(&document), "Hello world\none\ntwo\na\nbc");
    }

    #[test]
    fn svg_title_is_not_the_page_title() {
        let svg = "<body><svg><title>icon</title></svg>";
        assert_eq!(extract_title(&document(svg)), None);
        let both = format!("{svg}<title>Page</title>");
        assert_eq!(extract_title(&document(&both)).as_deref(), Some("Page"));
    }

    #[test]
    fn links_resolve_against_the_page_and_keep_only_http() {
        assert_eq!(
            links(
                r##"<a href="/a">A</a><a href="b">B</a><a href="/a">A</a><a href="#x">C</a><a href="MAILTO:a@b.c">D</a><a href="JavaScript:alert(1)">E</a><a href="tel:1">F</a><a href="data:text/plain,x">G</a>"##
            ),
            ["https://www.example.com/a", "https://www.example.com/dir/b"]
        );
    }

    #[test]
    fn links_honor_the_base_element() {
        assert_eq!(
            links(r#"<base href="//other.test/x/"><a href="p">A</a>"#),
            ["https://other.test/x/p"]
        );
    }

    #[test]
    fn decode_uses_header_then_meta_then_guesses() {
        let encoding = Encoding::for_label(b"windows-1254").unwrap();
        for meta in [
            "<meta charset='windows-1254'>",
            "<meta http-equiv='Content-Type' content='text/html; charset=windows-1254'>",
        ] {
            let source = format!("{meta}Şığ İ");
            let bytes = encoding.encode(&source).0;
            assert_eq!(decode(&bytes, Some("text/html")), source);
        }
        let bytes = encoding.encode("Şığ").0;
        let header = "text/html; Charset=\"windows-1254\"";
        assert_eq!(decode(&bytes, Some(header)), "Şığ");
        assert_eq!(decode("Şığ".as_bytes(), None), "Şığ");
        assert_eq!(decode(b"caf\xe9", None), "café");
    }

    #[test]
    fn parsing_stops_at_the_deadline() {
        let source = "<div>x".repeat(2000);
        assert!(parse_document(&source, Duration::ZERO).is_err());
    }
}
