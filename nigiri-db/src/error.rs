use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("unknown database backend '{name}' (available: {})", .available.join(", "))]
    UnknownBackend {
        name: String,
        available: Vec<String>,
    },
    #[error("database already exists: {path}")]
    AlreadyExists { path: String },
    #[error("database does not exist: {path}")]
    Missing { path: String },
    #[error("cannot create a read-only database: {path}")]
    ReadOnlyCreate { path: String },
    #[error("a single SQL statement is required")]
    MultipleStatements,
    #[error("select only accepts read-only statements")]
    NotReadOnly,
    #[error("statement not allowed")]
    NotAllowed,
    #[error("database handle is closed")]
    Closed,
    #[error("database operation cancelled")]
    Cancelled,
    #[error("database worker failed: {0}")]
    Worker(String),
    #[error("invalid database options: {0}")]
    InvalidOptions(String),
    #[error("cannot open database: {0}")]
    Open(String),
    #[error("cannot create database: {0}")]
    Create(String),
}
