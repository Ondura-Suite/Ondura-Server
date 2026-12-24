//! Backend-agnostic database layer.
//!
//! Ondura stores everything through [`Store`](crate::store::Store), which keeps
//! one connection for writing behind a `Mutex` and a few read-only ones that
//! reads take in parallel. A connection is a [`Db`], either an embedded SQLite
//! database or a PostgreSQL server.
//!
//! The two backends are hidden behind one small synchronous API that mirrors
//! the shape of `rusqlite` (`execute`, `query_one`, `query_opt`, `query_all`,
//! `transaction`), so the storage code reads the same regardless of backend.
//!
//! ## Why PostgreSQL runs on its own thread
//!
//! The synchronous `postgres` client drives an internal Tokio runtime and calls
//! `block_on`. Ondura's HTTP front ends already run inside a Tokio runtime, and
//! calling `block_on` from within a runtime panics. Every `Store` method takes
//! a connection's `Mutex` first, so each connection is used by one caller at a
//! time; each PostgreSQL connection lives on a dedicated worker thread and is
//! reached over a channel. Statements block the caller just like the
//! SQLite path does, without ever nesting runtimes.
//!
//! ## Lost connections
//!
//! A worker connects again on its own when its connection is gone – the
//! PostgreSQL server was restarted (e.g. by an automatic update), an idle
//! connection was cut, the socket broke. A statement that failed because of
//! that is sent once more on the new connection; inside a transaction it
//! isn't (what ran before is lost): the transaction fails until the caller
//! ends it, and the next one gets a new connection.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::Sender;

use anyhow::Result;
use rusqlite::params_from_iter;

/// Error returned by [`Db::query_row`]/[`Tx::query_row`] when the query matched
/// no rows. [`OptionalExtension::optional`] turns it into `Ok(None)`.
#[derive(Debug)]
pub struct NoRows;
impl std::fmt::Display for NoRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "query returned no rows")
    }
}
impl std::error::Error for NoRows {}

/// `s` standing for itself in a LIKE pattern (used with `ESCAPE '\'`): `%`
/// and `_` in what someone typed are no wildcards.
pub fn like_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// How long a statement on PostgreSQL may hold up the other tasks of its
/// thread (see `pg::answer`).
const SOON: std::time::Duration = std::time::Duration::from_millis(2);

/// The same for SQLite, which runs in the calling thread: every so many
/// steps of a statement it calls back, and in the short pause another thread
/// takes over the tasks that wait.
fn make_way(conn: &mut rusqlite::Connection) -> Result<()> {
    conn.progress_handler(
        20_000,
        Some(|| {
            crate::blocking(|| std::thread::sleep(std::time::Duration::from_micros(50)));
            false
        }),
    )?;
    Ok(())
}

/// Mirrors `rusqlite::OptionalExtension`: turn a "no rows" error into `None`.
pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}
impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.downcast_ref::<NoRows>().is_some() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Which backend a [`Db`] talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

// ------------------------------------------------------------------ values

/// A single value carried into or out of the database, independent of backend.
#[derive(Clone, Debug)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Val {
    fn kind(&self) -> &'static str {
        match self {
            Val::Null => "nothing",
            Val::Int(_) => "integer",
            Val::Real(_) => "real",
            Val::Text(_) => "text",
            Val::Blob(_) => "blob",
        }
    }
}

macro_rules! val_from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Val { fn from(v: $t) -> Self { Val::Int(v as i64) } }
    )*};
}
val_from_int!(i64, i32, i16, i8, u32, u16, u8, usize);

impl From<bool> for Val {
    fn from(v: bool) -> Self {
        Val::Int(v as i64)
    }
}
impl From<f64> for Val {
    fn from(v: f64) -> Self {
        Val::Real(v)
    }
}
impl From<&str> for Val {
    fn from(v: &str) -> Self {
        Val::Text(v.to_string())
    }
}
impl From<String> for Val {
    fn from(v: String) -> Self {
        Val::Text(v)
    }
}
impl From<&String> for Val {
    fn from(v: &String) -> Self {
        Val::Text(v.clone())
    }
}
impl From<Vec<u8>> for Val {
    fn from(v: Vec<u8>) -> Self {
        Val::Blob(v)
    }
}
impl From<&[u8]> for Val {
    fn from(v: &[u8]) -> Self {
        Val::Blob(v.to_vec())
    }
}
impl From<&Vec<u8>> for Val {
    fn from(v: &Vec<u8>) -> Self {
        Val::Blob(v.clone())
    }
}
impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(x) => x.into(),
            None => Val::Null,
        }
    }
}
/// Borrowed `Copy` scalars, e.g. `&i64` from iterating a slice of ids, or
/// `&&str`. (A blanket `impl<T: Copy> From<&T>` would collide with the
/// `&String`/`&[u8]` impls under coherence, so these are spelled out.)
macro_rules! val_from_ref {
    ($($t:ty),*) => {$(
        impl From<&$t> for Val { fn from(v: &$t) -> Self { (*v).into() } }
    )*};
}
val_from_ref!(i64, i32, i16, i8, u32, u16, u8, usize, bool, f64);
impl From<&&str> for Val {
    fn from(v: &&str) -> Self {
        Val::Text((*v).to_string())
    }
}

/// Parameters passed to a statement. Implemented for `Vec<Val>` (what the
/// `params!` macro builds) and for small homogeneous arrays like `[id]`.
pub trait IntoParams {
    fn into_params(self) -> Vec<Val>;
}
impl IntoParams for Vec<Val> {
    fn into_params(self) -> Vec<Val> {
        self
    }
}
impl<T: Into<Val>, const N: usize> IntoParams for [T; N] {
    fn into_params(self) -> Vec<Val> {
        self.into_iter().map(Into::into).collect()
    }
}

/// Build a `Vec<Val>` from heterogeneous arguments, e.g. `params![id, name]`.
macro_rules! params {
    () => { ::std::vec::Vec::<$crate::db::Val>::new() };
    ($($v:expr),+ $(,)?) => { ::std::vec![$($crate::db::Val::from($v)),+] };
}
pub(crate) use params;

// ---------------------------------------------------------------- failures

/// Something is wrong with the database itself. What it says names statements
/// and tables and is for the log: people are told that something went wrong.
#[derive(Debug)]
pub struct Failure(pub String);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Failure {}

/// Whether an error is the database's: then nothing is known about what was
/// asked for.
pub fn failed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Failure>() || c.is::<rusqlite::Error>() || c.is::<postgres::Error>())
}

macro_rules! failure {
    ($($text:tt)*) => {
        anyhow::Error::new($crate::db::Failure(format!($($text)*)))
    };
}

// -------------------------------------------------------------------- rows

/// One row read back from the database, as a list of [`Val`]s.
pub struct Row {
    cols: Vec<Val>,
}

/// Column index. Mirrors `rusqlite` so `r.get::<_, i64>(3)` keeps working.
pub trait RowIdx {
    fn idx(self) -> usize;
}
impl RowIdx for usize {
    fn idx(self) -> usize {
        self
    }
}

impl Row {
    pub fn get<I: RowIdx, T: FromVal>(&self, i: I) -> Result<T> {
        let i = i.idx();
        let v = self.cols.get(i).ok_or_else(|| failure!("column {i} out of range"))?;
        T::from_val(v)
    }
}

