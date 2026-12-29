use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice;

use crate::{Error, canonical_or_abs, map_gix, oid_hex, parse_full_oid, parse_oid_or_abbrev};

/// Options for opening an exact repository path. Reserved: no fields are accepted yet.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {}

/// Options for discovering a repository upwards from a path.
#[derive(Clone, Debug, Default)]
pub struct DiscoverOptions {
    pub ceiling_dirs: Vec<PathBuf>,
    pub cross_fs: bool,
}

/// Object hash algorithm selected at init time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "sha1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            other => Err(Error::InvalidArgument {
                what: "object format",
                value: other.to_owned(),
            }),
        }
    }
}

/// Options for `init`.
#[derive(Clone, Debug, Default)]
pub struct InitOptions {
    pub bare: bool,
    pub initial_branch: Option<String>,
    pub object_format: Option<ObjectFormat>,
}

/// Options for `rev_parse`.
#[derive(Clone, Debug, Default)]
pub struct RevParseOptions {
    pub verify: bool,
    pub peel: Option<PelMode>,
    pub short: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PelMode {
    Commit,
}

/// Ahead/behind commit counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AheadBehind {
    pub ahead: usize,
    pub behind: usize,
}

/// A path-based repository handle. Every method opens a fresh repository handle.
#[derive(Clone, Debug)]
pub struct Repo {
    path: PathBuf,
    discover: Option<DiscoverSpec>,
}

#[derive(Clone, Debug, Default)]
struct DiscoverSpec {
    ceiling_dirs: Vec<PathBuf>,
    cross_fs: bool,
}

impl DiscoverSpec {
    /// Whether `repo` sits at a ceiling directory.
    ///
    /// gix includes the ceiling directory in its search, while Git excludes
    /// it, so the match has to be rejected here.
    fn blocks(&self, repo: &gix::Repository) -> bool {
        let location = canonical_or_abs(repo.workdir().unwrap_or_else(|| repo.path()));
        self.ceiling_dirs.contains(&location)
    }
}

