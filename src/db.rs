//! The SQLite index: opening it, and running queries off the async threads.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, bail};
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

const SCHEMA: &str = include_str!("schema.sql");
/// Must match the `PRAGMA user_version` at the end of `schema.sql`.
const SCHEMA_VERSION: i64 = 1;

/// The one connection, shared by every request.
///
/// With a single admin, requests rarely overlap, so a mutex is enough and a
/// connection pool would only add a dependency.
pub type Db = Arc<Mutex<Connection>>;

/// Opens the index at `path`, creating it if it does not exist.
pub fn open(path: &Path) -> anyhow::Result<Db> {
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
        .context("switch the index to WAL mode")?;
    init(conn)
}

/// Applies connection settings and creates the schema in an empty database.
pub fn init(conn: Connection) -> anyhow::Result<Db> {
    conn.pragma_update(None, "foreign_keys", true)
        .context("enable foreign keys")?;
    // `fold(text)`, for search: SQLite's LIKE ignores case for ASCII only.
    conn.create_scalar_function(
        "fold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|text| fold(&text))),
    )
    .context("register the fold function")?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("read the schema version")?;
    match version {
        0 => conn.execute_batch(SCHEMA).context("create the schema")?,
        SCHEMA_VERSION => {}
        // TODO: on the first schema change, rebuild the index tables and
        // migrate the journal instead.
        other => bail!("index has schema version {other}, expected {SCHEMA_VERSION}"),
    }
    Ok(Arc::new(Mutex::new(conn)))
}

/// `text` as search compares it: without accents and in lower case, so
/// "emile" finds "Émile" and "bjork" finds "Björk". Each letter is split
/// into its base and its accents (Unicode NFD) and the accents dropped.
/// Letters that are not a base plus an accent stay: ø, ß and æ match only
/// themselves.
pub fn fold(text: &str) -> String {
    (text.nfd())
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

/// The shared connection, locked, for blocking code that takes the lock only
/// between slow steps, such as file writes, so the library stays browsable.
///
/// A panic in an earlier query poisons the lock, but a rusqlite `Transaction`
/// rolls back when dropped, also while unwinding, so the connection is still
/// usable.
pub fn lock(db: &Db) -> MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `query` on the shared connection, in a blocking thread.
pub async fn run<T, F>(db: &Db, query: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
{
    let db = db.clone();
    tokio::task::spawn_blocking(move || query(&lock(&db)))
        .await
        .context("join the DB thread")?
}