/// Convert a stored [`Val`] into a concrete Rust type.
pub trait FromVal: Sized {
    fn from_val(v: &Val) -> Result<Self>;
}
impl FromVal for i64 {
    fn from_val(v: &Val) -> Result<Self> {
        match v {
            Val::Int(x) => Ok(*x),
            Val::Real(x) => Ok(*x as i64),
            _ => Err(failure!("expected integer, found {}", v.kind())),
        }
    }
}
impl FromVal for i32 {
    fn from_val(v: &Val) -> Result<Self> {
        Ok(i64::from_val(v)? as i32)
    }
}
impl FromVal for u32 {
    fn from_val(v: &Val) -> Result<Self> {
        Ok(i64::from_val(v)? as u32)
    }
}
impl FromVal for bool {
    fn from_val(v: &Val) -> Result<Self> {
        Ok(i64::from_val(v)? != 0)
    }
}
impl FromVal for f64 {
    fn from_val(v: &Val) -> Result<Self> {
        match v {
            Val::Real(x) => Ok(*x),
            Val::Int(x) => Ok(*x as f64),
            _ => Err(failure!("expected real, found {}", v.kind())),
        }
    }
}
impl FromVal for String {
    fn from_val(v: &Val) -> Result<Self> {
        match v {
            Val::Text(s) => Ok(s.clone()),
            _ => Err(failure!("expected text, found {}", v.kind())),
        }
    }
}
impl FromVal for Vec<u8> {
    fn from_val(v: &Val) -> Result<Self> {
        match v {
            Val::Blob(b) => Ok(b.clone()),
            Val::Text(s) => Ok(s.clone().into_bytes()),
            _ => Err(failure!("expected blob, found {}", v.kind())),
        }
    }
}
impl<T: FromVal> FromVal for Option<T> {
    fn from_val(v: &Val) -> Result<Self> {
        match v {
            Val::Null => Ok(None),
            _ => Ok(Some(T::from_val(v)?)),
        }
    }
}

// ------------------------------------------------------- the connection

/// A database connection: either embedded SQLite or a PostgreSQL worker.
pub struct Db {
    kind: Kind,
    rights: Cell<bool>,
}

enum Kind {
    Sqlite(rusqlite::Connection),
    Postgres(PgHandle),
}

impl From<Kind> for Db {
    fn from(kind: Kind) -> Db {
        Db { kind, rights: Cell::new(false) }
    }
}

impl Db {
    /// Open the embedded SQLite database at `path`, creating it if needed.
    pub fn open_sqlite(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut conn = rusqlite::Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
        make_way(&mut conn)?;
        Ok(Kind::Sqlite(conn).into())
    }

    /// Open a read-only connection to the SQLite database at `path` (already
    /// set up by the main connection). With WAL, readers run alongside each
    /// other and alongside the writer; `query_only` makes any write through
    /// one fail instead of slipping past the writer's lock.
    pub fn open_sqlite_reader(path: &Path) -> Result<Db> {
        let mut conn = rusqlite::Connection::open(path)?;
        conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")?;
        make_way(&mut conn)?;
        Ok(Kind::Sqlite(conn).into())
    }

    /// Connect to a PostgreSQL server. The connection runs on a dedicated
    /// worker thread; `url` is a libpq-style connection string, e.g.
    /// `host=/var/run/postgresql user=ondura dbname=ondura`.
    pub fn connect_postgres(url: &str) -> Result<Db> {
        Ok(Kind::Postgres(pg::spawn(url, None)?).into())
    }

    /// A read-only connection to the PostgreSQL server (any write through it
    /// fails), on a worker thread of its own like the main connection.
    pub fn connect_postgres_reader(url: &str) -> Result<Db> {
        // Set again on every new connection.
        Ok(Kind::Postgres(pg::spawn(url, Some("SET default_transaction_read_only = on"))?).into())
    }

    pub fn backend(&self) -> Backend {
        match self.kind {
            Kind::Sqlite(_) => Backend::Sqlite,
            Kind::Postgres(_) => Backend::Postgres,
        }
    }

    /// Whether somebody's rights changed through this connection (see
    /// [`RIGHTS`]) since this was asked last.
    pub fn changed_rights(&self) -> bool {
        self.rights.replace(false)
    }

    /// Run several statements separated by `;` (schema setup). The SQL is in
    /// SQLite dialect and is translated for PostgreSQL.
    pub fn execute_batch(&mut self, sql: &str) -> Result<()> {
        match &self.kind {
            Kind::Sqlite(c) => Ok(c.execute_batch(sql)?),
            Kind::Postgres(h) => h.batch(&pg::schema_to_pg(sql)),
        }
    }

    pub fn execute(&self, sql: &str, params: impl IntoParams) -> Result<u64> {
        let p = params.into_params();
        let rows = match &self.kind {
            Kind::Sqlite(c) => c.execute(&fresh_id(sql), params_from_iter(p.iter().map(sqlite_value)))? as u64,
            Kind::Postgres(h) => h.execute(&pg::sql_to_pg(sql), p)?,
        };
        note_rights(&self.rights, sql, rows as usize);
        Ok(rows)
    }

    pub fn query_all<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        let p = params.into_params();
        #[cfg(test)]
        asked::note(sql);
        let list = match &self.kind {
            Kind::Sqlite(c) => sqlite_query(c, sql, p, f)?,
            Kind::Postgres(h) => h.query(&pg::sql_to_pg(sql), p, f)?,
        };
        note_rights(&self.rights, sql, list.len());
        Ok(list)
    }

    pub fn query_opt<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<Option<T>> {
        Ok(self.query_all(sql, params, f)?.into_iter().next())
    }

    pub fn query_one<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<T> {
        self.query_opt(sql, params, f)?.ok_or_else(|| failure!("query returned no rows"))
    }

    /// Fetch exactly one row, like `rusqlite`'s `query_row`. Returns the
    /// [`NoRows`] error when the query matched nothing, so `.optional()` can
    /// turn that into `Ok(None)`.
    pub fn query_row<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<T> {
        self.query_opt(sql, params, f)?.ok_or_else(|| NoRows.into())
    }

    /// Compatibility shim for the `let st = db.prepare(sql)?; st.query_map(..)`
    /// idiom: the returned [`Stmt`] runs the query eagerly into a `Vec`.
    pub fn prepare(&self, sql: &str) -> Result<Stmt<'_>> {
        Ok(Stmt { db: self, sql: sql.to_string() })
    }

    pub fn transaction(&mut self) -> Result<Tx<'_>> {
        let kind = match &mut self.kind {
            Kind::Sqlite(c) => TxKind::Sqlite(Some(c.transaction()?)),
            Kind::Postgres(h) => {
                h.batch("BEGIN")?;
                TxKind::Postgres { sender: h.sender.clone(), done: false, _marker: PhantomData }
            }
        };
        Ok(Tx { kind, rights: &self.rights })
    }
}

/// A "prepared" statement. For the abstraction this just remembers the SQL;
/// [`Stmt::query_map`] runs it and collects every row into a `Vec`, matching
/// how the storage code used `rusqlite`'s `query_map(...).collect()`.
pub struct Stmt<'a> {
    db: &'a Db,
    sql: String,
}
impl Stmt<'_> {
    pub fn query_map<T>(&self, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        self.db.query_all(&self.sql, params, f)
    }
}

