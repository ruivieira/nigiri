use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard};

use gix::bstr::{BStr, ByteSlice};
use gix::index as gix_index;

use crate::config::{read_local_scalar, remove_local_section, set_local_scalar};
use crate::repo::{check_revision_arg, resolve_commit, validate_branch_name};
use crate::status::{StatusOptions, UntrackedMode, status_in_repo, tracked_dirty, untracked_paths};
use crate::{Error, Repo, canonical_or_abs, map_gix, oid_hex};

static MUTATION_LOCKS: Mutex<Option<HashMap<PathBuf, &'static Mutex<()>>>> = Mutex::new(None);

/// Serialize repository mutations across concurrent handles. Each mutation writes
/// the worktree and index before moving HEAD with `PreviousValue::Any`, so without
/// serialization two parallel workers could combine one commit's files with another's
/// HEAD. Keyed on the common dir, so all worktrees of one repository coordinate.
pub(crate) fn mutation_lock(repo: &gix::Repository) -> MutexGuard<'static, ()> {
    let key = canonical_or_abs(repo.common_dir());
    let mut registry = MUTATION_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry.get_or_insert_with(HashMap::new);
    let lock: &'static Mutex<()> = match registry.get(&key) {
        Some(lock) => lock,
        None => {
            let lock: &'static Mutex<()> = &*Box::leak(Box::new(Mutex::new(())));
            registry.insert(key, lock);
            lock
        }
    };
    lock.lock().unwrap_or_else(|p| p.into_inner())
}

/// Options for creating a branch.
#[derive(Clone, Debug, Default)]
pub struct BranchCreateOptions {
    pub track: bool,
}

/// Options for deleting a branch.
#[derive(Clone, Debug, Default)]
pub struct BranchDeleteOptions {
    pub force: bool,
}

/// Options for checkout.
#[derive(Clone, Debug, Default)]
pub struct CheckoutOptions {
    pub detach: bool,
    pub branch: Option<String>,
    pub track: bool,
    pub force: bool,
}

/// Reset mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ResetMode {
    Soft,
    #[default]
    Mixed,
    Hard,
    Keep,
}

impl ResetMode {
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "soft" => Ok(Self::Soft),
            "mixed" => Ok(Self::Mixed),
            "hard" => Ok(Self::Hard),
            "keep" => Ok(Self::Keep),
            other => Err(Error::InvalidArgument {
                what: "reset mode",
                value: other.to_owned(),
            }),
        }
    }
}

/// Options for merge.
#[derive(Clone, Debug, Default)]
pub struct MergeOptions {
    pub ff_only: bool,
    pub no_ff: bool,
    pub message: Option<String>,
}

fn load_index(repo: &gix::Repository) -> Result<gix_index::File, Error> {
    if repo.index_path().exists() {
        repo.open_index().map_err(|err| map_gix("index", err))
    } else {
        Ok(gix_index::File::from_state(
            gix_index::State::new(repo.object_hash()),
            repo.index_path(),
        ))
    }
}

pub(crate) fn index_from_commit(
    repo: &gix::Repository,
    commit_id: gix::ObjectId,
) -> Result<gix_index::File, Error> {
    let commit = repo
        .find_commit(commit_id)
        .map_err(|err| map_gix("tree", err))?;
    let tree = commit
        .tree_id()
        .map_err(|err| map_gix("tree", err))?
        .detach();
    repo.index_from_tree(&tree)
        .map_err(|err| map_gix("index from tree", err))
}

fn index_paths(index: &gix_index::State) -> BTreeSet<String> {
    index
        .entries()
        .iter()
        .map(|entry| entry.path(index).to_string())
        .collect()
}

pub(crate) fn write_index(_repo: &gix::Repository, mut file: gix_index::File) -> Result<(), Error> {
    file.write(Default::default(), gix_fs::SharedPermissions::Umask)
        .map_err(|err| map_gix("index write", err))
}

