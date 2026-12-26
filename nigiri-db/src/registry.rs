use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::error::DbError;
use crate::sqlite::SqliteBackend;
use crate::value::{QueryResult, Value, WriteResult};

pub const DEFAULT_BACKEND: &str = "sqlite";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenOptions {
    pub target: PathBuf,
    pub create: bool,
    pub read_only: bool,
}

pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    fn open(&self, options: &OpenOptions) -> Result<Box<dyn Connection>, DbError>;
}

pub trait Interrupt: Send + Sync {
    fn interrupt(&self);
    fn reset(&self) {}
}

pub trait Connection: Send {
    fn select(&mut self, sql: &str, params: &[Value]) -> Result<QueryResult, DbError>;
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<WriteResult, DbError>;
    fn close(&mut self) -> Result<(), DbError>;
    fn interruptor(&self) -> Option<Arc<dyn Interrupt>> {
        None
    }
}

#[derive(Clone)]
pub struct Registry {
    backends: BTreeMap<String, Arc<dyn Backend>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::with_sqlite()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            backends: BTreeMap::new(),
        }
    }

    pub fn with_sqlite() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(SqliteBackend));
        registry
    }

    pub fn register(&mut self, backend: Arc<dyn Backend>) {
        self.backends.insert(backend.name().to_owned(), backend);
    }

    pub fn backend(&self, name: &str) -> Option<Arc<dyn Backend>> {
        self.backends.get(name).cloned()
    }

    pub fn names(&self) -> Vec<&str> {
        self.backends.keys().map(String::as_str).collect()
    }

    pub fn open(
        &self,
        backend: Option<&str>,
        options: &OpenOptions,
    ) -> Result<Box<dyn Connection>, DbError> {
        let name = backend.unwrap_or(DEFAULT_BACKEND);
        let backend = self.backend(name).ok_or_else(|| DbError::UnknownBackend {
            name: name.to_owned(),
            available: self.backends.keys().cloned().collect(),
        })?;
        backend.open(options)
    }

    pub fn create(
        &self,
        backend: Option<&str>,
        options: &OpenOptions,
    ) -> Result<Box<dyn Connection>, DbError> {
        let mut options = options.clone();
        options.create = true;
        self.open(backend, &options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_has_sqlite() {
        let registry = Registry::default();
        assert_eq!(registry.names(), [DEFAULT_BACKEND]);
    }

    #[test]
    fn unknown_backend_lists_available_names() {
        let registry = Registry::with_sqlite();
        let error = registry
            .open(
                Some("missing"),
                &OpenOptions {
                    target: PathBuf::from(":memory:"),
                    create: false,
                    read_only: false,
                },
            )
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(message.contains("missing"));
        assert!(message.contains("sqlite"));
    }
}