/// An open transaction. Mirrors the [`Db`] query API; call [`Tx::commit`] to
/// keep the changes (dropping without commit rolls back).
pub struct Tx<'a> {
    kind: TxKind<'a>,
    rights: &'a Cell<bool>,
}

enum TxKind<'a> {
    Sqlite(Option<rusqlite::Transaction<'a>>),
    Postgres { sender: Sender<pg::Cmd>, done: bool, _marker: PhantomData<&'a mut ()> },
}

impl Tx<'_> {
    pub fn execute(&self, sql: &str, params: impl IntoParams) -> Result<u64> {
        let p = params.into_params();
        let rows = match &self.kind {
            TxKind::Sqlite(t) => {
                let t = t.as_ref().ok_or_else(|| failure!("transaction already finished"))?;
                t.execute(&fresh_id(sql), params_from_iter(p.iter().map(sqlite_value)))? as u64
            }
            TxKind::Postgres { sender, .. } => pg::exec(sender, &pg::sql_to_pg(sql), p)?,
        };
        note_rights(self.rights, sql, rows as usize);
        Ok(rows)
    }

    pub fn query_all<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        let p = params.into_params();
        let list = match &self.kind {
            TxKind::Sqlite(t) => {
                let t = t.as_ref().ok_or_else(|| failure!("transaction already finished"))?;
                sqlite_query(t, sql, p, f)?
            }
            TxKind::Postgres { sender, .. } => pg::query(sender, &pg::sql_to_pg(sql), p, f)?,
        };
        note_rights(self.rights, sql, list.len());
        Ok(list)
    }

    pub fn query_opt<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<Option<T>> {
        Ok(self.query_all(sql, params, f)?.into_iter().next())
    }

    pub fn query_one<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<T> {
        self.query_opt(sql, params, f)?.ok_or_else(|| failure!("query returned no rows"))
    }

    pub fn query_row<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<T> {
        self.query_opt(sql, params, f)?.ok_or_else(|| NoRows.into())
    }

    pub fn commit(mut self) -> Result<()> {
        match &mut self.kind {
            TxKind::Sqlite(t) => {
                if let Some(t) = t.take() {
                    t.commit()?;
                }
                Ok(())
            }
            TxKind::Postgres { sender, done, .. } => {
                pg::batch(sender, "COMMIT")?;
                *done = true;
                Ok(())
            }
        }
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        // SQLite rolls back automatically when the Transaction is dropped.
        // PostgreSQL needs an explicit ROLLBACK if the caller never committed.
        if let TxKind::Postgres { sender, done, .. } = &mut self.kind
            && !*done {
                let _ = pg::batch(sender, "ROLLBACK");
            }
    }
}

// -------------------------------------------------- who may do what

/// Tables that say who may do what. Whoever has a document open stays only as
/// long as they may, so a change here is told to the open connections at once
/// (see `Store::rights`), wherever in the program it is made. With columns:
/// only rows that go away and changes of these columns, since others change
/// all the time or take nothing from anybody.
const RIGHTS: &[(&str, Option<&[&str]>)] = &[
    ("admin_role_members", None),
    ("app_passwords", Some(&[])),
    ("collab_docs", Some(&["owner_id"])),
    ("collab_links", None),
    ("collab_shares", None),
    ("drive_approvals", None),
    ("drive_checkouts", None),
    ("drive_item_acl", None),
    ("drive_items", Some(&["drive_id", "parent_id", "trashed", "doc_id"])),
    ("drive_links", None),
    ("drive_members", None),
    ("drive_restricted", None),
    ("drive_settings", None),
    ("drives", Some(&["kind", "owner_id"])),
    ("item_labels", None),
    ("ldap_links", Some(&[])),
    ("link_options", Some(&["upload_only"])),
    ("link_passwords", None),
    ("notebook_members", None),
    ("notebook_pages", Some(&["notebook_id"])),
    ("notebooks", None),
    ("office_sessions", Some(&[])),
    ("passkeys", Some(&[])),
    ("sensitivity_labels", None),
    ("sessions", Some(&[])),
    ("signin_rules", None),
    ("site_members", None),
    ("sites", None),
    ("totp", Some(&["enabled"])),
    ("users", Some(&["enabled", "password", "settings"])),
];

/// Remembers in `rights` when a statement that changed `rows` may have taken
/// a right from somebody.
fn note_rights(rights: &Cell<bool>, sql: &str, rows: usize) {
    if rows > 0 && !rights.get() && !sql.starts_with("SELECT") && takes_rights(sql) {
        rights.set(true);
    }
}

fn takes_rights(sql: &str) -> bool {
    let after = |verb: &'static str| {
        sql.split(verb).skip(1).filter_map(|rest| {
            let name = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()?;
            RIGHTS.iter().find(|r| r.0 == name).map(|r| (r.1, rest))
        })
    };
    after("DELETE FROM ").next().is_some()
        || after("INSERT INTO ").any(|(columns, _)| columns.is_none())
        || after("UPDATE ").any(|(columns, rest)| {
            let set = rest.split(" WHERE ").next().unwrap_or_default();
            columns.is_none_or(|c| c.iter().any(|c| set.contains(&format!(" {c} ="))))
        })
}

/// Which tables a test asked for, to see that [`RIGHTS`] has them all.
#[cfg(test)]
pub(crate) mod asked {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    thread_local! {
        static TABLES: RefCell<Option<BTreeSet<String>>> = const { RefCell::new(None) };
    }

    pub(super) fn note(sql: &str) {
        TABLES.with_borrow_mut(|tables| {
            let Some(tables) = tables else { return };
            for verb in ["FROM ", "JOIN "] {
                tables.extend(sql.split(verb).skip(1).filter_map(|rest| rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()).filter(|t| !t.is_empty()).map(String::from));
            }
        });
    }

    /// The tables that `f` reads (on this thread).
    pub fn by(f: impl FnOnce()) -> BTreeSet<String> {
        TABLES.set(Some(BTreeSet::new()));
        f();
        TABLES.take().unwrap_or_default()
    }

    /// Whether a change of `table` is told to the open connections.
    pub fn is_told(table: &str) -> bool {
        super::RIGHTS.iter().any(|r| r.0 == table)
    }
}

// ------------------------------------------------------ ids are used once

/// Tables whose rows SQLite numbers itself (see [`Db::keep_ids`]).
static NUMBERED: OnceLock<HashSet<String>> = OnceLock::new();

/// Tables a test takes away for a moment (see `Store::take_away`), to see what
/// clients are told when the database can't answer. That PostgreSQL misses
/// them is no mistake.
#[cfg(test)]
pub(crate) const TAKEN_AWAY: &[&str] = &[
    "aliases",
    "app_passwords",
    "calendar_shares",
    "chat_messages",
    "collab_docs",
    "dav_names",
    "dms_docs",
    "dms_labels",
    "dms_shares",
    "domains",
    "drive_approvals",
    "drive_items",
    "drive_members",
    "drive_restricted",
    "folders",
    "items",
    "mail_group_members",
    "mail_groups",
    "managed_devices",
    "meta",
    "nc_notes",
    "passkeys",
    "sessions",
    "signin_rules",
    "site_events",
    "site_members",
    "totp",
    "users",
];

