// SqliteProvider: the connection, and the thread that has it once the server runs
//
// Reading, and above all committing, waits for the disk, so nothing on the
// server's thread touches the connection after startup. Jobs run one at a
// time in the order they came: a read sees every write asked for before it.

use super::*;
use crate::server::Completion;
use futures::future::LocalBoxFuture;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, Mutex};

pub struct SqlProvider {
    pub(super) conn: Connection,
    pub(super) namespaces: BTreeSet<String>,
    pub(super) tables: BTreeSet<String>,
    pub(super) restored: bool,
    /// the database file
    pub(super) path: PathBuf,
}

type Job = Box<dyn FnOnce(&mut SqlProvider) + Send>;

/// The outcome of a job already asked for. It is done whether or not this is awaited
pub type DbResult<T> = Completion<LocalBoxFuture<'static, Result<T, ServerError>>>;

pub(super) struct DbThread {
    provider: Arc<Mutex<SqlProvider>>,
    jobs: RefCell<Option<mpsc::Sender<Job>>>,
}

fn lock(provider: &Mutex<SqlProvider>) -> std::sync::MutexGuard<'_, SqlProvider> {
    provider.lock().unwrap_or_else(|e| e.into_inner())
}

impl DbThread {
    pub fn new(provider: SqlProvider) -> Self {
        DbThread { provider: Arc::new(Mutex::new(provider)), jobs: RefCell::new(None) }
    }

    pub fn start(&self) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel::<Job>();
        let provider = self.provider.clone();
        std::thread::Builder::new().name("database".into()).spawn(move || {
            for job in rx {
                let mut p = lock(&provider);
                if catch_unwind(AssertUnwindSafe(|| job(&mut p))).is_err() {
                    log::error!("A database request failed");
                    if !p.conn.is_autocommit() {
                        let _ = p.conn.execute_batch("ROLLBACK");
                    }
                }
            }
        })?;
        *self.jobs.borrow_mut() = Some(tx);
        Ok(())
    }

    #[cfg(feature = "plugins")]
    pub fn is_running(&self) -> bool {
        self.jobs.borrow().is_some()
    }

    /// Runs f here and now: for startup, before the thread runs. Later it
    /// waits for the jobs before it, holding up the server
    pub fn call<T>(&self, f: impl FnOnce(&mut SqlProvider) -> T) -> T {
        if let Some(jobs) = self.jobs.borrow().as_ref() {
            let (tx, rx) = mpsc::channel::<()>();
            let _ = jobs.send(Box::new(move |_| drop(tx)));
            let _ = rx.recv();
        }
        f(&mut lock(&self.provider))
    }

    /// Runs f after every job before it
    pub fn run<T: Send + 'static>(&self, f: impl FnOnce(&mut SqlProvider) -> Result<T, ServerError> + Send + 'static) -> DbResult<T> {
        let jobs = self.jobs.borrow().clone();
        let Some(jobs) = jobs else {
            let res = f(&mut lock(&self.provider));
            return Completion(Box::pin(std::future::ready(res)));
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = jobs.send(Box::new(move |p| {
            let _ = tx.send(f(p));
        }));
        Completion(Box::pin(async move { rx.await.unwrap_or_else(|_| Err(ServerError::exc("The database request failed"))) }))
    }
}

