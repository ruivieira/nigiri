use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::repo::{
    absolute_path, check_revision_arg, resolve_commit, short_branch_name, validate_branch_name,
};
use crate::state::{index_from_commit, mutation_lock, run_checkout, write_index};
use crate::{Error, Repo, canonical_or_abs, map_gix, oid_hex};
use gix::index as gix_index;

/// One worktree entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub head: Option<gix::ObjectId>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub locked_reason: Option<String>,
    pub prunable: Option<String>,
    pub main: bool,
}

/// Options for adding a worktree.
#[derive(Clone, Debug, Default)]
pub struct WorktreeOptions {
    pub ref_name: Option<String>,
    pub branch: Option<String>,
    pub detach: bool,
    pub force: bool,
}

/// Options for removing a worktree.
#[derive(Clone, Debug, Default)]
pub struct RemoveWorktreeOptions {
    pub force: bool,
}

fn entry_from_repo(
    repo: &gix::Repository,
    path: PathBuf,
    locked: bool,
    locked_reason: Option<String>,
    prunable: Option<String>,
    main: bool,
) -> WorktreeEntry {
    let head = repo.head().ok();
    let head_id = head.as_ref().and_then(|h| h.id()).map(|id| id.detach());
    let detached = head.as_ref().is_some_and(|h| h.is_detached());
    let branch = head.as_ref().and_then(|h| {
        h.referent_name()
            .map(|name| short_branch_name(name.as_bstr()))
    });
    WorktreeEntry {
        path: canonical_or_abs(&path),
        head: head_id,
        branch,
        detached,
        bare: repo.is_bare(),
        locked,
        locked_reason,
        prunable,
        main,
    }
}