impl Db {
    /// Never give the id of a deleted row to another one. PostgreSQL doesn't,
    /// but SQLite hands out the highest id again once its row is gone, and
    /// what still names it would mean the wrong thing: the messages of a
    /// deleted account the next account, a meeting's old conversation the
    /// next one two people start.
    ///
    /// Triggers note the highest id deleted from each of `tables` (also when
    /// it goes along with another row), and [`fresh_id`] numbers new rows
    /// after it. `named` says where ids of rows deleted before this existed
    /// may still be found: `(table, where, column)`.
    pub fn keep_ids(&mut self, tables: &[&str], named: &[(&str, &str, &str)]) -> Result<()> {
        if self.backend() == Backend::Postgres {
            return Ok(());
        }
        let mut sql = String::from("CREATE TABLE IF NOT EXISTS used_ids (tab TEXT PRIMARY KEY, last INTEGER NOT NULL);");
        for t in tables {
            sql += &format!(
                "CREATE TRIGGER IF NOT EXISTS used_id_{t} AFTER DELETE ON {t} WHEN OLD.id > COALESCE((SELECT MAX(id) FROM {t}), 0)
                 BEGIN INSERT INTO used_ids (tab, last) VALUES ('{t}', OLD.id) ON CONFLICT (tab) DO UPDATE SET last = MAX(last, excluded.last); END;"
            );
        }
        self.execute_batch(&sql)?;
        for t in tables {
            let places: Vec<String> = named.iter().filter(|n| n.0 == *t).map(|(_, place, column)| format!("SELECT MAX({column}) AS id FROM {place}")).collect();
            if !places.is_empty() && self.query_opt("SELECT last FROM used_ids WHERE tab = ?1", [*t], |r| r.get::<_, i64>(0))?.is_none() {
                self.execute(&format!("INSERT INTO used_ids (tab, last) SELECT '{t}', COALESCE(MAX(id), 0) FROM ({})", places.join(" UNION ALL ")), [] as [i64; 0])?;
            }
        }
        let _ = NUMBERED.set(tables.iter().map(|t| t.to_string()).collect());
        Ok(())
    }
}

/// For SQLite: a row added to one of the [`NUMBERED`] tables gets the id
/// after the highest one ever used there. (Where that row is still there,
/// the `NULL` lets SQLite count on as usual.)
fn fresh_id(sql: &str) -> Cow<'_, str> {
    let numbered = || {
        let (table, rest) = sql.trim_start().strip_prefix("INSERT INTO ")?.split_once('(')?;
        let (columns, rest) = rest.split_once(')')?;
        let values = rest.trim_start().strip_prefix("VALUES")?.trim_start().strip_prefix('(')?;
        let table = table.trim();
        if !NUMBERED.get()?.contains(table) || columns.split(',').any(|c| c.trim() == "id") {
            return None;
        }
        Some(format!("INSERT INTO {table} (id, {columns}) VALUES ((SELECT last + 1 FROM used_ids WHERE tab = '{table}' AND last > (SELECT COALESCE(MAX(id), 0) FROM {table})), {values}"))
    };
    numbered().map_or(Cow::Borrowed(sql), Cow::Owned)
}

// ------------------------------------------------------------ sqlite glue

fn sqlite_value(v: &Val) -> rusqlite::types::Value {
    use rusqlite::types::Value;
    match v {
        Val::Null => Value::Null,
        Val::Int(i) => Value::Integer(*i),
        Val::Real(r) => Value::Real(*r),
        Val::Text(s) => Value::Text(s.clone()),
        Val::Blob(b) => Value::Blob(b.clone()),
    }
}

fn sqlite_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    use rusqlite::types::ValueRef;
    let n = r.as_ref().column_count();
    let mut cols = Vec::with_capacity(n);
    for i in 0..n {
        let v = match r.get_ref(i)? {
            ValueRef::Null => Val::Null,
            ValueRef::Integer(x) => Val::Int(x),
            ValueRef::Real(x) => Val::Real(x),
            ValueRef::Text(t) => Val::Text(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Blob(b) => Val::Blob(b.to_vec()),
        };
        cols.push(v);
    }
    Ok(Row { cols })
}

fn sqlite_query<T>(conn: &rusqlite::Connection, sql: &str, params: Vec<Val>, mut f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
    let mut stmt = conn.prepare(&fresh_id(sql))?;
    let mut rows = stmt.query(params_from_iter(params.iter().map(sqlite_value)))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let row = sqlite_row(r)?;
        out.push(f(&row)?);
    }
    Ok(out)
}

// --------------------------------------------------------- postgres glue

/// Handle to the PostgreSQL worker thread.
pub struct PgHandle {
    sender: Sender<pg::Cmd>,
}
impl PgHandle {
    fn execute(&self, sql: &str, params: Vec<Val>) -> Result<u64> {
        pg::exec(&self.sender, sql, params)
    }
    fn query<T>(&self, sql: &str, params: Vec<Val>, f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        pg::query(&self.sender, sql, params, f)
    }
    fn batch(&self, sql: &str) -> Result<()> {
        pg::batch(&self.sender, sql)
    }
}

mod pg {
    use super::{Row, Val};
    use anyhow::{Result, anyhow};
    use postgres::error::SqlState;
    use postgres::types::{IsNull, ToSql, Type, to_sql_checked};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
    use std::time::{Duration, Instant};

    /// A request to the worker thread. Each carries a reply channel.
    pub enum Cmd {
        Exec { sql: String, params: Vec<Val>, resp: Sender<Result<u64>> },
        Query { sql: String, params: Vec<Val>, resp: Sender<Result<Vec<Row>>> },
        Batch { sql: String, resp: Sender<Result<()>> },
    }

