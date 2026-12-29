use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::network::{AccessPolicy, classify_parsed, configure_connection, parse_url};
use crate::repo::{absolute_path, check_revision_arg};
use crate::{Error, Repo, map_gix};

/// Options for cloning a repository.
#[derive(Clone, Debug, Default)]
pub struct CloneOptions {
    pub branch: Option<String>,
    pub depth: Option<u32>,
    pub single_branch: bool,
    pub no_tags: bool,
    pub bare: bool,
    pub remote: Option<String>,
    pub timeout_ms: Option<u64>,
}

enum DestinationState {
    Missing,
    EmptyDir(std::fs::Permissions),
}

fn inspect_destination(path: &Path) -> Result<DestinationState, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::InvalidArgument {
            what: "clone destination",
            value: format!("{} is a symlink", path.display()),
        }),
        Ok(meta) if !meta.is_dir() => Err(Error::InvalidArgument {
            what: "clone destination",
            value: format!("{} is not a directory", path.display()),
        }),
        Ok(meta) => {
            let mut entries = std::fs::read_dir(path).map_err(|err| Error::Io {
                context: "clone destination".to_owned(),
                message: err.to_string(),
            })?;
            if entries.next().is_some() {
                return Err(Error::InvalidArgument {
                    what: "clone destination",
                    value: format!("{} is not empty", path.display()),
                });
            }
            Ok(DestinationState::EmptyDir(meta.permissions()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DestinationState::Missing),
        Err(err) => Err(Error::Io {
            context: "clone destination".to_owned(),
            message: err.to_string(),
        }),
    }
}

fn cleanup_destination(path: &Path, state: &DestinationState) {
    match state {
        DestinationState::Missing => {
            if path.exists() {
                let _ = std::fs::remove_dir_all(path);
            }
        }
        DestinationState::EmptyDir(perms) => {
            if !path.exists() {
                let _ = std::fs::create_dir_all(path);
            }
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            let _ = std::fs::set_permissions(path, perms.clone());
        }
    }
}

fn gix_err(err: Error) -> gix::Error {
    gix::Error::from_error(gix::error::Message::new(err.to_string()))
}

/// Clone `url` into `path`, returning a repository handle.
pub fn clone_repo(
    url: &str,
    path: impl AsRef<Path>,
    opts: &CloneOptions,
    policy: Arc<dyn AccessPolicy>,
) -> Result<Repo, Error> {
    crate::network::run_with_timeout(opts.timeout_ms, |flag| {
        clone_repo_with_flag(url, path.as_ref(), opts, policy, flag)
    })
}

/// Clone with a caller-provided cooperative interruption flag.
pub fn clone_repo_with_interrupt(
    url: &str,
    path: impl AsRef<Path>,
    opts: &CloneOptions,
    policy: Arc<dyn AccessPolicy>,
    interrupt: &AtomicBool,
) -> Result<Repo, Error> {
    clone_repo_with_flag(url, path.as_ref(), opts, policy, interrupt)
}

