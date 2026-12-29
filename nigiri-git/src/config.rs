use std::collections::BTreeMap;

use gix::bstr::{BString, ByteSlice};

use crate::{Error, Repo, map_gix};

/// Configuration scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigScope {
    Local,
    Global,
    System,
    Worktree,
}

impl ConfigScope {
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "local" => Ok(Self::Local),
            "global" => Ok(Self::Global),
            "system" => Ok(Self::System),
            "worktree" => Ok(Self::Worktree),
            other => Err(Error::InvalidArgument {
                what: "config scope",
                value: other.to_owned(),
            }),
        }
    }
}

/// A configured remote with its first raw URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug)]
struct ConfigKey {
    section: String,
    subsection: Option<String>,
    value: String,
}

fn parse_key(key: &str) -> Result<ConfigKey, Error> {
    let invalid = || Error::InvalidArgument {
        what: "config key",
        value: key.to_owned(),
    };
    let first = key.find('.').ok_or_else(invalid)?;
    let last = key.rfind('.').ok_or_else(invalid)?;
    if first == 0 || last + 1 >= key.len() {
        return Err(invalid());
    }
    if first == last {
        return Ok(ConfigKey {
            section: key[..first].to_owned(),
            subsection: None,
            value: key[first + 1..].to_owned(),
        });
    }
    let section = key[..first].to_owned();
    let subsection = key[first + 1..last].to_owned();
    let value = key[last + 1..].to_owned();
    if subsection.is_empty() {
        return Err(invalid());
    }
    Ok(ConfigKey {
        section,
        subsection: Some(subsection),
        value,
    })
}

fn sub(key: &ConfigKey) -> Option<&gix::bstr::BStr> {
    key.subsection.as_deref().map(gix::bstr::BStr::new)
}