fn checkout_options(
    repo: &gix::Repository,
    overwrite_existing: bool,
) -> Result<gix::worktree::state::checkout::Options, Error> {
    let mut opts = repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|err| map_gix("checkout options", err))?;
    // Never allow configured external filter drivers to run during checkout.
    let base =
        gix::filter::Pipeline::options(repo).map_err(|err| map_gix("filter options", err))?;
    let filter_options = gix::filter::plumbing::pipeline::Options {
        drivers: Vec::new(),
        ..base
    };
    opts.filters = gix::filter::plumbing::Pipeline::new(
        repo.command_context()
            .map_err(|err| map_gix("filter context", err))?,
        repo.object_hash(),
        filter_options,
    );
    opts.overwrite_existing = overwrite_existing;
    opts.keep_going = false;
    Ok(opts)
}

pub(crate) fn run_checkout(
    repo: &gix::Repository,
    state: &mut gix_index::State,
    overwrite_existing: bool,
    interrupt: &AtomicBool,
) -> Result<(), Error> {
    let workdir = repo.workdir().ok_or(Error::BareRepository)?.to_path_buf();
    let mut opts = checkout_options(repo, overwrite_existing)?;
    let objects = repo.objects.clone().into_arc().map_err(|err| Error::Io {
        context: "objects".to_owned(),
        message: err.to_string(),
    })?;
    let outcome = gix::worktree::state::checkout(
        state,
        &workdir,
        objects,
        &gix::progress::Discard,
        &gix::progress::Discard,
        interrupt,
        opts.clone(),
    )
    .map_err(|err| map_gix("checkout", err))?;
    let _ = &mut opts;
    if !outcome.collisions.is_empty() || !outcome.errors.is_empty() {
        return Err(Error::Worktree {
            message: format!(
                "checkout had {} collisions and {} errors",
                outcome.collisions.len(),
                outcome.errors.len()
            ),
        });
    }
    Ok(())
}

fn check_untracked_collisions(
    repo: &gix::Repository,
    target_paths: &BTreeSet<String>,
) -> Result<(), Error> {
    let untracked = untracked_paths(repo)?;
    for u in &untracked {
        for t in target_paths {
            let t_is_under_u = t
                .strip_prefix(u.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
            let u_is_under_t = u
                .strip_prefix(t.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
            if u == t || t_is_under_u || u_is_under_t {
                return Err(Error::Worktree {
                    message: format!("checkout would overwrite untracked file {u}"),
                });
            }
        }
    }
    Ok(())
}

fn remove_file_and_empty_parents(workdir: &Path, rela: &str) -> Result<(), Error> {
    let path = workdir.join(rela);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.is_dir() {
                // A directory replaced a tracked file, so its contents are untracked:
                // remove it only when empty, like git's "unable to unlink: Is a directory".
                if let Err(err) = std::fs::remove_dir(&path)
                    && !matches!(
                        err.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                    )
                {
                    return Err(Error::Io {
                        context: "remove tracked directory".to_owned(),
                        message: err.to_string(),
                    });
                }
            } else {
                std::fs::remove_file(&path).map_err(|err| Error::Io {
                    context: "remove tracked file".to_owned(),
                    message: err.to_string(),
                })?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::Io {
                context: "remove tracked file".to_owned(),
                message: err.to_string(),
            });
        }
    }
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir == workdir {
            break;
        }
        match std::fs::read_dir(dir) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    let _ = std::fs::remove_dir(dir);
                } else {
                    break;
                }
            }
            Err(_) => break,
        }
        parent = dir.parent();
    }
    Ok(())
}

/// Build the target tree index, remove tracked files absent from it, check it out and write the index.
fn apply_full_tree(
    repo: &gix::Repository,
    target_commit: gix::ObjectId,
    overwrite_existing: bool,
    interrupt: &AtomicBool,
) -> Result<(), Error> {
    let workdir = repo.workdir().ok_or(Error::BareRepository)?.to_path_buf();
    let old_index = load_index(repo)?;
    let old_paths = index_paths(&old_index);
    let new_index = index_from_commit(repo, target_commit)?;
    let new_paths = index_paths(&new_index);
    check_untracked_collisions(repo, &new_paths)?;

    for path in old_paths.difference(&new_paths) {
        remove_file_and_empty_parents(&workdir, path)?;
    }

    let mut state = new_index.into_parts().0;
    run_checkout(repo, &mut state, overwrite_existing, interrupt)?;
    let file = gix_index::File::from_state(state, repo.index_path());
    write_index(repo, file)?;
    Ok(())
}

