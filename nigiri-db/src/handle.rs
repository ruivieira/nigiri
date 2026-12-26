use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::error::DbError;
use crate::registry::Connection;
use crate::value::{QueryResult, Value, WriteResult};

enum Command {
    Select {
        sql: String,
        params: Vec<Value>,
        reply: SyncSender<Result<QueryResult, DbError>>,
    },
    Execute {
        sql: String,
        params: Vec<Value>,
        reply: SyncSender<Result<WriteResult, DbError>>,
    },
    Close {
        reply: SyncSender<Result<(), DbError>>,
    },
}

struct HandleInner {
    tx: Mutex<Option<SyncSender<Command>>>,
    closed: AtomicBool,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        let sender = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sender);
    }
}

#[derive(Clone)]
pub struct DbHandle {
    inner: Arc<HandleInner>,
}

impl DbHandle {
    pub fn new(connection: Box<dyn Connection>) -> Self {
        let (tx, rx) = sync_channel::<Command>(0);
        let _worker = thread::Builder::new()
            .name("nigiri-db".to_owned())
            .spawn(move || run_worker(connection, rx))
            .expect("spawn database worker");
        Self {
            inner: Arc::new(HandleInner {
                tx: Mutex::new(Some(tx)),
                closed: AtomicBool::new(false),
            }),
        }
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

    pub fn select(&self, sql: &str, params: &[Value]) -> Result<QueryResult, DbError> {
        self.ensure_open()?;
        let (reply, rx) = sync_channel(1);
        self.sender()?
            .send(Command::Select {
                sql: sql.to_owned(),
                params: params.to_vec(),
                reply,
            })
            .map_err(|_| DbError::Worker("worker stopped".to_owned()))?;
        rx.recv()
            .map_err(|_| DbError::Worker("worker stopped".to_owned()))?
    }

    pub fn execute(&self, sql: &str, params: &[Value]) -> Result<WriteResult, DbError> {
        self.ensure_open()?;
        let (reply, rx) = sync_channel(1);
        self.sender()?
            .send(Command::Execute {
                sql: sql.to_owned(),
                params: params.to_vec(),
                reply,
            })
            .map_err(|_| DbError::Worker("worker stopped".to_owned()))?;
        rx.recv()
            .map_err(|_| DbError::Worker("worker stopped".to_owned()))?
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
            return Err(DbError::Worker("worker stopped".to_owned()));
        }
        rx.recv()
            .map_err(|_| DbError::Worker("worker stopped".to_owned()))?
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }
}

fn run_worker(mut connection: Box<dyn Connection>, rx: Receiver<Command>) {
    while let Ok(command) = rx.recv() {
        match command {
            Command::Select { sql, params, reply } => {
                let result = connection.select(&sql, &params);
                let _ = reply.send(result);
            }
            Command::Execute { sql, params, reply } => {
                let result = connection.execute(&sql, &params);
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
