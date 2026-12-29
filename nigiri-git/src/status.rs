use std::collections::BTreeMap;

use gix::bstr::{BString, ByteSlice};

use crate::{Error, Repo, map_gix};

pub const UNSUPPORTED_FILTER_DRIVERS: &str = "external filter drivers are not supported";

/// How untracked files are reported (`git status --untracked-files`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum UntrackedMode {
    #[default]
    Normal,
    No,
    All,
}

/// Options for status and cleanliness checks.
#[derive(Clone, Debug, Default)]
pub struct StatusOptions {
    pub untracked: UntrackedMode,
    pub ignored: bool,
    pub paths: Vec<String>,
}

/// One status entry with porcelain letter codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: String,
    pub index: Option<char>,
    pub worktree: Option<char>,
}

/// Structured status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub clean: bool,
    pub entries: Vec<StatusEntry>,
}

impl Repo {
    pub fn status(&self, opts: &StatusOptions) -> Result<Status, Error> {
        let repo = self.open_repo()?;
        status_in_repo(&repo, opts)
    }

    pub fn is_clean(&self, opts: &StatusOptions) -> Result<bool, Error> {
        Ok(self.status(opts)?.clean)
    }
}

/// Refuse to perform worktree comparisons when an external filter driver would be invoked.
///
/// Attribute sources mirror gix's attribute stack: global files (Git installation, system,
/// `core.attributesFile` or the XDG user file), `<common-dir>/info/attributes`, the worktree's
/// own `info/attributes`, and in-tree `.gitattributes` files.
fn guard_external_filters(repo: &gix::Repository) -> Result<(), crate::Error> {
    let snapshot = repo.config_snapshot();
    let mut drivers = Vec::new();
    if let Some(sections) = snapshot.plumbing().sections_by_name("filter") {
        for section in sections {
            let Some(name) = section.header().subsection_name() else {
                continue;
            };
            let has_command = ["clean", "smudge", "process"]
                .iter()
                .any(|key| section.value(key).is_some_and(|v| !v.is_empty()));
            if has_command {
                drivers.push(name.to_string());
            }
        }
    }
    if drivers.is_empty() {
        return Ok(());
    }
    let global_paths = repo
        .attribute_global_paths()
        .map_err(|err| map_gix("attribute global paths", err))?;
    let info_attributes = [
        repo.git_dir().join("info/attributes"),
        repo.common_dir().join("info/attributes"),
    ];
    if global_paths
        .iter()
        .chain(info_attributes.iter())
        .any(|path| attribute_file_references_driver(path, &drivers))
    {
        return Err(Error::Unsupported {
            message: UNSUPPORTED_FILTER_DRIVERS.to_owned(),
        });
    }
    if let Some(workdir) = repo.workdir()
        && find_attr_reference(workdir, &drivers)?
    {
        return Err(Error::Unsupported {
            message: UNSUPPORTED_FILTER_DRIVERS.to_owned(),
        });
    }
    Ok(())
}

fn attribute_file_references_driver(path: &std::path::Path, drivers: &[String]) -> bool {
    let Ok(text) = std::fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&text);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        for token in line.split_whitespace().skip(1) {
            if let Some(value) = token.strip_prefix("filter=")
                && drivers.iter().any(|d| d == value)
            {
                return true;
            }
        }
    }
    false
}