fn write_index_from_tree(
    repo: &gix::Repository,
    target_commit: gix::ObjectId,
) -> Result<(), Error> {
    let target_index = index_from_commit(repo, target_commit)?;
    write_index(repo, target_index)
}

fn apply_edits(
    repo: &gix::Repository,
    edits: impl IntoIterator<Item = gix::refs::transaction::RefEdit>,
) -> Result<(), Error> {
    repo.edit_references(edits)
        .map_err(|err| map_gix("ref update", err))?;
    Ok(())
}

fn head_target(repo: &gix::Repository) -> Result<Option<gix::refs::FullName>, Error> {
    let head = repo.head().map_err(|err| map_gix("head", err))?;
    if head.is_detached() {
        return Ok(None);
    }
    Ok(head.referent_name().map(|n| n.to_owned()))
}

fn update_head_move(
    repo: &gix::Repository,
    target: gix::ObjectId,
    message: &str,
) -> Result<(), Error> {
    match head_target(repo)? {
        Some(branch) => apply_edits(
            repo,
            [gix::refs::transaction::RefEdit::update(
                branch,
                target,
                gix::refs::transaction::PreviousValue::Any,
                message,
            )],
        ),
        None => apply_edits(
            repo,
            [gix::refs::transaction::RefEdit::update(
                gix::refs::FullName::try_from("HEAD").expect("valid"),
                target,
                gix::refs::transaction::PreviousValue::Any,
                message,
            )],
        ),
    }
}

fn update_head_detach(
    repo: &gix::Repository,
    target: gix::ObjectId,
    message: &str,
) -> Result<(), Error> {
    apply_edits(
        repo,
        [gix::refs::transaction::RefEdit::update(
            gix::refs::FullName::try_from("HEAD").expect("valid"),
            target,
            gix::refs::transaction::PreviousValue::Any,
            message,
        )],
    )
}

fn update_head_attach(repo: &gix::Repository, branch: gix::refs::FullName) -> Result<(), Error> {
    apply_edits(
        repo,
        [gix::refs::transaction::RefEdit::update(
            gix::refs::FullName::try_from("HEAD").expect("valid"),
            gix::refs::Target::Symbolic(branch),
            gix::refs::transaction::PreviousValue::Any,
            "",
        )],
    )
}

fn branch_full_name(name: &str) -> Result<gix::refs::FullName, Error> {
    let full = format!("refs/heads/{name}");
    gix::refs::FullName::try_from(full.as_str()).map_err(|_| Error::InvalidArgument {
        what: "branch name",
        value: name.to_owned(),
    })
}

fn create_branch_at(
    repo: &gix::Repository,
    name: &str,
    commit: gix::ObjectId,
) -> Result<(), Error> {
    let full = branch_full_name(name)?;
    apply_edits(
        repo,
        [gix::refs::transaction::RefEdit::update(
            full,
            commit,
            gix::refs::transaction::PreviousValue::MustNotExist,
            format!("branch: Created from {}", oid_hex(&commit)),
        )],
    )
}

/// Best-effort rollback of a branch created during checkout.
fn remove_created_branch(
    repo: &gix::Repository,
    name: &str,
    commit: gix::ObjectId,
    remove_tracking: bool,
) {
    if let Ok(full) = branch_full_name(name) {
        let _ = apply_edits(
            repo,
            [gix::refs::transaction::RefEdit::delete(
                full,
                gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(commit),
                ),
            )],
        );
    }
    if remove_tracking {
        let _ = remove_local_section(repo, "branch", name);
    }
}

