use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::error::DbError;
use crate::registry::{Connection, Interrupt};
use crate::value::{QueryResult, Value, WriteResult};

const WORKER_STOPPED: &str = "worker stopped";

enum Command {
    Select {
        op_id: u64,
        cancelled: Arc<AtomicBool>,
        sql: String,
        params: Vec<Value>,
        reply: SyncSender<Result<QueryResult, DbError>>,
    },
    Execute {
        op_id: u64,
        cancelled: Arc<AtomicBool>,
        sql: String,
        params: Vec<Value>,
        reply: SyncSender<Result<WriteResult, DbError>>,
    },
    Close {
        reply: SyncSender<Result<(), DbError>>,
    },
}

struct CurrentOp {
    id: u64,
}

struct HandleInner {
    tx: Mutex<Option<SyncSender<Command>>>,
    closed: AtomicBool,
    next_op: AtomicU64,
    current: Mutex<Option<CurrentOp>>,
    interrupt: Option<Arc<dyn Interrupt>>,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        let sender = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sender);
    }
}

pub struct OperationGuard {
    inner: Arc<HandleInner>,
    op_id: u64,
    cancelled: Arc<AtomicBool>,
}

impl OperationGuard {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let current = self.inner.current.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(current.as_ref(), Some(current) if current.id == self.op_id)
            && let Some(interrupt) = &self.inner.interrupt
        {
            interrupt.interrupt();
        }
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct DbCall<T> {
    sender: SyncSender<Command>,
    command: Option<Command>,
    reply: Receiver<Result<T, DbError>>,
}

impl<T> DbCall<T> {
    pub fn wait(mut self) -> Result<T, DbError> {
        let command = self
            .command
            .take()
            .ok_or_else(|| DbError::Worker(WORKER_STOPPED.to_owned()))?;
        self.sender
            .send(command)
            .map_err(|_| DbError::Worker(WORKER_STOPPED.to_owned()))?;
        self.reply
            .recv()
            .map_err(|_| DbError::Worker(WORKER_STOPPED.to_owned()))?
    }
}

#[derive(Clone)]
pub struct DbHandle {
    inner: Arc<HandleInner>,
}

impl DbHandle {
    pub fn new(connection: Box<dyn Connection>) -> Result<Self, DbError> {
        let interrupt = connection.interruptor();
        let (tx, rx) = sync_channel::<Command>(0);
        let inner = Arc::new(HandleInner {
            tx: Mutex::new(Some(tx)),
            closed: AtomicBool::new(false),
            next_op: AtomicU64::new(1),
            current: Mutex::new(None),
            interrupt,
        });
        let worker_inner = Arc::clone(&inner);
        thread::Builder::new()
            .name("nigiri-db".to_owned())
            .spawn(move || run_worker(connection, rx, worker_inner))
            .map_err(|error| DbError::Worker(format!("spawn database worker: {error}")))?;
        Ok(Self { inner })
    }

    fn sender(&self) -> Result<SyncSender<Command>, DbError> {
        self.inner
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or(DbError::Closed)
    }

    fn ensure_open(&self) -> Result<(), DbError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(DbError::Closed);
        }
        Ok(())
    }

    fn prepare<T>(
        &self,
        make: impl FnOnce(u64, Arc<AtomicBool>, SyncSender<Result<T, DbError>>) -> Command,
    ) -> Result<(OperationGuard, DbCall<T>), DbError> {
        self.ensure_open()?;
        let sender = self.sender()?;
        let op_id = self.inner.next_op.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply, rx) = sync_channel(1);
        let command = make(op_id, Arc::clone(&cancelled), reply);
        let guard = OperationGuard {
            inner: Arc::clone(&self.inner),
            op_id,
            cancelled,
        };
        Ok((
            guard,
            DbCall {
                sender,
                command: Some(command),
                reply: rx,
            },
        ))
    }

    pub fn prepare_select(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<(OperationGuard, DbCall<QueryResult>), DbError> {
        self.prepare(|op_id, cancelled, reply| Command::Select {
            op_id,
            cancelled,
            sql: sql.to_owned(),
            params: params.to_vec(),
            reply,
        })
    }

    pub fn prepare_execute(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<(OperationGuard, DbCall<WriteResult>), DbError> {
        self.prepare(|op_id, cancelled, reply| Command::Execute {
            op_id,
            cancelled,
            sql: sql.to_owned(),
            params: params.to_vec(),
            reply,
        })
    }

    pub fn select(&self, sql: &str, params: &[Value]) -> Result<QueryResult, DbError> {
        let (guard, call) = self.prepare_select(sql, params)?;
        let result = call.wait();
        drop(guard);
        result
    }

    pub fn execute(&self, sql: &str, params: &[Value]) -> Result<WriteResult, DbError> {
        let (guard, call) = self.prepare_execute(sql, params)?;
        let result = call.wait();
        drop(guard);
        result
    }

    pub fn update(&self, sql: &str, params: &[Value]) -> Result<u64, DbError> {
        Ok(self.execute(sql, params)?.rows_affected)
    }

    pub fn delete(&self, sql: &str, params: &[Value]) -> Result<u64, DbError> {
        Ok(self.execute(sql, params)?.rows_affected)
    }

    pub fn close(&self) -> Result<(), DbError> {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return Err(DbError::Closed);
        }
        let (reply, rx) = sync_channel(1);
        let sender = self
            .inner
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(DbError::Closed)?;
        let sent = sender.send(Command::Close { reply });
        drop(sender);
        if sent.is_err() {
            return Err(DbError::Worker(WORKER_STOPPED.to_owned()));
        }
        rx.recv()
            .map_err(|_| DbError::Worker(WORKER_STOPPED.to_owned()))?
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }
}