fn read_strings_from(file: &gix::config::File, key: &ConfigKey) -> Vec<String> {
    file.strings_by(key.section.as_str(), sub(key), key.value.as_str())
        .map(|values| {
            values
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn scope_source(scope: ConfigScope) -> gix::config::Source {
    match scope {
        ConfigScope::Local => gix::config::Source::Local,
        ConfigScope::Global => gix::config::Source::User,
        ConfigScope::System => gix::config::Source::System,
        ConfigScope::Worktree => gix::config::Source::Worktree,
    }
}

fn scope_path(repo: &gix::Repository, scope: ConfigScope) -> Result<std::path::PathBuf, Error> {
    match scope {
        ConfigScope::Local | ConfigScope::Worktree => repo
            .config_path(scope_source(scope))
            .map_err(|err| map_gix("config path", err)),
        ConfigScope::Global | ConfigScope::System => {
            gix::config_path(scope_source(scope), repo.open_options())
                .map_err(|err| map_gix("config path", err))
        }
    }
}

fn load_scope(
    repo: &gix::Repository,
    scope: ConfigScope,
) -> Result<Option<gix::config::File>, Error> {
    let path = scope_path(repo, scope)?;
    if !path.exists() {
        return Ok(None);
    }
    let file = gix::config::File::from_path_no_includes(path, scope_source(scope))
        .map_err(|err| map_gix("config read", err))?;
    Ok(Some(file))
}

fn values_for(
    repo: &gix::Repository,
    key: &ConfigKey,
    scope: Option<ConfigScope>,
) -> Result<Vec<String>, Error> {
    match scope {
        None => {
            let snapshot = repo.config_snapshot();
            Ok(read_strings_from(snapshot.plumbing(), key))
        }
        Some(scope) => match load_scope(repo, scope)? {
            Some(file) => Ok(read_strings_from(&file, key)),
            None => Ok(Vec::new()),
        },
    }
}

fn map_config_write_error(err: gix::Error) -> Error {
    Error::ConfigLock {
        message: crate::redact_urls(&err.to_string()),
    }
}

fn edit_scope<F>(repo: &gix::Repository, scope: ConfigScope, edit: F) -> Result<(), Error>
where
    F: FnOnce(&mut gix::config::File) -> Result<(), Error>,
{
    match scope {
        ConfigScope::Local | ConfigScope::Worktree => {
            let path = scope_path(repo, scope)?;
            let mut tx = repo.config_file_mut(path).map_err(map_config_write_error)?;
            edit(&mut tx)?;
            tx.commit().map_err(map_config_write_error)?;
        }
        ConfigScope::Global | ConfigScope::System => {
            let mut tx = gix::config_mut(scope_source(scope), repo.open_options())
                .map_err(map_config_write_error)?;
            edit(&mut tx)?;
            tx.commit().map_err(map_config_write_error)?;
        }
    }
    Ok(())
}

impl Repo {
    pub fn config_get(
        &self,
        key: &str,
        scope: Option<ConfigScope>,
    ) -> Result<Option<String>, Error> {
        let key = parse_key(key)?;
        let repo = self.open_repo()?;
        let values = values_for(&repo, &key, scope)?;
        Ok(values.into_iter().last())
    }

    pub fn config_get_all(
        &self,
        key: &str,
        scope: Option<ConfigScope>,
    ) -> Result<Vec<String>, Error> {
        let key = parse_key(key)?;
        let repo = self.open_repo()?;
        values_for(&repo, &key, scope)
    }

    pub fn config_set(
        &self,
        key: &str,
        value: &str,
        scope: Option<ConfigScope>,
    ) -> Result<(), Error> {
        let key = parse_key(key)?;
        let repo = self.open_repo()?;
        let scope = scope.unwrap_or(ConfigScope::Local);
        edit_scope(&repo, scope, |file| {
            file.set_raw_value_by(key.section.as_str(), sub(&key), key.value.as_str(), value)
                .map_err(|err| map_gix("config set", err))?;
            Ok(())
        })
    }

    /// Configured remotes with their first raw URL, sorted by name.
    pub fn remotes(&self) -> Result<Vec<RemoteEntry>, Error> {
        let repo = self.open_repo()?;
        let snapshot = repo.config_snapshot();
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        if let Some(sections) = snapshot.plumbing().sections_by_name("remote") {
            for section in sections {
                let Some(name) = section.header().subsection_name() else {
                    continue;
                };
                let name = name.to_string();
                let key = ConfigKey {
                    section: "remote".to_owned(),
                    subsection: Some(name.clone()),
                    value: "url".to_owned(),
                };
                let url = read_strings_from(snapshot.plumbing(), &key)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                out.entry(name).or_insert(url);
            }
        }
        Ok(out
            .into_iter()
            .map(|(name, url)| RemoteEntry { name, url })
            .collect())
    }

    pub fn remote_url(&self, name: &str) -> Result<Option<String>, Error> {
        validate_remote_name(name)?;
        let repo = self.open_repo()?;
        let key = ConfigKey {
            section: "remote".to_owned(),
            subsection: Some(name.to_owned()),
            value: "url".to_owned(),
        };
        Ok(read_strings_from(repo.config_snapshot().plumbing(), &key)
            .into_iter()
            .next())
    }

    pub fn remote_get_url(&self, name: &str) -> Result<Option<String>, Error> {
        validate_remote_name(name)?;
        let repo = self.open_repo()?;
        let remote = repo
            .find_remote(gix::bstr::BStr::new(name))
            .map_err(|err| {
                if err.is_not_found() {
                    Error::Git {
                        context: "remote get-url".to_owned(),
                        message: format!("remote {name} not found"),
                    }
                } else {
                    map_gix("remote get-url", err)
                }
            })?;
        Ok(remote
            .url(gix::remote::Direction::Fetch)
            .map(|url| url.to_bstring().to_string()))
    }

    /// Add a remote with a default fetch refspec.
    pub fn remote_add(&self, name: &str, url: &str) -> Result<(), Error> {
        validate_remote_name(name)?;
        if url.is_empty() {
            return Err(Error::InvalidArgument {
                what: "remote url",
                value: url.to_owned(),
            });
        }
        let repo = self.open_repo()?;
        if self.remote_url(name)?.is_some() {
            return Err(Error::Git {
                context: "remote add".to_owned(),
                message: format!("remote {name} already exists"),
            });
        }
        edit_scope(&repo, ConfigScope::Local, |file| {
            let mut section = file
                .section_mut_or_create_new("remote", Some(gix::bstr::BStr::new(name)))
                .map_err(|err| map_gix("remote add", err))?;
            section
                .push("url", url)
                .map_err(|err| map_gix("remote add", err))?;
            section
                .push(
                    "fetch",
                    format!("+refs/heads/*:refs/remotes/{name}/*").as_str(),
                )
                .map_err(|err| map_gix("remote add", err))?;
            Ok(())
        })
    }

    /// Replace the first URL of a remote, retaining the remaining URLs.
    pub fn remote_set_url(&self, name: &str, url: &str) -> Result<(), Error> {
        validate_remote_name(name)?;
        if url.is_empty() {
            return Err(Error::InvalidArgument {
                what: "remote url",
                value: url.to_owned(),
            });
        }
        let repo = self.open_repo()?;
        edit_scope(&repo, ConfigScope::Local, |file| {
            // Git config allows repeated [remote <name>]] sections and the
            // section_mut helpers select the last one. Replace the first URL
            // across all matching sections, preserving every other URL.
            let first_with_url = file
                .sections_and_ids_by_name("remote")
                .and_then(|iter| {
                    iter.filter(|(section, _)| {
                        section.header().subsection_name()
                            == Some(gix::bstr::BStr::new(name))
                    })
                    .find(|(section, _)| !section.values("url").is_empty())
                    .map(|(_, id)| id)
                })
                .ok_or_else(|| Error::Git {
                    context: "remote set-url".to_owned(),
                    message: format!("remote {name} not found or has no url"),
                })?;
            let mut section = file
                .section_mut_by_id(first_with_url)
                .ok_or_else(|| Error::Git {
                    context: "remote set-url".to_owned(),
                    message: format!("remote {name} not found or has no url"),
                })?;
            let old: Vec<BString> = section.values("url").into_iter().collect();
            while section.remove("url").is_some() {}
            section
                .push("url", url)
                .map_err(|err| map_gix("remote set-url", err))?;
            for remaining in old.into_iter().skip(1) {
                section
                    .push("url", remaining.as_bstr())
                    .map_err(|err| map_gix("remote set-url", err))?;
            }
            Ok(())
        })
    }

    /// Remove a remote's configuration and its remote-tracking refs.
    pub fn remote_remove(&self, name: &str) -> Result<(), Error> {
        validate_remote_name(name)?;
        let repo = self.open_repo()?;
        edit_scope(&repo, ConfigScope::Local, |file| {
            let ids: Vec<_> = match file.sections_and_ids_by_name("remote") {
                Some(iter) => iter
                    .filter(|(section, _)| {
                        section.header().subsection_name() == Some(gix::bstr::BStr::new(name))
                    })
                    .map(|(_, id)| id)
                    .collect(),
                None => Vec::new(),
            };
            for id in ids {
                file.remove_section_by_id(id);
            }
            // Remove the upstream keys that named this remote, like
            // `git remote remove`: branch.<name>.remote and branch.<name>.merge.
            // Independent branch settings (rebase, description, ...) stay.
            let branch_upstream_sections: Vec<_> = match file.sections_and_ids_by_name("branch")
            {
                Some(iter) => iter
                    .filter(|(section, _)| {
                        section
                            .value("remote")
                            .is_some_and(|v| v.as_bstr() == name.as_bytes().as_bstr())
                    })
                    .map(|(_, id)| id)
                    .collect(),
                None => Vec::new(),
            };
            for id in branch_upstream_sections {
                if let Some(mut section) = file.section_mut_by_id(id) {
                    while section.remove("remote").is_some() {}
                    while section.remove("merge").is_some() {}
                    if section.body().num_values() == 0 {
                        drop(section);
                        file.remove_section_by_id(id);
                    }
                }
            }
            Ok(())
        })?;

        // Delete tracking refs under refs/remotes/<name>/. The trailing slash
        // keeps the prefix inside this remote's namespace: without it the
        // iterator also matches refs/remotes/<name>2/*.
        let prefix = format!("refs/remotes/{name}/");
        let mut deletions = Vec::new();
        let references = repo
            .references()
            .map_err(|err| map_gix("remote remove", err))?;
        let iter = references
            .prefixed(prefix.as_str())
            .map_err(|err| map_gix("remote remove", err))?;
        for reference in iter {
            let reference = reference.map_err(|err| map_gix("remote remove", err))?;
            let ref_name = reference.name().to_owned();
            deletions.push(gix::refs::transaction::RefEdit::delete(
                ref_name,
                gix::refs::transaction::PreviousValue::Any,
            ));
        }
        if !deletions.is_empty() {
            repo.edit_references(deletions)
                .map_err(|err| map_gix("remote remove", err))?;
        }
        Ok(())
    }
}

pub(crate) fn validate_remote_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.starts_with('-') {
        return Err(Error::InvalidArgument {
            what: "remote name",
            value: name.to_owned(),
        });
    }
    gix::remote::name::validated(name).map_err(|_| Error::InvalidArgument {
        what: "remote name",
        value: name.to_owned(),
    })?;
    Ok(())
}

pub(crate) fn set_local_scalar(
    repo: &gix::Repository,
    key: &str,
    value: &str,
) -> Result<(), Error> {
    let key = parse_key(key)?;
    edit_scope(repo, ConfigScope::Local, |file| {
        file.set_raw_value_by(key.section.as_str(), sub(&key), key.value.as_str(), value)
            .map_err(|err| map_gix("config set", err))?;
        Ok(())
    })
}

pub(crate) fn remove_local_section(
    repo: &gix::Repository,
    section: &str,
    subsection: &str,
) -> Result<(), Error> {
    edit_scope(repo, ConfigScope::Local, |file| {
        let ids: Vec<_> = match file.sections_and_ids_by_name(section) {
            Some(iter) => iter
                .filter(|(sec, _)| {
                    sec.header().subsection_name() == Some(gix::bstr::BStr::new(subsection))
                })
                .map(|(_, id)| id)
                .collect(),
            None => Vec::new(),
        };
        for id in ids {
            file.remove_section_by_id(id);
        }
        Ok(())
    })
}

pub(crate) fn read_local_scalar(
    repo: &gix::Repository,
    key: &str,
) -> Result<Option<String>, Error> {
    let key = parse_key(key)?;
    let Some(file) = load_scope(repo, ConfigScope::Local)? else {
        return Ok(None);
    };
    Ok(read_strings_from(&file, &key).into_iter().last())
}
