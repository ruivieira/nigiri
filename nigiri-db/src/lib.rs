//! Database primitives for plugins: a small backend registry, a worker-owned
//! connection handle, and the bundled SQLite backend.

mod error;
mod handle;
mod registry;
mod sqlite;
mod value;

pub use error::DbError;
pub use handle::DbHandle;
pub use registry::{Backend, Connection, DEFAULT_BACKEND, OpenOptions, Registry};
pub use sqlite::SqliteBackend;
pub use value::{QueryResult, Value, WriteResult};
