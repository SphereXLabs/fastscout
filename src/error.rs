//! FastScout error layer. Every module returns `crate::error::Result`.

pub type Result<T> = anyhow::Result<T>;