    /// Start the worker thread and connect. Returns once the connection is
    /// established (or fails). `init` runs on every new connection.
    pub fn spawn(url: &str, init: Option<&str>) -> Result<super::PgHandle> {
        let (tx, rx) = channel::<Cmd>();
        let (ready_tx, ready_rx) = channel::<Result<()>>();
        let url = url.to_string();
        let init = init.map(str::to_string);
        std::thread::Builder::new().name("ondura-postgres".into()).spawn(move || {
            let client = match connect(&url, init.as_deref()) {
                Ok(c) => {
                    let _ = ready_tx.send(Ok(()));
                    c
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            let mut w = Worker { url, init, client: Some(client), in_tx: false, tx_lost: false, tx_failed: false, lost: None, next_try: None };
            for cmd in rx {
                match cmd {
                    Cmd::Exec { sql, params, resp } => {
                        let _ = resp.send(w.run(&sql, |c| run_exec(c, &sql, &params)));
                    }
                    Cmd::Query { sql, params, resp } => {
                        let _ = resp.send(w.run(&sql, |c| run_query(c, &sql, &params)));
                    }
                    Cmd::Batch { sql, resp } => {
                        let _ = resp.send(w.batch(&sql));
                    }
                }
            }
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(super::PgHandle { sender: tx }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(failure!("PostgreSQL worker did not start")),
        }
    }

    /// Why there is no connection.
    struct NotConnected {
        why: String,
        /// It is only a matter of time: PostgreSQL isn't running, or is on its
        /// way up or down.
        soon: bool,
    }

    impl From<NotConnected> for anyhow::Error {
        fn from(e: NotConnected) -> Self {
            failure!("{}", e.why)
        }
    }

    fn connect(url: &str, init: Option<&str>) -> std::result::Result<postgres::Client, NotConnected> {
        let refused = |e: postgres::Error| {
            use std::error::Error;
            // The useful message (e.g. FATAL: role "ondura" does not exist)
            // is in the error's source, not its terse Display.
            let detail = e.source().map(|s| s.to_string()).unwrap_or_else(|| e.to_string());
            let soon = is_gone(&e) || e.code() == Some(&SqlState::TOO_MANY_CONNECTIONS);
            NotConnected { why: format!("connect PostgreSQL ({}): {detail}", place(url)), soon }
        };
        let mut config: postgres::Config = url.parse().map_err(refused)?;
        // A machine that doesn't answer at all: minutes, unless told otherwise.
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(Duration::from_secs(5));
        }
        let mut c = config.connect(postgres::NoTls).map_err(refused)?;
        if let Some(sql) = init {
            c.batch_execute(sql).map_err(refused)?;
        }
        Ok(c)
    }

    /// Where the database is, for the log. The connection string itself can
    /// have a password in it.
    fn place(url: &str) -> String {
        use postgres::config::Host;
        let Ok(c) = url.parse::<postgres::Config>() else { return "database.url".into() };
        let hosts: Vec<String> = c
            .get_hosts()
            .iter()
            .map(|h| match h {
                Host::Tcp(name) => name.clone(),
                Host::Unix(folder) => folder.display().to_string(),
            })
            .collect();
        let user = c.get_user().map(|u| format!(" user={u}")).unwrap_or_default();
        let name = c.get_dbname().map(|d| format!(" dbname={d}")).unwrap_or_default();
        format!("host={}{user}{name}", hosts.join(","))
    }

    /// Whether an error means the connection is gone (rather than the
    /// server refusing a statement).
    fn connection_lost(e: &anyhow::Error) -> bool {
        e.chain().any(|c| c.downcast_ref::<postgres::Error>().is_some_and(is_gone) || c.downcast_ref::<std::io::Error>().is_some())
    }

    /// The same for PostgreSQL's own error. When it is stopped, it says so to
    /// those it works for; what they asked for wasn't done.
    fn is_gone(e: &postgres::Error) -> bool {
        match e.code() {
            Some(code) => [SqlState::ADMIN_SHUTDOWN, SqlState::CRASH_SHUTDOWN, SqlState::CANNOT_CONNECT_NOW].contains(code),
            None => e.is_closed() || e.source_is_io(),
        }
    }

    trait SourceIsIo {
        fn source_is_io(&self) -> bool;
    }
    impl SourceIsIo for postgres::Error {
        fn source_is_io(&self) -> bool {
            use std::error::Error;
            let mut src = self.source();
            while let Some(s) = src {
                if s.is::<std::io::Error>() {
                    return true;
                }
                src = s.source();
            }
            false
        }
    }

    /// A worker's connection and whether a transaction is open on it.
    struct Worker {
        url: String,
        init: Option<String>,
        /// `None` while PostgreSQL can't be reached.
        client: Option<postgres::Client>,
        in_tx: bool,
        /// The connection was lost inside the open transaction.
        tx_lost: bool,
        /// PostgreSQL refused a statement of the open transaction, and with it
        /// all of the transaction.
        tx_failed: bool,
        /// Since when there is no connection.
        lost: Option<Instant>,
        /// Not tried again before this time.
        next_try: Option<Instant>,
    }

    /// How long a statement waits when the connection has just been lost.
    /// PostgreSQL is restarted within seconds, for an update for example, and
    /// nobody has to notice: neither a mail that comes in at that moment nor
    /// a phone that asks for its calendar.
    const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 10 });

    impl Worker {
        /// The connection, connecting again if it is gone.
        fn client(&mut self) -> Result<&mut postgres::Client> {
            if self.client.as_ref().is_some_and(|c| c.is_closed()) {
                self.client = None;
            }
            while self.client.is_none() {
                let lost = *self.lost.get_or_insert_with(Instant::now);
                if self.next_try.is_some_and(|t| Instant::now() < t) {
                    return Err(failure!("PostgreSQL is not reachable"));
                }
                let asked = Instant::now();
                match connect(&self.url, self.init.as_deref()) {
                    Ok(c) => {
                        tracing::info!("PostgreSQL: connected again");
                        self.client = Some(c);
                        (self.lost, self.next_try) = (None, None);
                    }
                    Err(e) if e.soon && lost.elapsed() < PATIENCE => std::thread::sleep(Duration::from_millis(200)),
                    Err(e) => {
                        // From now on it is asked now and then, and the
                        // statements in between fail at once.
                        self.next_try = Some(Instant::now() + asked.elapsed().max(Duration::from_secs(1)));
                        return Err(e.into());
                    }
                }
            }
            Ok(self.client.as_mut().expect("connected"))
        }

        /// Run a statement; on a lost connection outside a transaction once
        /// more on a new one.
        fn run<T>(&mut self, sql: &str, mut f: impl FnMut(&mut postgres::Client) -> Result<T>) -> Result<T> {
            if self.tx_lost {
                return Err(failure!("the connection to PostgreSQL was lost during the transaction (while running: {sql})"));
            }
            if self.in_tx && self.client.as_ref().is_none_or(|c| c.is_closed()) {
                self.tx_lost = true;
                self.client = None;
                return Err(failure!("the connection to PostgreSQL was lost during the transaction (while running: {sql})"));
            }
            let first = f(self.client()?);
            match first {
                Err(e) if connection_lost(&e) => {
                    self.client = None;
                    if self.in_tx {
                        self.tx_lost = true;
                        return Err(e);
                    }
                    tracing::warn!("PostgreSQL: connection lost ({e:#}); connecting again");
                    f(self.client()?)
                }
                Err(e) => {
                    self.tx_failed |= self.in_tx && e.chain().any(|c| c.downcast_ref::<postgres::Error>().is_some_and(|p| p.as_db_error().is_some()));
                    Err(e)
                }
                done => done,
            }
        }

        /// `BEGIN`, `COMMIT`, `ROLLBACK` and other batches, keeping track of
        /// the transaction.
        fn batch(&mut self, sql: &str) -> Result<()> {
            let word = sql.trim().to_ascii_uppercase();
            match word.as_str() {
                "COMMIT" | "ROLLBACK" if self.tx_lost => {
                    (self.in_tx, self.tx_lost, self.tx_failed) = (false, false, false);
                    if word == "COMMIT" {
                        return Err(failure!("the connection to PostgreSQL was lost during the transaction; nothing was saved"));
                    }
                    Ok(())
                }
                // Asked to keep a transaction in which a statement was refused,
                // PostgreSQL drops it and says yes. Whoever went on after that
                // would take for saved what isn't.
                "COMMIT" if self.tx_failed => {
                    let _ = self.batch("ROLLBACK");
                    Err(failure!("a statement of the transaction was refused; nothing was saved"))
                }
                "COMMIT" | "ROLLBACK" => {
                    let r = self.run(sql, |c| c.batch_execute(sql).map_err(|e| anyhow!(e)));
                    (self.in_tx, self.tx_lost, self.tx_failed) = (false, false, false);
                    r
                }
                "BEGIN" => {
                    self.run(sql, |c| c.batch_execute(sql).map_err(|e| anyhow!(e)))?;
                    self.in_tx = true;
                    Ok(())
                }
                _ => self.run(sql, |c| c.batch_execute(sql).map_err(|e| anyhow!(e))),
            }
        }
    }

    /// Format a `postgres` error with the server's own message, which lives in
    /// the error's source rather than its terse `Display` ("db error").
    fn pg_err(e: postgres::Error, sql: &str) -> anyhow::Error {
        use std::error::Error;
        let detail = e.source().map(|s| s.to_string()).unwrap_or_else(|| e.to_string());
        // The whole suite on PostgreSQL (ONDURA_TEST_PG_ALL): every refused
        // statement goes to a list, also those the code shrugs off.
        #[cfg(test)]
        if let Some(path) = std::env::var_os("ONDURA_TEST_PG_ERRORS")
            && !super::TAKEN_AWAY.iter().any(|t| detail.ends_with(&format!("relation \"{t}\" does not exist")))
        {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{detail} || {}", sql.replace('\n', " "));
            }
        }
        // The `postgres` error stays in the chain, so a lost connection is recognized.
        anyhow::Error::new(e).context(format!("{detail} (while running: {sql})"))
    }