fn run_worker(mut connection: Box<dyn Connection>, rx: Receiver<Command>, inner: Arc<HandleInner>) {
    while let Ok(command) = rx.recv() {
        match command {
            Command::Select {
                op_id,
                cancelled,
                sql,
                params,
                reply,
            } => {
                let result = run_operation(&inner, op_id, &cancelled, || {
                    connection.select(&sql, &params)
                });
                let _ = reply.send(result);
            }
            Command::Execute {
                op_id,
                cancelled,
                sql,
                params,
                reply,
            } => {
                let result = run_operation(&inner, op_id, &cancelled, || {
                    connection.execute(&sql, &params)
                });
                let _ = reply.send(result);
            }
            Command::Close { reply } => {
                let result = connection.close();
                let _ = reply.send(result);
                return;
            }
        }
    }
    if let Err(error) = connection.close() {
        tracing::debug!(error = %error, "database connection close failed");
    }
}

fn run_operation<T>(
    inner: &HandleInner,
    op_id: u64,
    cancelled: &AtomicBool,
    work: impl FnOnce() -> Result<T, DbError>,
) -> Result<T, DbError> {
    {
        let mut current = inner.current.lock().unwrap_or_else(|e| e.into_inner());
        if cancelled.load(Ordering::Acquire) {
            return Err(DbError::Cancelled);
        }
        if let Some(interrupt) = &inner.interrupt {
            interrupt.reset();
        }
        *current = Some(CurrentOp { id: op_id });
    }
    let result = work();
    {
        let mut current = inner.current.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(current.as_ref(), Some(current) if current.id == op_id) {
            *current = None;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    use rusqlite::ErrorCode;

    use super::*;
    use crate::registry::{OpenOptions, Registry};

    fn memory() -> DbHandle {
        let registry = Registry::default();
        let options = OpenOptions {
            target: PathBuf::from(":memory:"),
            create: true,
            read_only: false,
        };
        DbHandle::new(registry.create(None, &options).unwrap()).unwrap()
    }

    #[test]
    fn cancel_before_start_skips_query() {
        let handle = memory();
        let (guard, call) = handle.prepare_select("SELECT 1", &[]).unwrap();
        drop(guard);
        let error = call.wait().unwrap_err();
        assert!(matches!(error, DbError::Cancelled), "got {error}");
        let result = handle.select("SELECT 1", &[]).unwrap();
        assert_eq!(result.rows, [vec![Value::Integer(1)]]);
    }

    #[test]
    fn cancel_interrupts_running_query_and_cleanup_succeeds() {
        let handle = memory();
        let sql = "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c) \
                   SELECT x FROM c";
        let (guard, call) = handle.prepare_select(sql, &[]).unwrap();
        let inner = Arc::clone(&guard.inner);
        let op_id = guard.op_id;
        let worker = thread::spawn(move || call.wait());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let running = matches!(
                inner.current.lock().unwrap_or_else(|e| e.into_inner()).as_ref(),
                Some(current) if current.id == op_id
            );
            if running {
                break;
            }
            assert!(Instant::now() < deadline, "operation did not start");
            thread::yield_now();
        }
        drop(guard);
        let error = worker.join().unwrap().unwrap_err();
        assert!(
            matches!(
                &error,
                DbError::Sqlite(error)
                    if error.sqlite_error_code() == Some(ErrorCode::OperationInterrupted)
            ),
            "got {error}"
        );
        let result = handle.select("SELECT 1", &[]).unwrap();
        assert_eq!(result.rows, [vec![Value::Integer(1)]]);
        handle.close().unwrap();
    }
}