impl Repo {
    /// All worktrees, main first.
    pub fn worktrees(&self) -> Result<Vec<WorktreeEntry>, Error> {
        let repo = self.open_repo()?;
        let main_repo = repo.main_repo().map_err(|err| map_gix("worktrees", err))?;
        let main_path = main_repo
            .workdir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| main_repo.git_dir().to_path_buf());
        let main_entry = entry_from_repo(&main_repo, main_path, false, None, None, true);
        let mut entries = vec![main_entry];
        for proxy in repo.worktrees().map_err(|err| map_gix("worktrees", err))? {
            let base = proxy
                .base()
                .unwrap_or_else(|_| proxy.git_dir().to_path_buf());
            let locked = proxy.is_locked();
            let locked_reason = proxy.lock_reason().map(|b| b.to_string());
            let prunable = proxy
                .is_prunable()
                .then(|| "gitdir file points to non-existent location".to_owned());
            match proxy.into_repo_with_possibly_inaccessible_worktree() {
                Ok(wt_repo) => entries.push(entry_from_repo(
                    &wt_repo,
                    base,
                    locked,
                    locked_reason,
                    prunable,
                    false,
                )),
                Err(_) => entries.push(WorktreeEntry {
                    path: canonical_or_abs(&base),
                    head: None,
                    branch: None,
                    detached: false,
                    bare: false,
                    locked,
                    locked_reason,
                    prunable,
                    main: false,
                }),
            }
        }
        Ok(entries)
    }

    /// Add a linked worktree.
    pub fn add_worktree(
        &self,
        path: impl AsRef<Path>,
        opts: &WorktreeOptions,
    ) -> Result<WorktreeEntry, Error> {
        if opts.branch.is_some() && opts.detach {
            return Err(Error::InvalidArgument {
                what: "worktree options",
                value: "branch and detach are mutually exclusive".to_owned(),
            });
        }
        if let Some(branch) = &opts.branch {
            validate_branch_name(branch)?;
        }
        if let Some(refspec) = &opts.ref_name {
            check_revision_arg(refspec, "ref")?;
        }
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let dest = absolute_path(path.as_ref());
        match dest.parent() {
            Some(parent) if parent.is_dir() => {}
            _ => {
                return Err(Error::InvalidArgument {
                    what: "worktree path",
                    value: format!("parent directory does not exist for {}", dest.display()),
                });
            }
        }

        // Decide what HEAD the new worktree gets, and which commit to check out.
        let mut created_branch: Option<String> = None;
        let (head, checkout_commit) = if let Some(branch) = &opts.branch {
            let full = format!("refs/heads/{branch}");
            if repo
                .try_find_reference(full.as_str())
                .map_err(|err| map_gix("worktree add", err))?
                .is_some()
            {
                return Err(Error::Git {
                    context: "worktree add".to_owned(),
                    message: format!("branch {branch} already exists"),
                });
            }
            let start = opts.ref_name.as_deref().unwrap_or("HEAD");
            let commit = resolve_commit(&repo, start, "worktree add")?;
            create_branch_ref(&repo, branch, commit)?;
            created_branch = Some(branch.clone());
            (
                gix::worktree::add::Head::Attached(
                    gix::refs::FullName::try_from(full.as_str()).map_err(|_| {
                        Error::InvalidArgument {
                            what: "branch name",
                            value: branch.clone(),
                        }
                    })?,
                ),
                commit,
            )
        } else if opts.detach {
            let start = opts.ref_name.as_deref().unwrap_or("HEAD");
            let commit = resolve_commit(&repo, start, "worktree add")?;
            (gix::worktree::add::Head::Detached(commit), commit)
        } else if let Some(refspec) = &opts.ref_name {
            let branch_name = refspec
                .strip_prefix("refs/heads/")
                .unwrap_or(refspec.as_str());
            let full = format!("refs/heads/{branch_name}");
            let is_branch = !refspec.starts_with("refs/") || refspec.starts_with("refs/heads/");
            if is_branch
                && validate_branch_name(branch_name).is_ok()
                && repo
                    .try_find_reference(full.as_str())
                    .map_err(|err| map_gix("worktree add", err))?
                    .is_some()
            {
                let commit = resolve_commit(&repo, &full, "worktree add")?;
                (
                    gix::worktree::add::Head::Attached(
                        gix::refs::FullName::try_from(full.as_str())
                            .unwrap_or_else(|_| unreachable!("validated branch name")),
                    ),
                    commit,
                )
            } else {
                let commit = resolve_commit(&repo, refspec, "worktree add")?;
                (gix::worktree::add::Head::Detached(commit), commit)
            }
        } else {
            // `git worktree add <path>` creates a new branch named after the directory basename.
            let name = dest
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::InvalidArgument {
                    what: "worktree path",
                    value: dest.display().to_string(),
                })?
                .to_owned();
            validate_branch_name(&name)?;
            let full = format!("refs/heads/{name}");
            if repo
                .try_find_reference(full.as_str())
                .map_err(|err| map_gix("worktree add", err))?
                .is_some()
            {
                return Err(Error::Git {
                    context: "worktree add".to_owned(),
                    message: format!("branch {name} already exists"),
                });
            }
            let commit = resolve_commit(&repo, "HEAD", "worktree add")?;
            create_branch_ref(&repo, &name, commit)?;
            created_branch = Some(name.clone());
            (
                gix::worktree::add::Head::Attached(
                    gix::refs::FullName::try_from(full.as_str()).map_err(|_| {
                        Error::InvalidArgument {
                            what: "branch name",
                            value: name,
                        }
                    })?,
                ),
                commit,
            )
        };

        let interrupt = AtomicBool::new(false);
        // Register without checking out, then check out through the shared path that never
        // runs external filter drivers; gix's add_worktree would honor any configured one.
        let new_repo = (|| -> Result<gix::Repository, gix::Error> {
            let prepared = repo.prepare_add_worktree(&dest, head, &interrupt)?;
            prepared.persist()
        })();
        let new_repo = match new_repo {
            Ok(new_repo) => new_repo,
            Err(err) => {
                if let Some(branch) = &created_branch {
                    let _ = delete_branch_ref(&repo, branch);
                }
                return Err(Error::Worktree {
                    message: crate::redact_urls(&err.to_string()),
                });
            }
        };
        let checkout = (|| -> Result<(), Error> {
            let index = index_from_commit(&new_repo, checkout_commit)?;
            let mut state = index.into_parts().0;
            run_checkout(&new_repo, &mut state, true, &AtomicBool::new(false))?;
            write_index(
                &new_repo,
                gix_index::File::from_state(state, new_repo.index_path()),
            )
        })();
        if let Err(err) = checkout {
            let _ = repo.remove_worktree(
                &dest,
                gix::worktree::remove::Force::DiscardChanges,
                gix::progress::Discard,
            );
            if let Some(branch) = &created_branch {
                let _ = delete_branch_ref(&repo, branch);
            }
            return Err(err);
        }
        let mut entry = entry_from_repo(&new_repo, dest.clone(), false, None, None, false);
        entry.path = canonical_or_abs(&dest);
        if entry.head.is_none() {
            entry.head = new_repo.head_id().ok().map(|id| id.detach());
        }
        Ok(entry)
    }

    /// Remove a linked worktree. The main worktree is always refused.
    pub fn remove_worktree(
        &self,
        path: impl AsRef<Path>,
        opts: &RemoveWorktreeOptions,
    ) -> Result<(), Error> {
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let requested = absolute_path(path.as_ref());
        let main_repo = repo.main_repo().map_err(|err| map_gix("worktrees", err))?;
        let main_path = main_repo
            .workdir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| main_repo.git_dir().to_path_buf());
        if canonical_or_abs(&main_path) == canonical_or_abs(&requested) {
            return Err(Error::Worktree {
                message: format!(
                    "{} is the main worktree; refusing to remove it",
                    requested.display()
                ),
            });
        }
        let target = repo
            .prepare_remove_worktree(&requested)
            .map_err(map_worktree_remove_error)?;
        let force = if opts.force {
            gix::worktree::remove::Force::DiscardChanges
        } else {
            gix::worktree::remove::Force::Never
        };
        target
            .remove(force, gix::progress::Discard)
            .map_err(map_worktree_remove_error)
    }
}

