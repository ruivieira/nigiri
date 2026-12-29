//! Pure-Rust Git operations for `nigiri.git`, built on `gix`.

use std::path::{Path, PathBuf};

pub mod clone;
pub mod config;
mod error;
pub mod network;
pub mod repo;
pub mod state;
pub mod status;
pub mod worktree;

pub use clone::{CloneOptions, clone_repo, clone_repo_with_interrupt};
pub use config::{ConfigScope, RemoteEntry};
pub use error::Error;
pub use gix::ObjectId;
pub use network::{
    AccessPolicy, FetchOptions, FetchResult, LsRemoteOptions, LsRemoteResult, TagsMode, Transport,
    classify_url,
};
pub use repo::{
    AheadBehind, DiscoverOptions, InitOptions, ObjectFormat, OpenOptions, Repo, RevParseOptions,
    discover, init, open,
};
pub use state::{
    BranchCreateOptions, BranchDeleteOptions, CheckoutOptions, MergeOptions, ResetMode,
};
pub use status::{Status, StatusEntry, StatusOptions, UntrackedMode};
pub use worktree::{RemoveWorktreeOptions, WorktreeEntry, WorktreeOptions};

pub(crate) use error::{redact_url, redact_urls};

/// Format an object id as a full hexadecimal string.
pub fn oid_hex(id: &gix::ObjectId) -> String {
    id.to_hex().to_string()
}

/// Parse a full object id against the repository's hash kind.
pub(crate) fn parse_full_oid(repo: &gix::Repository, text: &str) -> Result<gix::ObjectId, Error> {
    let kind = repo.object_hash();
    let expected = match kind {
        gix::hash::Kind::Sha1 => 40,
        gix::hash::Kind::Sha256 => 64,
        _ => {
            return Err(Error::InvalidArgument {
                what: "object id",
                value: text.to_owned(),
            });
        }
    };
    if !text.bytes().all(|b| b.is_ascii_hexdigit()) || text.len() != expected {
        return Err(Error::InvalidArgument {
            what: "object id",
            value: text.to_owned(),
        });
    }
    gix::hash::ObjectId::from_hex(text.as_bytes()).map_err(|_| Error::InvalidArgument {
        what: "object id",
        value: text.to_owned(),
    })
}

/// Parse a full object id or abbreviation against the repository's hash kind.
pub(crate) fn parse_oid_or_abbrev(
    repo: &gix::Repository,
    text: &str,
) -> Result<gix::hash::Prefix, Error> {
    let kind = repo.object_hash();
    let max = match kind {
        gix::hash::Kind::Sha1 => 40,
        gix::hash::Kind::Sha256 => 64,
        _ => {
            return Err(Error::InvalidArgument {
                what: "object id",
                value: text.to_owned(),
            });
        }
    };
    if text.len() < 4 || text.len() > max || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidArgument {
            what: "object id",
            value: text.to_owned(),
        });
    }
    if (text.len() == 40 && max == 64) || (text.len() == 64 && max == 40) {
        return Err(Error::InvalidArgument {
            what: "object id",
            value: text.to_owned(),
        });
    }
    gix::hash::Prefix::from_hex(text).map_err(|_| Error::InvalidArgument {
        what: "object id",
        value: text.to_owned(),
    })
}

pub(crate) fn canonical_or_abs(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    })
}

pub(crate) fn map_gix(context: &str, err: gix::Error) -> Error {
    Error::Git {
        context: context.to_owned(),
        message: redact_urls(&err.to_string()),
    }
}