impl Repo {
    pub(crate) fn exact(path: PathBuf) -> Self {
        Self {
            path: canonical_or_abs(&path),
            discover: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn open_repo(&self) -> Result<gix::Repository, Error> {
        let mut repo = match &self.discover {
            None => {
                let path = &self.path;
                if !path.exists() {
                    return Err(Error::NotFound { path: path.clone() });
                }
                gix::open_opts(path.clone(), gix::open::Options::default())
                    .map_err(|err| map_open_error(path, err))?
            }
            Some(spec) => {
                let opts = gix::discover::upwards::Options {
                    ceiling_dirs: spec.ceiling_dirs.clone(),
                    cross_fs: spec.cross_fs,
                    ..Default::default()
                };
                let repo = gix::discover_opts(&self.path, opts, gix::open::Options::default())
                    .map_err(|err| {
                        if err.is_not_found() {
                            Error::NotFound {
                                path: self.path.clone(),
                            }
                        } else if err.is_permission_denied() {
                            Error::PermissionDenied {
                                message: crate::redact_urls(&err.to_string()),
                            }
                        } else {
                            map_gix("discover", err)
                        }
                    })?;
                if spec.blocks(&repo) {
                    return Err(Error::NotFound {
                        path: self.path.clone(),
                    });
                }
                repo
            }
        };
        if repo.committer().is_none() {
            let _ = repo.committer_or_set_fallback("nigiri", "nigiri@localhost");
        }
        Ok(repo)
    }

    /// Work tree root. Fails for bare repositories.
    pub fn root(&self) -> Result<PathBuf, Error> {
        let repo = self.open_repo()?;
        let workdir = repo.workdir().ok_or(Error::BareRepository)?;
        Ok(canonical_or_abs(workdir))
    }

    pub fn git_dir(&self) -> Result<PathBuf, Error> {
        let repo = self.open_repo()?;
        Ok(canonical_or_abs(repo.git_dir()))
    }

    pub fn object_format(&self) -> Result<&'static str, Error> {
        let repo = self.open_repo()?;
        match repo.object_hash() {
            gix::hash::Kind::Sha1 => Ok("sha1"),
            gix::hash::Kind::Sha256 => Ok("sha256"),
            _ => Err(Error::Unsupported {
                message: "unsupported repository object format".to_owned(),
            }),
        }
    }

    /// Full OID of HEAD, or an error when HEAD does not resolve.
    pub fn head(&self) -> Result<gix::ObjectId, Error> {
        let repo = self.open_repo()?;
        let id = repo
            .head_id()
            .map_err(|err| Error::Git {
                context: "head".to_owned(),
                message: crate::redact_urls(&err.to_string()),
            })?
            .detach();
        Ok(id)
    }

    /// Short branch name, `None` for a detached HEAD. Unborn branches are named.
    pub fn current_branch(&self) -> Result<Option<String>, Error> {
        let repo = self.open_repo()?;
        let head = repo.head().map_err(|err| map_gix("head", err))?;
        if head.is_detached() {
            Ok(None)
        } else {
            Ok(head
                .referent_name()
                .map(|name| short_branch_name(name.as_bstr())))
        }
    }

    /// Resolve a revision. Option-like specs are rejected as invalid arguments.
    pub fn rev_parse(&self, spec: &str, opts: &RevParseOptions) -> Result<String, Error> {
        check_revision_arg(spec, "revision")?;
        let repo = self.open_repo()?;
        let kind = repo.object_hash();
        let hex_len = match kind {
            gix::hash::Kind::Sha1 => 40,
            gix::hash::Kind::Sha256 => 64,
            _ => {
                return Err(Error::Unsupported {
                    message: "unsupported repository object format".to_owned(),
                });
            }
        };
        let trimmed = spec.strip_suffix("^{commit}").unwrap_or(spec);
        if trimmed.len() >= 4
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && ((kind == gix::hash::Kind::Sha1 && trimmed.len() == 64)
                || (kind == gix::hash::Kind::Sha256 && trimmed.len() == 40))
        {
            return Err(Error::InvalidArgument {
                what: "revision",
                value: spec.to_owned(),
            });
        }
        if trimmed.len() == hex_len && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            parse_full_oid(&repo, trimmed)?;
        } else if trimmed.len() >= 4
            && trimmed.len() < hex_len
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let _ = parse_oid_or_abbrev(&repo, trimmed)?;
        }
        let id = repo
            .rev_parse_single(spec)
            .map_err(|err| Error::Git {
                context: "rev-parse".to_owned(),
                message: crate::redact_urls(&err.to_string()),
            })?
            .detach();
        let id = if opts.peel.is_some() {
            let object = repo.find_object(id).map_err(|err| map_gix("peel", err))?;
            match object.peel_to_commit() {
                Ok(commit) => commit.id,
                Err(_) => {
                    return Err(Error::Git {
                        context: "rev-parse".to_owned(),
                        message: format!("{spec} does not peel to a commit"),
                    });
                }
            }
        } else {
            id
        };
        if let Some(width) = opts.short {
            let width = width as usize;
            if width < 4 || width > hex_len {
                return Err(Error::InvalidArgument {
                    what: "short oid width",
                    value: width.to_string(),
                });
            }
            Ok(id.to_hex_with_len(width).to_string())
        } else {
            Ok(oid_hex(&id))
        }
    }

    /// Exact full ref to its full OID, following symbolic refs without
    /// peeling annotated tags.
    pub fn ref_oid(&self, reference: &str) -> Result<String, Error> {
        check_ref_arg(reference)?;
        let repo = self.open_repo()?;
        let mut r = repo
            .find_reference(reference)
            .map_err(|err| gix_not_found_or("ref_oid", reference, err))?;
        while let Some(next) = r.follow() {
            r = next.map_err(|err| gix_not_found_or("ref_oid", reference, err))?;
        }
        let id = r
            .try_id()
            .ok_or_else(|| Error::Git {
                context: "ref_oid".to_owned(),
                message: format!("{reference} does not point to an object"),
            })?
            .detach();
        Ok(oid_hex(&id))
    }

    pub fn ref_exists(&self, reference: &str) -> Result<bool, Error> {
        check_ref_arg(reference)?;
        let repo = self.open_repo()?;
        match repo.try_find_reference(reference) {
            Ok(found) => Ok(found.is_some()),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(map_gix("ref_exists", err)),
        }
    }

    pub fn branch_exists(&self, name: &str) -> Result<bool, Error> {
        validate_branch_name(name)?;
        let repo = self.open_repo()?;
        let full = format!("refs/heads/{name}");
        match repo.try_find_reference(full.as_str()) {
            Ok(found) => Ok(found.is_some()),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(map_gix("branch_exists", err)),
        }
    }

    /// Branch names, local or including remote-tracking branches.
    pub fn branches(&self, all: bool) -> Result<Vec<String>, Error> {
        let repo = self.open_repo()?;
        let platform = repo.references().map_err(|err| map_gix("branches", err))?;
        let mut names = Vec::new();
        for reference in platform
            .local_branches()
            .map_err(|err| map_gix("branches", err))?
        {
            let reference = reference.map_err(|err| map_gix("branches", err))?;
            names.push(short_branch_name(reference.name().as_bstr()));
        }
        if all {
            for reference in platform
                .remote_branches()
                .map_err(|err| map_gix("branches", err))?
            {
                let reference = reference.map_err(|err| map_gix("branches", err))?;
                let name = reference.name().as_bstr();
                names.push(
                    name.strip_prefix(b"refs/remotes/")
                        .map(|bytes| bytes.to_str_lossy().into_owned())
                        .unwrap_or_else(|| name.to_str_lossy().into_owned()),
                );
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    pub fn merge_base(&self, first: &str, second: &str) -> Result<String, Error> {
        let repo = self.open_repo()?;
        let a = resolve_commit(&repo, first, "merge-base")?;
        let b = resolve_commit(&repo, second, "merge-base")?;
        let base = repo
            .merge_base(a, b)
            .map_err(|err| map_gix("merge-base", err))?;
        match base {
            Some(id) => Ok(oid_hex(&id.detach())),
            None => Err(Error::Git {
                context: "merge-base".to_owned(),
                message: format!("no merge base between {first} and {second}"),
            }),
        }
    }

    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, Error> {
        let repo = self.open_repo()?;
        let a = resolve_commit(&repo, ancestor, "is-ancestor")?;
        let b = resolve_commit(&repo, descendant, "is-ancestor")?;
        repo.is_ancestor(a, b)
            .map_err(|err| map_gix("is-ancestor", err))
    }

    pub fn ahead_behind(&self, local_ref: &str, remote_ref: &str) -> Result<AheadBehind, Error> {
        let repo = self.open_repo()?;
        let a = resolve_commit(&repo, local_ref, "ahead-behind")?;
        let b = resolve_commit(&repo, remote_ref, "ahead-behind")?;
        let outcome = repo
            .ahead_behind_counts(a, b)
            .map_err(|err| map_gix("ahead-behind", err))?;
        Ok(AheadBehind {
            ahead: outcome.ahead,
            behind: outcome.behind,
        })
    }
}

pub(crate) fn short_branch_name(name: &gix::bstr::BStr) -> String {
    name.strip_prefix(b"refs/heads/")
        .or_else(|| name.strip_prefix(b"refs/remotes/"))
        .map(|bytes| bytes.to_str_lossy().into_owned())
        .unwrap_or_else(|| name.to_str_lossy().into_owned())
}

pub(crate) fn check_revision_arg(value: &str, what: &str) -> Result<(), Error> {
    if value.is_empty() || value.starts_with('-') {
        return Err(Error::InvalidArgument {
            what: if what == "revision" {
                "revision"
            } else {
                "ref"
            },
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn check_ref_arg(value: &str) -> Result<(), Error> {
    if value.is_empty() || value.starts_with('-') {
        return Err(Error::InvalidArgument {
            what: "ref",
            value: value.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn validate_branch_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.starts_with('-') {
        return Err(Error::InvalidArgument {
            what: "branch name",
            value: name.to_owned(),
        });
    }
    let full = format!("refs/heads/{name}");
    gix::validate::reference::branch_name(gix::bstr::BStr::new(&full)).map_err(|_| {
        Error::InvalidArgument {
            what: "branch name",
            value: name.to_owned(),
        }
    })?;
    Ok(())
}

pub(crate) fn resolve_commit(
    repo: &gix::Repository,
    spec: &str,
    context: &str,
) -> Result<gix::ObjectId, Error> {
    check_revision_arg(spec, "revision")?;
    let id = repo
        .rev_parse_single(spec)
        .map_err(|err| map_gix(context, err))?
        .detach();
    let object = repo.find_object(id).map_err(|err| map_gix(context, err))?;
    let commit = object.peel_to_commit().map_err(|_| Error::Git {
        context: context.to_owned(),
        message: format!("{spec} does not resolve to a commit"),
    })?;
    Ok(commit.id)
}

fn gix_not_found_or(context: &str, value: &str, err: gix::Error) -> Error {
    if err.is_not_found() {
        Error::Git {
            context: context.to_owned(),
            message: format!("{value} not found"),
        }
    } else {
        map_gix(context, err)
    }
}

fn map_open_error(path: &Path, err: gix::Error) -> Error {
    if err.is_not_found() {
        Error::NotFound {
            path: path.to_path_buf(),
        }
    } else if err.is_permission_denied() {
        Error::PermissionDenied {
            message: crate::redact_urls(&err.to_string()),
        }
    } else {
        Error::NotRepository {
            path: path.to_path_buf(),
        }
    }
}

pub(crate) fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Open a repository at exactly `path`.
pub fn open(path: impl AsRef<Path>, _opts: &OpenOptions) -> Result<Repo, Error> {
    let path = canonical_or_abs(path.as_ref());
    let repo = Repo {
        path: path.clone(),
        discover: None,
    };
    // Validate by opening once.
    repo.open_repo()?;
    Ok(repo)
}

/// Discover a repository upwards from `path`.
pub fn discover(path: impl AsRef<Path>, opts: &DiscoverOptions) -> Result<Repo, Error> {
    let path = canonical_or_abs(path.as_ref());
    let repo = Repo {
        path,
        discover: Some(DiscoverSpec {
            ceiling_dirs: opts
                .ceiling_dirs
                .iter()
                .map(|dir| canonical_or_abs(dir))
                .collect(),
            cross_fs: opts.cross_fs,
        }),
    };
    repo.open_repo()?;
    Ok(repo)
}

/// Initialize a repository at `path`.
pub fn init(path: impl AsRef<Path>, opts: &InitOptions) -> Result<Repo, Error> {
    let raw = path.as_ref();
    if raw.exists() && !raw.is_dir() {
        return Err(Error::InvalidArgument {
            what: "repository path",
            value: raw.display().to_string(),
        });
    }
    if let Some(branch) = &opts.initial_branch {
        validate_branch_name(branch)?;
    }
    let abs = absolute_path(raw);
    let kind = if opts.bare {
        gix::create::Kind::Bare
    } else {
        gix::create::Kind::WithWorktree
    };
    let object_hash = match opts.object_format {
        Some(ObjectFormat::Sha1) => Some(gix::hash::Kind::Sha1),
        Some(ObjectFormat::Sha256) => Some(gix::hash::Kind::Sha256),
        None => None,
    };
    let create_opts = gix::create::Options {
        destination_must_be_empty: None,
        fs_capabilities: None,
        object_hash,
    };
    let repo = gix::ThreadSafeRepository::init_opts(
        &abs,
        kind,
        create_opts,
        gix::open::Options::default(),
    )
    .map_err(|err| map_gix("init", err))?
    .to_thread_local();
    if let Some(branch) = &opts.initial_branch {
        let full = format!("refs/heads/{branch}");
        let target = gix::refs::Target::Symbolic(
            gix::refs::FullName::try_from(full.as_str()).map_err(|_| Error::InvalidArgument {
                what: "branch name",
                value: branch.clone(),
            })?,
        );
        repo.edit_reference(gix::refs::transaction::RefEdit::update(
            gix::refs::FullName::try_from("HEAD").expect("HEAD is valid"),
            target,
            gix::refs::transaction::PreviousValue::Any,
            "init: set initial branch",
        ))
        .map_err(|err| map_gix("init", err))?;
    }
    Ok(Repo::exact(canonical_or_abs(&abs)))
}