fn map_worktree_remove_error(err: gix::Error) -> Error {
    Error::Worktree {
        message: crate::redact_urls(&err.to_string()),
    }
}

fn create_branch_ref(
    repo: &gix::Repository,
    name: &str,
    commit: gix::ObjectId,
) -> Result<(), Error> {
    let full = format!("refs/heads/{name}");
    let name =
        gix::refs::FullName::try_from(full.as_str()).map_err(|_| Error::InvalidArgument {
            what: "branch name",
            value: name.to_owned(),
        })?;
    repo.edit_references([gix::refs::transaction::RefEdit::update(
        name,
        commit,
        gix::refs::transaction::PreviousValue::MustNotExist,
        format!("branch: Created from {} ", oid_hex(&commit)),
    )])
    .map_err(|err| map_gix("branch create", err))?;
    Ok(())
}

pub(crate) fn delete_branch_ref(repo: &gix::Repository, name: &str) -> Result<(), Error> {
    let full = format!("refs/heads/{name}");
    let full =
        gix::refs::FullName::try_from(full.as_str()).map_err(|_| Error::InvalidArgument {
            what: "branch name",
            value: name.to_owned(),
        })?;
    let expected = gix::refs::transaction::PreviousValue::MustExist;
    repo.edit_references([gix::refs::transaction::RefEdit::delete(full, expected)])
        .map_err(|err| map_gix("branch delete", err))?;
    Ok(())
}

/// Format a worktree entry's head for callers that want hex.
pub fn worktree_head_hex(entry: &WorktreeEntry) -> Option<String> {
    entry.head.as_ref().map(oid_hex)
}
