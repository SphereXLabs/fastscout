use std::path::Path;

use anyhow::Context;
use futures_util::TryStreamExt;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::error::Result;
use crate::scraper::Page;

pub async fn connect(database_path: &Path, create: bool) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(database_path)
        .create_if_missing(create);

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("failed to open database: {}", database_path.display()))?;

    for statement in [
        r#"
        CREATE TABLE IF NOT EXISTS pages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL UNIQUE,
            title TEXT,
            body TEXT NOT NULL,
            fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
        )
        "#,
        r#"
        CREATE TABLE IF NOT EXISTS links (
            page_id INTEGER NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            url TEXT NOT NULL,
            PRIMARY KEY (page_id, position)
        )
        "#,
    ] {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .context("failed to create the database schema")?;
    }

    Ok(pool)
}

/// Inserts or updates a page and replaces its links in one transaction.
pub async fn save_page(pool: &SqlitePool, page: &Page) -> Result<()> {
    write_page(pool, page)
        .await
        .context("failed to save the page to the database")
}

async fn write_page(pool: &SqlitePool, page: &Page) -> sqlx::Result<()> {
    let mut transaction = pool.begin().await?;
    let page_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO pages (url, title, body)
        VALUES (?1, ?2, ?3)
        ON CONFLICT(url) DO UPDATE SET
            title = excluded.title,
            body = excluded.body,
            fetched_at = datetime('now')
        RETURNING id
        "#,
    )
    .bind(&page.url)
    .bind(&page.title)
    .bind(&page.text)
    .fetch_one(&mut *transaction)
    .await?;

    sqlx::query("DELETE FROM links WHERE page_id = ?1")
        .bind(page_id)
        .execute(&mut *transaction)
        .await?;
    for (position, link) in (0_i64..).zip(&page.links) {
        sqlx::query("INSERT INTO links (page_id, position, url) VALUES (?1, ?2, ?3)")
            .bind(page_id)
            .bind(position)
            .bind(link)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await
}

/// Writes every saved page to a CSV file.
pub async fn export_csv(pool: &SqlitePool, path: &Path) -> Result<()> {
    let failure = || format!("failed to export CSV: {}", path.display());
    let mut writer = csv::Writer::from_path(path).with_context(failure)?;
    writer
        .write_record(["url", "title", "body", "fetched_at"])
        .with_context(failure)?;

    let mut rows = sqlx::query_as::<_, (String, Option<String>, String, String)>(
        "SELECT url, title, body, fetched_at FROM pages ORDER BY id",
    )
    .fetch(pool);
    while let Some((url, title, body, fetched_at)) = rows.try_next().await.with_context(failure)? {
        writer
            .write_record([&url, title.as_deref().unwrap_or(""), &body, &fetched_at])
            .with_context(failure)?;
    }
    writer.flush().with_context(failure)
}