    fn run_exec(client: &mut postgres::Client, sql: &str, params: &[Val]) -> Result<u64> {
        let refs = pg_refs(params);
        client.execute(sql, &refs).map_err(|e| pg_err(e, sql))
    }

    fn run_query(client: &mut postgres::Client, sql: &str, params: &[Val]) -> Result<Vec<Row>> {
        let refs = pg_refs(params);
        let rows = client.query(sql, &refs).map_err(|e| pg_err(e, sql))?;
        rows.iter().map(pg_row).collect()
    }

    fn pg_refs(params: &[Val]) -> Vec<&(dyn ToSql + Sync)> {
        params.iter().map(|v| v as &(dyn ToSql + Sync)).collect()
    }

    fn pg_row(row: &postgres::Row) -> Result<Row> {
        let mut cols = Vec::with_capacity(row.len());
        for i in 0..row.len() {
            let ty = row.columns()[i].type_().clone();
            let v = if ty == Type::INT8 {
                row.try_get::<_, Option<i64>>(i)?.map(Val::Int).unwrap_or(Val::Null)
            } else if ty == Type::INT4 {
                row.try_get::<_, Option<i32>>(i)?.map(|x| Val::Int(x as i64)).unwrap_or(Val::Null)
            } else if ty == Type::INT2 {
                row.try_get::<_, Option<i16>>(i)?.map(|x| Val::Int(x as i64)).unwrap_or(Val::Null)
            } else if ty == Type::BOOL {
                row.try_get::<_, Option<bool>>(i)?.map(|b| Val::Int(b as i64)).unwrap_or(Val::Null)
            } else if ty == Type::FLOAT8 {
                row.try_get::<_, Option<f64>>(i)?.map(Val::Real).unwrap_or(Val::Null)
            } else if ty == Type::FLOAT4 {
                row.try_get::<_, Option<f32>>(i)?.map(|x| Val::Real(x as f64)).unwrap_or(Val::Null)
            } else if ty == Type::BYTEA {
                row.try_get::<_, Option<Vec<u8>>>(i)?.map(Val::Blob).unwrap_or(Val::Null)
            } else {
                row.try_get::<_, Option<String>>(i)?.map(Val::Text).unwrap_or(Val::Null)
            };
            cols.push(v);
        }
        Ok(Row { cols })
    }

    // --- synchronous request helpers (called while the Store mutex is held) --

    pub fn exec(sender: &Sender<Cmd>, sql: &str, params: Vec<Val>) -> Result<u64> {
        let (resp, rx) = channel();
        sender.send(Cmd::Exec { sql: sql.to_string(), params, resp }).map_err(|_| failure!("PostgreSQL worker gone"))?;
        answer(&rx)
    }

    pub fn query<T>(sender: &Sender<Cmd>, sql: &str, params: Vec<Val>, f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        let (resp, rx) = channel();
        sender.send(Cmd::Query { sql: sql.to_string(), params, resp }).map_err(|_| failure!("PostgreSQL worker gone"))?;
        let rows = answer(&rx)?;
        rows.iter().map(f).collect()
    }

    pub fn batch(sender: &Sender<Cmd>, sql: &str) -> Result<()> {
        let (resp, rx) = channel();
        sender.send(Cmd::Batch { sql: sql.to_string(), resp }).map_err(|_| failure!("PostgreSQL worker gone"))?;
        answer(&rx)
    }

    /// Waits for the worker's answer. Most come at once. For one that takes
    /// longer, the other tasks of this thread go on elsewhere: a handful of
    /// slow searches would otherwise hold up everything the server does.
    fn answer<T>(rx: &Receiver<Result<T>>) -> Result<T> {
        rx.recv_timeout(super::SOON)
            .or_else(|e| match e {
                RecvTimeoutError::Timeout => crate::blocking(|| rx.recv()).map_err(|_| e),
                RecvTimeoutError::Disconnected => Err(e),
            })
            .map_err(|_| failure!("PostgreSQL worker gone"))?
    }

    // ------------------------------------------------------- parameter codec

    impl ToSql for Val {
        fn to_sql(&self, ty: &Type, out: &mut postgres::types::private::BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            match self {
                Val::Null => Ok(IsNull::Yes),
                Val::Int(i) => {
                    if *ty == Type::INT4 {
                        (*i as i32).to_sql(ty, out)
                    } else if *ty == Type::INT2 {
                        (*i as i16).to_sql(ty, out)
                    } else if *ty == Type::BOOL {
                        (*i != 0).to_sql(ty, out)
                    } else if *ty == Type::FLOAT8 {
                        (*i as f64).to_sql(ty, out)
                    } else if *ty == Type::FLOAT4 {
                        (*i as f32).to_sql(ty, out)
                    } else {
                        i.to_sql(&Type::INT8, out)
                    }
                }
                Val::Real(f) => {
                    if *ty == Type::FLOAT4 {
                        (*f as f32).to_sql(ty, out)
                    } else {
                        f.to_sql(&Type::FLOAT8, out)
                    }
                }
                // PostgreSQL has no zero byte in a text and refuses the whole
                // row. Not left out but replaced, or a name with one would be
                // the same as the name without.
                Val::Text(s) if s.contains('\0') => s.replace('\0', "\u{fffd}").to_sql(ty, out),
                Val::Text(s) => s.to_sql(ty, out),
                Val::Blob(b) => b.to_sql(&Type::BYTEA, out),
            }
        }

        fn accepts(_ty: &Type) -> bool {
            true
        }

        to_sql_checked!();
    }

    // ------------------------------------------------------- SQL translation

    /// Translate a statement from SQLite dialect to PostgreSQL: positional
    /// placeholders `?1` become `$1`, and `LIKE` becomes `ILIKE` to keep
    /// SQLite's case-insensitive ASCII matching.
    pub fn sql_to_pg(sql: &str) -> String {
        let placed = convert_placeholders(sql);
        let ilike = like_to_ilike(&placed);
        // SQLite's implicit `rowid` is PostgreSQL's physical-row id `ctid`.
        word_replace(&ilike, "rowid", "ctid")
    }