fn find_attr_reference(dir: &std::path::Path, drivers: &[String]) -> Result<bool, crate::Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(crate::Error::Io {
                context: "gitattributes scan".to_owned(),
                message: err.to_string(),
            });
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if find_attr_reference(&path, drivers)? {
                return Ok(true);
            }
        } else if name == ".gitattributes" && attribute_file_references_driver(&path, drivers) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn status_in_repo(
    repo: &gix::Repository,
    opts: &StatusOptions,
) -> Result<Status, Error> {
    if repo.is_bare() {
        return Err(Error::BareRepository);
    }
    guard_external_filters(repo)?;
    let untracked = match opts.untracked {
        UntrackedMode::Normal => gix::status::UntrackedFiles::Collapsed,
        UntrackedMode::No => gix::status::UntrackedFiles::None,
        UntrackedMode::All => gix::status::UntrackedFiles::Files,
    };
    let ignored = opts.ignored;
    let platform = repo
        .status(gix::progress::Discard)
        .map_err(|err| map_gix("status", err))?
        .untracked_files(untracked)
        .dirwalk_options(move |o| {
            if ignored {
                o.emit_ignored(Some(gix::dir::walk::EmissionMode::Matching))
            } else {
                o.emit_ignored(None)
            }
        });
    let patterns: Vec<BString> = opts
        .paths
        .iter()
        .map(|p| BString::from(p.as_str()))
        .collect();
    let iter = platform
        .into_iter(patterns)
        .map_err(|err| map_gix("status", err))?;

    let mut entries: BTreeMap<String, StatusEntry> = BTreeMap::new();
    for item in iter {
        let item = item.map_err(|err| map_gix("status", err))?;
        match item {
            gix::status::Item::TreeIndex(change) => {
                use gix::diff::index::ChangeRef;
                let (path, code) = match change {
                    ChangeRef::Addition { location, .. } => (location.to_string(), 'A'),
                    ChangeRef::Deletion { location, .. } => (location.to_string(), 'D'),
                    ChangeRef::Modification { location, .. } => (location.to_string(), 'M'),
                    ChangeRef::Rewrite { location, copy, .. } => {
                        (location.to_string(), if copy { 'C' } else { 'R' })
                    }
                };
                let entry = entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                    path,
                    index: None,
                    worktree: None,
                });
                entry.index = Some(code);
            }
            gix::status::Item::IndexWorktree(item) => {
                use gix::status::index_worktree::Item;
                use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
                match item {
                    Item::Modification {
                        rela_path, status, ..
                    } => {
                        let code = match status {
                            EntryStatus::Conflict { .. } => Some('U'),
                            EntryStatus::Change(Change::Removed) => Some('D'),
                            EntryStatus::Change(Change::Type { .. }) => Some('T'),
                            EntryStatus::Change(Change::Modification { .. })
                            | EntryStatus::Change(Change::SubmoduleModification(_)) => Some('M'),
                            EntryStatus::NeedsUpdate(_) | EntryStatus::IntentToAdd => None,
                        };
                        if let Some(code) = code {
                            let path = rela_path.to_str_lossy().into_owned();
                            let entry =
                                entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                                    path,
                                    index: None,
                                    worktree: None,
                                });
                            entry.worktree = Some(code);
                            if matches!(status, EntryStatus::Conflict { .. }) {
                                entry.index = Some('U');
                            }
                        }
                    }
                    Item::DirectoryContents { entry, .. } => {
                        let code = match entry.status {
                            gix::dir::entry::Status::Untracked => Some('?'),
                            gix::dir::entry::Status::Ignored(_) if opts.ignored => Some('!'),
                            _ => None,
                        };
                        if let Some(code) = code {
                            let mut path = entry.rela_path.to_str_lossy().into_owned();
                            if matches!(entry.status, gix::dir::entry::Status::Untracked)
                                && entry.disk_kind.is_some_and(|k| k.is_dir())
                                && !path.ends_with('/')
                            {
                                path.push('/');
                            }
                            let e = entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                                path,
                                index: None,
                                worktree: None,
                            });
                            e.worktree = Some(code);
                        }
                    }
                    Item::Rewrite {
                        dirwalk_entry,
                        copy,
                        ..
                    } => {
                        let path = dirwalk_entry.rela_path.to_str_lossy().into_owned();
                        let e = entries.entry(path.clone()).or_insert_with(|| StatusEntry {
                            path,
                            index: None,
                            worktree: None,
                        });
                        e.worktree = Some(if copy { 'C' } else { 'R' });
                    }
                }
            }
        }
    }
    let entries: Vec<StatusEntry> = entries.into_values().collect();
    let clean = entries
        .iter()
        .all(|e| e.worktree == Some('!') && e.index.is_none());
    Ok(Status { clean, entries })
}

/// Untracked paths (files or collapsed directories) currently present in the worktree.
pub(crate) fn untracked_paths(repo: &gix::Repository) -> Result<Vec<String>, Error> {
    let opts = StatusOptions {
        untracked: UntrackedMode::All,
        ignored: false,
        paths: Vec::new(),
    };
    let status = status_in_repo(repo, &opts)?;
    Ok(status
        .entries
        .into_iter()
        .filter(|e| e.worktree == Some('?') && e.index.is_none())
        .map(|e| e.path.trim_end_matches('/').to_owned())
        .collect())
}

/// Whether any tracked path has staged or worktree changes.
pub(crate) fn tracked_dirty(repo: &gix::Repository) -> Result<bool, Error> {
    let opts = StatusOptions {
        untracked: UntrackedMode::No,
        ignored: false,
        paths: Vec::new(),
    };
    Ok(!status_in_repo(repo, &opts)?.clean)
}