fn clone_repo_with_flag(
    url: &str,
    path: &Path,
    opts: &CloneOptions,
    policy: Arc<dyn AccessPolicy>,
    interrupt: &AtomicBool,
) -> Result<Repo, Error> {
    if let Some(branch) = &opts.branch {
        check_revision_arg(branch, "branch")?;
    }
    if let Some(0) = opts.depth {
        return Err(Error::InvalidArgument {
            what: "clone depth",
            value: "0".to_owned(),
        });
    }
    if opts.single_branch && opts.branch.is_none() {
        return Err(Error::InvalidArgument {
            what: "single_branch",
            value: "single_branch requires a branch".to_owned(),
        });
    }
    if let Some(remote) = &opts.remote {
        crate::config::validate_remote_name(remote)?;
    }
    let parsed = parse_url(url)?;
    classify_parsed(&parsed, policy.as_ref())?;

    let dest = absolute_path(path);
    let state = inspect_destination(&dest)?;
    let remote_name = opts.remote.clone().unwrap_or_else(|| "origin".to_owned());

    let result = (|| -> Result<Repo, Error> {
        let mut prepare = if opts.bare {
            gix::prepare_clone_bare(parsed.clone(), &dest)
        } else {
            gix::prepare_clone(parsed.clone(), &dest)
        }
        .map_err(|err| map_gix("clone", err))?;

        // insteadOf rules in the (global) config can rewrite the URL gix
        // connects to; classify the effective URL, not just the input.
        let repo = gix::open(&dest).map_err(|err| map_gix("clone", err))?;
        let effective = repo
            .remote_at(parsed.clone())
            .map_err(|err| map_gix("clone", err))?
            .url(gix::remote::Direction::Fetch)
            .cloned()
            .ok_or_else(|| Error::InvalidUrl {
                message: "clone remote has no fetch URL".to_owned(),
            })?;
        classify_parsed(&effective, policy.as_ref())?;

        if opts.remote.is_some() {
            prepare = prepare
                .with_remote_name(remote_name.as_str())
                .map_err(|err| map_gix("clone", err))?;
        }
        if let Some(branch) = &opts.branch {
            prepare = prepare
                .with_ref_name(Some(branch.as_str()))
                .map_err(|err| map_gix("clone", err))?;
        }
        if let Some(depth) = opts.depth {
            let nonzero = std::num::NonZeroU32::new(depth).expect("checked nonzero");
            prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(nonzero));
        }

        if opts.no_tags || opts.single_branch {
            let branch = opts.branch.clone();
            let bare = opts.bare;
            let no_tags = opts.no_tags;
            let single_branch = opts.single_branch;
            let remote_name = remote_name.clone();
            prepare = prepare.configure_remote(move |remote| {
                let mut remote = remote;
                if no_tags {
                    remote = remote.with_fetch_tags(gix::remote::fetch::Tags::None);
                }
                if single_branch {
                    let branch = branch.as_ref().expect("validated above");
                    let dest_prefix = if bare {
                        "refs/heads/".to_owned()
                    } else {
                        format!("refs/remotes/{remote_name}/")
                    };
                    let spec = format!("+refs/heads/{branch}:{dest_prefix}{branch}");
                    remote.replace_refspecs(Some(spec.as_str()), gix::remote::Direction::Fetch)?;
                }
                Ok(remote)
            });
        }

        let parsed_cb = parsed.clone();
        let remote_cb = remote_name.clone();
        let policy_cb = Arc::clone(&policy);
        prepare = prepare.configure_connection(move |connection| {
            let repo = connection.remote().repo().clone();
            configure_connection(
                connection,
                &repo,
                &parsed_cb,
                Some(&remote_cb),
                Arc::clone(&policy_cb),
            )
            .map_err(gix_err)?;
            Ok(())
        });

        let (repo, outcome) = prepare
            .fetch_only(gix::progress::Discard, interrupt)
            .map_err(|err| crate::network::map_network_error("clone", err))?;
        crate::network::ensure_sha256_protocol(
            repo.object_hash(),
            outcome.handshake.server_protocol_version,
            "clone",
        )?;
        if interrupt.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Timeout {
                ms: opts.timeout_ms.unwrap_or(0),
            });
        }
        if !opts.bare
            && !repo
                .head()
                .map_err(|err| map_gix("clone head", err))?
                .is_unborn()
        {
            crate::state::finish_clone_checkout(&repo, interrupt)?;
        }
        drop(repo);
        // Decide the timeout here, inside the scope that runs
        // cleanup_destination, so a flag raised during checkout still
        // removes the partially cloned destination.
        if interrupt.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Timeout {
                ms: opts.timeout_ms.unwrap_or(0),
            });
        }
        Ok(Repo::exact(dest.clone()))
    })();

    if result.is_err() {
        cleanup_destination(&dest, &state);
    }
    result
}

/// Destination path helper used by tests.
pub fn clone_destination(path: impl AsRef<Path>) -> PathBuf {
    absolute_path(path.as_ref())
}