fn upstream_for_start(
    repo: &gix::Repository,
    start: &str,
) -> Result<Option<(String, String)>, Error> {
    if let Some(rest) = start.strip_prefix("refs/remotes/") {
        if let Some((remote, branch)) = rest.split_once('/')
            && !remote.is_empty()
            && !branch.is_empty()
        {
            return Ok(Some((remote.to_owned(), format!("refs/heads/{branch}"))));
        }
        return Ok(None);
    }
    if let Some((remote, branch)) = start.split_once('/') {
        let full = format!("refs/remotes/{start}");
        if !remote.is_empty()
            && !branch.is_empty()
            && repo
                .try_find_reference(full.as_str())
                .ok()
                .flatten()
                .is_some()
        {
            return Ok(Some((remote.to_owned(), format!("refs/heads/{branch}"))));
        }
    }
    // Also handle a short branch that resolves to a remote-tracking ref via rev_parse? Not needed.
    Ok(None)
}

fn write_tracking_config(repo: &gix::Repository, branch: &str, start: &str) -> Result<(), Error> {
    if let Some((remote, merge)) = upstream_for_start(repo, start)? {
        set_local_scalar(repo, &format!("branch.{branch}.remote"), &remote)?;
        set_local_scalar(repo, &format!("branch.{branch}.merge"), &merge)?;
    }
    Ok(())
}

fn branch_upstream_ref(repo: &gix::Repository, name: &str) -> Result<Option<String>, Error> {
    let remote = read_local_scalar(repo, &format!("branch.{name}.remote"))?;
    let merge = read_local_scalar(repo, &format!("branch.{name}.merge"))?;
    match (remote, merge) {
        (Some(remote), Some(merge)) => {
            if remote == "." {
                Ok(Some(merge))
            } else {
                let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
                Ok(Some(format!("refs/remotes/{remote}/{short}")))
            }
        }
        _ => Ok(None),
    }
}