impl SqlProvider {
    /// Python's `with conn:` around statements, as Moonraker's provider
    /// writes: one transaction, committed at the end, rolled back on an
    /// error. A transaction a Python component left open is part of it
    pub(super) fn with_commit<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let conn = &self.conn;
        if conn.is_autocommit() {
            conn.execute_batch("BEGIN")?;
        }
        let res = f(conn).and_then(|v| conn.execute_batch("COMMIT").map(|_| v));
        // a COMMIT can fail too (a full disk, another program's lock): its
        // transaction ends here, or the next write would join it
        if res.is_err() && !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        res
    }

    /// Execute a statement returning rows as json objects.  Columns are
    /// converted according to their declared types.
    pub fn query(&self, sql: &str, params: &[rusqlite::types::Value]) -> Result<Vec<Map<String, Value>>, ServerError> {
        let conn = &self.conn;
        let mut stmt = conn.prepare(sql)?;
        let cols: Vec<(String, Option<String>)> =
            stmt.columns().iter().map(|c| (c.name().to_string(), c.decl_type().map(String::from))).collect();
        let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let mut m = Map::new();
            for (i, (name, dt)) in cols.iter().enumerate() {
                m.insert(name.clone(), column_to_json(row.get_ref(i)?, dt.as_deref()));
            }
            out.push(m);
        }
        Ok(out)
    }

    /// Execute a statement, returning (rowcount, lastrowid)
    pub fn execute(&self, sql: &str, params: &[rusqlite::types::Value]) -> Result<(usize, i64), ServerError> {
        let n = self.with_commit(|c| c.execute(sql, rusqlite::params_from_iter(params.iter())))?;
        Ok((n, self.conn.last_insert_rowid()))
    }

    pub fn execute_many(&self, sql: &str, params: &[Vec<rusqlite::types::Value>]) -> Result<usize, ServerError> {
        Ok(self.with_commit(|tx| {
            let mut stmt = tx.prepare(sql)?;
            let mut total = 0;
            for p in params {
                total += stmt.execute(rusqlite::params_from_iter(p.iter()))?;
            }
            Ok(total)
        })?)
    }

    pub fn compact_database(&self) -> Result<Value, ServerError> {
        if self.restored {
            return Err(ServerError::bad("Cannot compact restored database, awaiting restart"));
        }
        let cur_size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        self.conn.execute_batch("VACUUM")?;
        let new_size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok(json!({"previous_size": cur_size, "new_size": new_size}))
    }

    pub fn backup_database(&self, bkp_path: &Path) -> Result<(), ServerError> {
        if self.restored {
            return Err(ServerError::bad("Cannot backup restored database, awaiting restart"));
        }
        if let Some(parent) = bkp_path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            } else if bkp_path.exists() {
                std::fs::remove_file(bkp_path)?;
            }
        }
        let mut dst = Connection::open(bkp_path)?;
        let conn = &self.conn;
        let backup = rusqlite::backup::Backup::new(conn, &mut dst)?;
        backup.run_to_completion(100, std::time::Duration::from_millis(0), None)?;
        Ok(())
    }

    pub fn restore_database(&mut self, restore_path: &Path) -> Result<Value, ServerError> {
        if self.restored {
            return Err(ServerError::bad("Database already restored"));
        }
        if !restore_path.is_file() {
            return Err(ServerError::bad(format!("Restoration File {} does not exist", restore_path.display())));
        }
        let src = Connection::open(restore_path)?;
        let tables: Vec<String> = {
            let mut stmt = src.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        if !tables.iter().any(|t| t == NAMESPACE_TABLE) {
            return Err(ServerError::bad(format!("Invalid database for restoration, missing table '{}'", NAMESPACE_TABLE)));
        }
        let missing: Vec<String> = self.tables.iter().filter(|t| !tables.contains(t)).cloned().collect();
        if !missing.is_empty() {
            log::info!("Database to restore missing tables: {:?}", missing);
        }
        let namespaces: Vec<String> = {
            let mut stmt = src.prepare(&format!("SELECT DISTINCT namespace FROM {}", NAMESPACE_TABLE))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        let missing_ns: Vec<String> = self.namespaces.iter().filter(|n| !namespaces.contains(n)).cloned().collect();
        if !missing_ns.is_empty() {
            log::info!("Database to restore missing namespaces: {:?}", missing_ns);
        }
        {
            let backup = rusqlite::backup::Backup::new(&src, &mut self.conn)?;
            backup.run_to_completion(100, std::time::Duration::from_millis(0), None)?;
        }
        self.restored = true;
        Ok(json!({"restored_tables": tables, "restored_namespaces": namespaces}))
    }
}