    /// Replace a whole-word token outside string literals.
    fn word_replace(sql: &str, from: &str, to: &str) -> String {
        let chars: Vec<char> = sql.chars().collect();
        let mut out = String::with_capacity(sql.len());
        let mut in_str = false;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\'' {
                in_str = !in_str;
                out.push(c);
                i += 1;
                continue;
            }
            if !in_str && matches_keyword(&chars, i, from) && boundary_before(&chars, i) && boundary_after(&chars, i + from.chars().count()) {
                out.push_str(to);
                i += from.chars().count();
                continue;
            }
            out.push(c);
            i += 1;
        }
        out
    }

    fn convert_placeholders(sql: &str) -> String {
        let bytes = sql.as_bytes();
        let mut out = String::with_capacity(sql.len() + 4);
        let mut i = 0;
        let mut in_str = false;
        while i < bytes.len() {
            let c = bytes[i] as char;
            if c == '\'' {
                in_str = !in_str;
                out.push(c);
                i += 1;
            } else if c == '?' && !in_str && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                out.push('$');
                i += 1;
            } else {
                out.push(c);
                i += 1;
            }
        }
        out
    }

    fn like_to_ilike(sql: &str) -> String {
        // Replace the whole-word LIKE (outside string literals) with ILIKE.
        let mut out = String::with_capacity(sql.len() + 8);
        let mut in_str = false;
        let chars: Vec<char> = sql.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\'' {
                in_str = !in_str;
                out.push(c);
                i += 1;
                continue;
            }
            if !in_str
                && (c == 'L' || c == 'l')
                && matches_keyword(&chars, i, "LIKE")
                && boundary_before(&chars, i)
                && boundary_after(&chars, i + 4)
            {
                out.push_str("ILIKE");
                i += 4;
                continue;
            }
            out.push(c);
            i += 1;
        }
        out
    }

    fn matches_keyword(chars: &[char], at: usize, kw: &str) -> bool {
        let kw: Vec<char> = kw.chars().collect();
        if at + kw.len() > chars.len() {
            return false;
        }
        for (j, k) in kw.iter().enumerate() {
            if !chars[at + j].eq_ignore_ascii_case(k) {
                return false;
            }
        }
        true
    }

    fn boundary_before(chars: &[char], at: usize) -> bool {
        at == 0 || !chars[at - 1].is_alphanumeric() && chars[at - 1] != '_'
    }
    fn boundary_after(chars: &[char], at: usize) -> bool {
        at >= chars.len() || !chars[at].is_alphanumeric() && chars[at] != '_'
    }

    /// Translate the SQLite `CREATE TABLE` schema to PostgreSQL types.
    pub fn schema_to_pg(sql: &str) -> String {
        // Order matters: the identity column first, then remaining INTEGER.
        let s = sql.replace("INTEGER PRIMARY KEY", "BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY");
        let s = s.replace("INTEGER", "BIGINT");
        s.replace("BLOB", "BYTEA")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::pg::{schema_to_pg, sql_to_pg};

    #[test]
    fn a_failure_names_the_database_without_its_password() {
        let Err(e) = Db::connect_postgres("host=/nowhere/at/all port=5433 user=ondura password=hunter2 dbname=mail") else { panic!("no database there") };
        let said = format!("{e:#}");
        assert!(said.contains("host=/nowhere/at/all user=ondura dbname=mail"), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
        assert!(failed(&e) && crate::webmail::for_people(&e).is_none());
    }

    #[test]
    fn new_rows_get_ids_after_deleted_ones() {
        let tidy = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        // A table made for this test.
        let (store, user) = crate::store::test_store();
        if store.db().backend() == Backend::Postgres {
            return;
        }
        let q = "INSERT INTO chats (kind, name) VALUES (?1, ?2) RETURNING id";
        assert_eq!(tidy(&fresh_id(q)), "INSERT INTO chats (id, kind, name) VALUES ((SELECT last + 1 FROM used_ids WHERE tab = 'chats' AND last > (SELECT COALESCE(MAX(id), 0) FROM chats)), ?1, ?2) RETURNING id");
        // Rows that bring their id, tables without one and other statements
        // stay as they are.
        for same in ["INSERT INTO chats (id, kind) VALUES (1, 'x')", "INSERT INTO chat_members (chat_id, user_id) VALUES (1, 2)", "UPDATE chats SET name = 'INSERT INTO chats (kind) VALUES (1)'", "INSERT INTO held_items (kind) SELECT kind FROM items"] {
            assert_eq!(fresh_id(same), same);
        }
        let s = &store;
        let lib = s.create_library(user.id, "Team").unwrap();
        let a = s.create_drive_folder(lib, None, "A", user.id).unwrap();
        let b = s.create_drive_folder(lib, None, "B", user.id).unwrap();
        // Deleting a row in the middle changes nothing, the last one's id is
        // skipped, also when it goes with its library, and in a transaction.
        s.delete_drive_item(a).unwrap();
        let c = s.create_drive_folder(lib, None, "C", user.id).unwrap();
        assert_eq!(c, b + 1);
        s.delete_drive_item(c).unwrap();
        s.delete_library(lib).unwrap();
        let lib2 = s.create_library(user.id, "Neu").unwrap();
        assert_eq!(lib2, lib + 1);
        assert_eq!(s.create_drive_folder(lib2, None, "D", user.id).unwrap(), c + 1);
        assert_eq!(s.create_drive_folder(lib2, None, "E", user.id).unwrap(), c + 2);
        let mut db = s.db();
        let tx = db.transaction().unwrap();
        tx.execute("DELETE FROM drive_items", [] as [i64; 0]).unwrap();
        tx.execute("INSERT INTO drive_items (drive_id, kind, name, created, created_by, updated, updated_by) VALUES (?1, 'folder', 'F', 1, 1, 1, 1)", [lib2]).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.query_row("SELECT id FROM drive_items", [] as [i64; 0], |r| r.get::<_, i64>(0)).unwrap(), c + 3);
    }

    #[test]
    fn placeholders_become_dollar() {
        assert_eq!(sql_to_pg("SELECT * FROM t WHERE a = ?1 AND b = ?2"), "SELECT * FROM t WHERE a = $1 AND b = $2");
    }

    #[test]
    fn like_becomes_ilike_outside_strings() {
        assert_eq!(sql_to_pg("SELECT 1 WHERE email LIKE ?1"), "SELECT 1 WHERE email ILIKE $1");
        // A column called "unlike" must not be touched.
        assert_eq!(sql_to_pg("SELECT unliked FROM t"), "SELECT unliked FROM t");
    }

    #[test]
    fn question_marks_in_strings_are_left_alone() {
        assert_eq!(sql_to_pg("SELECT '?1 literal'"), "SELECT '?1 literal'");
    }

    #[test]
    fn schema_types_translate() {
        let pg = schema_to_pg("id INTEGER PRIMARY KEY, n INTEGER NOT NULL, mime BLOB");
        assert!(pg.contains("BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY"));
        assert!(pg.contains("n BIGINT NOT NULL"));
        assert!(pg.contains("mime BYTEA"));
    }

    /// A connection that PostgreSQL cut (as on a restart) is made again:
    /// reads and writes go on, a transaction it broke fails as a whole. Runs
    /// with `ONDURA_TEST_PG` (a throwaway database).
    #[test]
    fn postgres_reconnects() {
        let Ok(url) = std::env::var("ONDURA_TEST_PG") else {
            eprintln!("skipping: set ONDURA_TEST_PG to a libpq connection string to run");
            return;
        };
        use super::{Db, Val};
        let cut = |db: &Db| {
            let pid: i64 = db.query_one("SELECT pg_backend_pid()::BIGINT", Vec::<Val>::new(), |r| r.get(0)).unwrap();
            let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
            admin.execute("SELECT pg_terminate_backend($1::INT)", &[&(pid as i32)]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        let mut db = Db::connect_postgres(&url).unwrap();
        db.execute_batch("DROP TABLE IF EXISTS reconnect_t; CREATE TABLE reconnect_t (n BIGINT)").unwrap();
        cut(&db);
        // The next statements work, on a new connection.
        assert_eq!(db.execute("INSERT INTO reconnect_t (n) VALUES (?1)", vec![Val::Int(1)]).unwrap(), 1);
        cut(&db);
        assert_eq!(db.query_one("SELECT COUNT(*) FROM reconnect_t", Vec::<Val>::new(), |r| r.get::<_, i64>(0)).unwrap(), 1);
        // A transaction cut in the middle: nothing of it is kept, and the next one works.
        {
            let tx = db.transaction().unwrap();
            tx.execute("INSERT INTO reconnect_t (n) VALUES (2)", Vec::<Val>::new()).unwrap();
            let pid: i64 = tx.query_one("SELECT pg_backend_pid()::BIGINT", Vec::<Val>::new(), |r| r.get(0)).unwrap();
            let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
            admin.execute("SELECT pg_terminate_backend($1::INT)", &[&(pid as i32)]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(tx.execute("INSERT INTO reconnect_t (n) VALUES (3)", Vec::<Val>::new()).is_err());
            assert!(tx.commit().is_err());
        }
        assert_eq!(db.query_one("SELECT COUNT(*) FROM reconnect_t", Vec::<Val>::new(), |r| r.get::<_, i64>(0)).unwrap(), 1);
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO reconnect_t (n) VALUES (4)", Vec::<Val>::new()).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.query_one("SELECT COUNT(*) FROM reconnect_t", Vec::<Val>::new(), |r| r.get::<_, i64>(0)).unwrap(), 2);
        // A reader stays read-only after connecting again.
        let reader = Db::connect_postgres_reader(&url).unwrap();
        cut(&reader);
        assert_eq!(reader.query_one("SELECT COUNT(*) FROM reconnect_t", Vec::<Val>::new(), |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert!(reader.execute("INSERT INTO reconnect_t (n) VALUES (5)", Vec::<Val>::new()).is_err());
        // A transaction in which a statement was refused isn't kept, and
        // whoever overlooked that hears of it at the end.
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO reconnect_t (n) VALUES (6)", Vec::<Val>::new()).unwrap();
        assert!(tx.execute("INSERT INTO reconnect_t (n) VALUES ('x')", Vec::<Val>::new()).is_err());
        assert!(tx.commit().is_err());
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO reconnect_t (n) VALUES (7)", Vec::<Val>::new()).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.query_one("SELECT COUNT(*) FROM reconnect_t", Vec::<Val>::new(), |r| r.get::<_, i64>(0)).unwrap(), 3);
        db.execute_batch("DROP TABLE reconnect_t").unwrap();
    }

    /// The way to a PostgreSQL server that can be shut and opened again, as
    /// if the server were stopped and started.
    struct Door {
        config: postgres::Config,
        at: std::net::SocketAddr,
        open: std::sync::Arc<std::sync::Mutex<Option<Vec<std::net::TcpStream>>>>,
    }

    impl Door {
        fn new(url: &str) -> Door {
            // Only to find a port nobody uses.
            let at = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
            let door = Door { config: url.parse().unwrap(), at, open: Default::default() };
            door.open();
            door
        }

        fn url(&self) -> String {
            let word = |w: Option<&str>| w.unwrap_or("postgres").to_string();
            let password = String::from_utf8(self.config.get_password().unwrap_or(b"none").to_vec()).unwrap();
            format!("host=127.0.0.1 port={} user={} dbname={} password={password}", self.at.port(), word(self.config.get_user()), word(self.config.get_dbname()))
        }

        fn open(&self) {
            use postgres::config::Host;
            use std::io::{Read, Write};
            type Ends = (Box<dyn Read + Send>, Box<dyn Write + Send>);
            fn server(config: &postgres::Config) -> Ends {
                let port = config.get_ports().first().copied().unwrap_or(5432);
                match &config.get_hosts()[0] {
                    Host::Tcp(name) => {
                        let s = std::net::TcpStream::connect((name.as_str(), port)).unwrap();
                        (Box::new(s.try_clone().unwrap()), Box::new(s))
                    }
                    Host::Unix(folder) => {
                        let s = std::os::unix::net::UnixStream::connect(folder.join(format!(".s.PGSQL.{port}"))).unwrap();
                        (Box::new(s.try_clone().unwrap()), Box::new(s))
                    }
                }
            }
            let listener = std::net::TcpListener::bind(self.at).unwrap();
            listener.set_nonblocking(true).unwrap();
            *self.open.lock().unwrap() = Some(Vec::new());
            let (open, config) = (self.open.clone(), self.config.clone());
            std::thread::spawn(move || {
                // Until it is shut.
                while open.lock().unwrap().is_some() {
                    let Ok((guest, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    };
                    guest.set_nonblocking(false).unwrap();
                    let (mut from, mut to) = server(&config);
                    let (mut asks, mut hears) = (guest.try_clone().unwrap(), guest.try_clone().unwrap());
                    std::thread::spawn(move || std::io::copy(&mut asks, &mut to));
                    std::thread::spawn(move || std::io::copy(&mut from, &mut hears));
                    if let Some(all) = open.lock().unwrap().as_mut() {
                        all.push(guest);
                    }
                }
            });
        }

        fn shut(&self) {
            for guest in self.open.lock().unwrap().take().unwrap_or_default() {
                let _ = guest.shutdown(std::net::Shutdown::Both);
            }
            // The listener is let go of a moment later.
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// PostgreSQL is restarted: what is asked for meanwhile waits for it.
    /// Stays it away, statements fail at once, and work again when it is
    /// back. Runs with `ONDURA_TEST_PG`.
    #[test]
    fn a_restart_of_postgres_is_waited_for() {
        use super::Db;
        use std::time::{Duration, Instant};
        let Ok(url) = std::env::var("ONDURA_TEST_PG") else {
            eprintln!("skipping: set ONDURA_TEST_PG to a libpq connection string to run");
            return;
        };
        let door = Door::new(&url);
        let db = Db::connect_postgres(&door.url()).unwrap();
        let ask = || db.query_one("SELECT 7::BIGINT", crate::db::params![], |r| r.get::<_, i64>(0));
        assert_eq!(ask().unwrap(), 7);
        std::thread::scope(|s| {
            door.shut();
            s.spawn(|| {
                std::thread::sleep(Duration::from_secs(1));
                door.open();
            });
            let asked = Instant::now();
            assert_eq!(ask().unwrap(), 7);
            assert!(asked.elapsed() > Duration::from_millis(600), "it wasn't away");
        });
        door.shut();
        let asked = Instant::now();
        let e = ask().unwrap_err();
        assert!(super::failed(&e), "{e:#}");
        assert!(asked.elapsed() > Duration::from_secs(2), "it didn't wait: {e:#}");
        // The next ones don't wait as long again.
        let asked = Instant::now();
        assert!((0..50).all(|_| ask().is_err()));
        assert!(asked.elapsed() < Duration::from_secs(1));
        door.open();
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(ask().unwrap(), 7);
    }
}