fn branch_checked_out(
    repo: &gix::Repository,
    full: &str,
    skip_self: bool,
) -> Result<bool, Error> {
    let self_git_dir = repo.git_dir();
    let iter = repo
        .worktrees_including_main()
        .map_err(|err| map_gix("worktrees", err))?;
    for wt in iter {
        let wt = wt.map_err(|err| map_gix("worktrees", err))?;
        if skip_self && wt.git_dir() == self_git_dir {
            continue;
        }
        if let Ok(Some(name)) = wt.head_name()
            && name.as_bstr() == full
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn commit_entry_map(
    repo: &gix::Repository,
    commit: Option<gix::ObjectId>,
) -> Result<BTreeMap<String, (gix::ObjectId, gix_index::entry::Mode)>, Error> {
    let Some(commit) = commit else {
        return Ok(BTreeMap::new());
    };
    let index = index_from_commit(repo, commit)?;
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        map.insert(entry.path(&index).to_string(), (entry.id, entry.mode));
    }
    Ok(map)
}

fn keep_reset(
    repo: &gix::Repository,
    old_head: Option<gix::ObjectId>,
    target: gix::ObjectId,
) -> Result<(), Error> {
    let old_map = commit_entry_map(repo, old_head)?;
    let new_map = commit_entry_map(repo, Some(target))?;
    let all_paths: BTreeSet<String> = old_map.keys().chain(new_map.keys()).cloned().collect();
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for path in all_paths {
        if old_map.get(&path) != new_map.get(&path) {
            changed.insert(path);
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    // Refuse local changes on changed paths.
    let status = status_in_repo(
        repo,
        &StatusOptions {
            untracked: UntrackedMode::All,
            ignored: false,
            paths: Vec::new(),
        },
    )?;
    for entry in &status.entries {
        let path = entry.path.trim_end_matches('/');
        let tracked_change =
            entry.index.is_some() || entry.worktree.is_some_and(|c| !matches!(c, '?' | '!'));
        if tracked_change && changed.contains(path) {
            return Err(Error::Worktree {
                message: format!("local changes to {path} would be overwritten by reset --keep"),
            });
        }
    }
    let target_changed: BTreeSet<String> = changed
        .iter()
        .filter(|p| new_map.contains_key(*p))
        .cloned()
        .collect();
    check_untracked_collisions(repo, &target_changed)?;

    let workdir = repo.workdir().ok_or(Error::BareRepository)?.to_path_buf();
    let target_index = index_from_commit(repo, target)?;
    let current_index = load_index(repo)?;

    // Preserve current index entries for unchanged paths (including staged changes).
    let preserved: Vec<(String, gix_index::Entry)> = current_index
        .entries()
        .iter()
        .filter(|e| !changed.contains(e.path(&current_index).to_string().as_str()))
        .map(|e| (e.path(&current_index).to_string(), e.clone()))
        .collect();

    // Temporary index for checkout of changed paths only.
    let mut temp_state = gix_index::State::new(repo.object_hash());
    for entry in target_index.entries() {
        let path = entry.path(&target_index).to_string();
        if changed.contains(&path) {
            temp_state.dangerously_push_entry(
                entry.stat,
                entry.id,
                entry.flags,
                entry.mode,
                BStr::new(&path),
            );
        }
    }
    temp_state.sort_entries();

    // Remove changed paths absent from target.
    for path in old_map.keys() {
        if changed.contains(path) && !new_map.contains_key(path) {
            remove_file_and_empty_parents(&workdir, path)?;
        }
    }
    run_checkout(repo, &mut temp_state, true, &AtomicBool::new(false))?;

    // Build final index: changed entries from target (with fresh stats), preserved entries for unchanged paths.
    let mut final_state = target_index.into_parts().0;
    final_state.remove_entries(|_, path, _| !changed.contains(path.to_string().as_str()));
    for (path, entry) in preserved {
        final_state.dangerously_push_entry(
            entry.stat,
            entry.id,
            entry.flags,
            entry.mode,
            BStr::new(path.as_str()),
        );
    }
    for temp_entry in temp_state.entries() {
        let path = temp_entry.path(&temp_state).to_string();
        if let Some(final_entry) = final_state.entry_mut_by_path_and_stage(
            BStr::new(path.as_str()),
            gix_index::entry::Stage::Unconflicted,
        ) {
            final_entry.stat = temp_entry.stat;
        }
    }
    final_state.sort_entries();
    write_index(
        repo,
        gix_index::File::from_state(final_state, repo.index_path()),
    )?;
    Ok(())
}

/// Complete checkout after a fetch-only clone, with external filters disabled.
pub(crate) fn finish_clone_checkout(
    repo: &gix::Repository,
    interrupt: &AtomicBool,
) -> Result<(), Error> {
    let head = repo
        .head_id()
        .map_err(|err| map_gix("clone head", err))?
        .detach();
    apply_full_tree(repo, head, true, interrupt)
}

impl Repo {
    pub fn checkout(&self, reference: &str, opts: &CheckoutOptions) -> Result<(), Error> {
        if opts.branch.is_some() && opts.detach {
            return Err(Error::InvalidArgument {
                what: "checkout options",
                value: "branch and detach are mutually exclusive".to_owned(),
            });
        }
        check_revision_arg(reference, "checkout ref")?;
        if let Some(branch) = &opts.branch {
            validate_branch_name(branch)?;
        }
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let current_head = repo.head().map_err(|err| map_gix("head", err))?;
        let current_branch_full = if current_head.is_detached() {
            None
        } else {
            current_head.referent_name().map(|n| n.to_owned())
        };

        enum Action {
            Detach(gix::ObjectId),
            AttachExisting(String, gix::ObjectId),
            CreateBranch(String, gix::ObjectId),
        }

        let action = if let Some(branch) = &opts.branch {
            let full = branch_full_name(branch)?;
            if repo
                .try_find_reference(full.as_bstr())
                .map_err(|err| map_gix("checkout", err))?
                .is_some()
            {
                return Err(Error::Git {
                    context: "checkout".to_owned(),
                    message: format!("branch {branch} already exists"),
                });
            }
            let commit = resolve_commit(&repo, reference, "checkout")?;
            Action::CreateBranch(branch.clone(), commit)
        } else if opts.detach {
            Action::Detach(resolve_commit(&repo, reference, "checkout")?)
        } else {
            let candidate_branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            let full = branch_full_name(candidate_branch).ok();
            let existing = full
                .as_ref()
                .and_then(|name| repo.try_find_reference(name.as_bstr()).ok().flatten());
            if let Some(r) = existing {
                let full = branch_full_name(candidate_branch)?;
                if branch_checked_out(&repo, &full.as_bstr().to_str_lossy(), true)? {
                    return Err(Error::Worktree {
                        message: format!(
                            "branch {candidate_branch} is checked out in another worktree"
                        ),
                    });
                }
                let commit = match r.try_id() {
                    Some(id) => id.detach(),
                    None => resolve_commit(
                        &repo,
                        &format!("refs/heads/{candidate_branch}"),
                        "checkout",
                    )?,
                };
                Action::AttachExisting(candidate_branch.to_owned(), commit)
            } else {
                Action::Detach(resolve_commit(&repo, reference, "checkout")?)
            }
        };

        let target_commit = match &action {
            Action::Detach(commit)
            | Action::AttachExisting(_, commit)
            | Action::CreateBranch(_, commit) => *commit,
        };

        // No-op when already on the same branch at the same commit, unless force
        // must restore its tracked files and index.
        if let Action::AttachExisting(name, commit) = &action
            && !opts.force
            && let Some(current) = current_branch_full.as_ref()
            && current.as_bstr() == format!("refs/heads/{name}").as_bytes().as_bstr()
            && current_head.id().map(|id| id.detach()) == Some(*commit)
        {
            return Ok(());
        }

        let target_index = index_from_commit(&repo, target_commit)?;
        let target_paths = index_paths(&target_index);
        check_untracked_collisions(&repo, &target_paths)?;

        if tracked_dirty(&repo)? && !opts.force {
            return Err(Error::Worktree {
                message: "working tree has tracked changes; commit, stash, or use force".to_owned(),
            });
        }

        // Create the branch and its tracking config before replacing the worktree, so a
        // failure cannot leave the target tree behind with the old HEAD or block a
        // retry with a leftover branch.
        if let Action::CreateBranch(name, commit) = &action {
            create_branch_at(&repo, name, *commit)?;
            if opts.track
                && let Err(err) = write_tracking_config(&repo, name, reference)
            {
                remove_created_branch(&repo, name, *commit, true);
                return Err(err);
            }
        }

        let restored_head = current_head.id().map(|id| id.detach());
        let tree = (|| -> Result<(), Error> {
            if tracked_dirty(&repo)? {
                let head_commit = repo
                    .head_id()
                    .map_err(|err| map_gix("head", err))?
                    .detach();
                apply_full_tree(&repo, head_commit, true, &AtomicBool::new(false))?;
            }
            apply_full_tree(&repo, target_commit, true, &AtomicBool::new(false))
        })();
        if let Err(err) = tree {
            if let Action::CreateBranch(name, commit) = &action {
                remove_created_branch(&repo, name, *commit, opts.track);
            }
            return Err(err);
        }

        let head_update = match &action {
            Action::Detach(commit) => {
                update_head_detach(&repo, *commit, "checkout: moving to detached HEAD")
            }
            Action::AttachExisting(name, _) | Action::CreateBranch(name, _) => {
                branch_full_name(name).and_then(|full| update_head_attach(&repo, full))
            }
        };
        if let Err(err) = head_update {
            if let Some(old) = restored_head {
                let _ = apply_full_tree(&repo, old, true, &AtomicBool::new(false));
            }
            if let Action::CreateBranch(name, commit) = &action {
                remove_created_branch(&repo, name, *commit, opts.track);
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn reset(&self, reference: &str, mode: ResetMode) -> Result<(), Error> {
        check_revision_arg(reference, "reset ref")?;
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let target = resolve_commit(&repo, reference, "reset")?;
        let old_head = repo.head_id().ok().map(|id| id.detach());
        let message = format!("reset: moving to {reference}");
        match mode {
            ResetMode::Soft => {}
            ResetMode::Mixed => write_index_from_tree(&repo, target)?,
            ResetMode::Hard => apply_full_tree(&repo, target, true, &AtomicBool::new(false))?,
            ResetMode::Keep => keep_reset(&repo, old_head, target)?,
        }
        update_head_move(&repo, target, &message)?;
        Ok(())
    }

    pub fn merge(&self, reference: &str, opts: &MergeOptions) -> Result<(), Error> {
        if opts.no_ff || opts.message.is_some() {
            return Err(Error::Unsupported {
                message: "merge only supports ff_only=true; no_ff and message are unsupported"
                    .to_owned(),
            });
        }
        if !opts.ff_only {
            return Err(Error::Unsupported {
                message: "merge only supports ff_only=true".to_owned(),
            });
        }
        check_revision_arg(reference, "merge ref")?;
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let target = resolve_commit(&repo, reference, "merge")?;
        let head = repo.head_id().map_err(|err| map_gix("head", err))?.detach();
        if head == target
            || repo
                .is_ancestor(target, head)
                .map_err(|err| map_gix("merge", err))?
        {
            return Ok(());
        }
        if !repo
            .is_ancestor(head, target)
            .map_err(|err| map_gix("merge", err))?
        {
            return Err(Error::Worktree {
                message: "merge is not a fast-forward; full merge with conflicts is not supported"
                    .to_owned(),
            });
        }
        if tracked_dirty(&repo)? {
            return Err(Error::Worktree {
                message: "working tree has tracked changes".to_owned(),
            });
        }
        apply_full_tree(&repo, target, true, &AtomicBool::new(false))?;
        update_head_move(&repo, target, &format!("merge {reference}: Fast-forward"))?;
        Ok(())
    }

    pub fn branch_create(
        &self,
        name: &str,
        start: Option<&str>,
        opts: &BranchCreateOptions,
    ) -> Result<(), Error> {
        validate_branch_name(name)?;
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let full = branch_full_name(name)?;
        if repo
            .try_find_reference(full.as_bstr())
            .map_err(|err| map_gix("branch create", err))?
            .is_some()
        {
            return Err(Error::Git {
                context: "branch create".to_owned(),
                message: format!("branch {name} already exists"),
            });
        }
        let start_spec = start.unwrap_or("HEAD");
        let commit = resolve_commit(&repo, start_spec, "branch create")?;
        create_branch_at(&repo, name, commit)?;
        if opts.track {
            write_tracking_config(&repo, name, start_spec)?;
        }
        Ok(())
    }

    pub fn branch_delete(&self, name: &str, opts: &BranchDeleteOptions) -> Result<(), Error> {
        validate_branch_name(name)?;
        let repo = self.open_repo()?;
        let _guard = mutation_lock(&repo);
        let full = branch_full_name(name)?;
        let reference = repo
            .try_find_reference(full.as_bstr())
            .map_err(|err| map_gix("branch delete", err))?
            .ok_or_else(|| Error::Git {
                context: "branch delete".to_owned(),
                message: format!("branch {name} not found"),
            })?;
        let branch_id = reference.id().detach();
        drop(reference);
        if branch_checked_out(&repo, &full.as_bstr().to_str_lossy(), false)? {
            return Err(Error::Worktree {
                message: format!("branch {name} is checked out in a worktree"),
            });
        }
        if !opts.force {
            let mut merged = false;
            if let Ok(head) = repo.head_id() {
                merged = repo
                    .is_ancestor(branch_id, head.detach())
                    .map_err(|err| map_gix("branch delete", err))?;
            }
            if !merged
                && let Some(upstream) = branch_upstream_ref(&repo, name)?
                && let Ok(up) = resolve_commit(&repo, &upstream, "branch delete")
            {
                merged = repo
                    .is_ancestor(branch_id, up)
                    .map_err(|err| map_gix("branch delete", err))?;
            }
            if !merged {
                return Err(Error::Worktree {
                    message: format!("branch {name} is not fully merged"),
                });
            }
        }
        apply_edits(
            &repo,
            [gix::refs::transaction::RefEdit::delete(
                full,
                gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(branch_id),
                ),
            )],
        )?;
        let _ = remove_local_section(&repo, "branch", name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    use super::finish_clone_checkout;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn finish_clone_checkout_interrupt_writes_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-b", "main"]);
        git(&dir, &["config", "user.name", "Test"]);
        git(&dir, &["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-m", "first"]);
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        std::fs::remove_file(dir.join(".git").join("index")).unwrap();
        let repo = gix::open(&dir).unwrap();
        finish_clone_checkout(&repo, &AtomicBool::new(true)).unwrap();
        assert!(
            !dir.join("a.txt").exists(),
            "an interrupted checkout must not write worktree files"
        );
    }
}
