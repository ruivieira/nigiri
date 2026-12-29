use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gix::bstr::{BStr, ByteSlice};
use gix::remote::fetch::refs::update::Mode;
use gix::remote::fetch::Status;

use crate::config::validate_remote_name;
use crate::repo::check_revision_arg;
use crate::{Error, Repo, map_gix, oid_hex};

/// Error prefix for reference updates the remote rejected.
pub const FETCH_REJECTIONS_PREFIX: &str = "rejected reference updates";

/// Network policy supplied by the caller for every network operation.
pub trait AccessPolicy: Send + Sync {
    fn allows_host(&self, host: &str, port: u16) -> bool;
    fn allows_external_processes(&self) -> bool;
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String>;
}

/// Transport classification for a remote URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    Https { host: String, port: u16 },
    Ssh,
    Local,
}

/// How tags are fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagsMode {
    True,
    False,
    All,
}

/// Options for `ls_remote`.
#[derive(Clone, Debug, Default)]
pub struct LsRemoteOptions {
    pub remote: Option<String>,
    pub refs: Vec<String>,
    pub timeout_ms: Option<u64>,
}

/// Result of `ls_remote`.
#[derive(Clone, Debug, Default)]
pub struct LsRemoteResult {
    pub refs: BTreeMap<String, gix::ObjectId>,
    pub symrefs: BTreeMap<String, String>,
    pub head: Option<gix::ObjectId>,
}

/// Options for `fetch`.
#[derive(Clone, Debug, Default)]
pub struct FetchOptions {
    pub remote: Option<String>,
    pub refs: Vec<String>,
    pub prune: bool,
    pub tags: Option<TagsMode>,
    pub force: bool,
    pub depth: Option<u32>,
    pub timeout_ms: Option<u64>,
}

/// Result of `fetch`.
#[derive(Clone, Debug, Default)]
pub struct FetchResult {
    pub remote: String,
    pub refs: BTreeMap<String, gix::ObjectId>,
    pub updated: BTreeMap<String, gix::ObjectId>,
}

/// Classify a remote URL and apply the caller's access policy.
pub fn classify_url(raw: &str, policy: &dyn AccessPolicy) -> Result<Transport, Error> {
    let url = gix::url::parse(raw.as_bytes()).map_err(|err| Error::InvalidUrl {
        message: crate::redact_urls(&err.to_string()),
    })?;
    classify_parsed(&url, policy)
}

pub(crate) fn parse_url(raw: &str) -> Result<gix::Url, Error> {
    gix::url::parse(raw.as_bytes()).map_err(|err| Error::InvalidUrl {
        message: crate::redact_urls(&err.to_string()),
    })
}

pub(crate) fn classify_parsed(
    url: &gix::Url,
    policy: &dyn AccessPolicy,
) -> Result<Transport, Error> {
    use gix::url::Scheme;
    let raw_display = url.to_bstring().to_string();
    match &url.scheme {
        Scheme::Https => {
            if url.user().is_some() || url.password().is_some() {
                return Err(Error::InvalidUrl {
                    message: format!(
                        "HTTPS URLs must not contain credentials: {}",
                        crate::redact_url(&raw_display)
                    ),
                });
            }
            let host = url.host().ok_or_else(|| Error::InvalidUrl {
                message: format!("missing host in {}", crate::redact_url(&raw_display)),
            })?;
            let host = host.trim_matches(|c| c == '[' || c == ']');
            let port = url.port_or_default().unwrap_or(443);
            if !policy.allows_host(host, port) {
                return Err(Error::PermissionDenied {
                    message: format!("{host}:{port} is not allowed by the plugin's network policy"),
                });
            }
            Ok(Transport::Https {
                host: host.to_owned(),
                port,
            })
        }
        Scheme::Http => Err(Error::UnsupportedTransport {
            message: format!(
                "plain HTTP remotes are not supported: {}",
                crate::redact_url(&raw_display)
            ),
        }),
        Scheme::Git => Err(Error::UnsupportedTransport {
            message: format!(
                "the git:// transport is not supported: {}",
                crate::redact_url(&raw_display)
            ),
        }),
        Scheme::Ext | Scheme::Helper(_) | Scheme::HelperUrl(_) => {
            Err(Error::UnsupportedTransport {
                message: format!(
                    "the ext and remote-helper transports are not allowed: {}",
                    crate::redact_url(&raw_display)
                ),
            })
        }
        Scheme::Ssh => {
            if !policy.allows_external_processes() {
                return Err(Error::PermissionDenied {
                    message: format!(
                        "SSH transport requires the 'run' permission: {}",
                        crate::redact_url(&raw_display)
                    ),
                });
            }
            if url.user_argument_safe().is_none() && url.user().is_some() {
                return Err(Error::InvalidUrl {
                    message: format!("unsafe SSH username in {}", crate::redact_url(&raw_display)),
                });
            }
            if url.host().is_some() && url.host_argument_safe().is_none() {
                return Err(Error::InvalidUrl {
                    message: format!("unsafe SSH host in {}", crate::redact_url(&raw_display)),
                });
            }
            let path: &[u8] = url.path.as_ref();
            let path_safe = if path.starts_with(b"/") {
                url.path_argument_safe().is_some()
            } else {
                !path.is_empty() && !path.starts_with(b"-")
            };
            if !path_safe {
                return Err(Error::InvalidUrl {
                    message: format!("unsafe SSH path in {}", crate::redact_url(&raw_display)),
                });
            }
            Ok(Transport::Ssh)
        }
        Scheme::File => {
            if !policy.allows_external_processes() {
                return Err(Error::PermissionDenied {
                    message: format!(
                        "local and file:// transports require the 'run' permission: {}",
                        crate::redact_url(&raw_display)
                    ),
                });
            }
            Ok(Transport::Local)
        }
    }
}

fn raw_remote_urls(repo: &gix::Repository, name: &str) -> Vec<String> {
    repo.config_snapshot()
        .plumbing()
        .strings_by("remote", Some(BStr::new(name)), "url")
        .unwrap_or_default()
        .into_iter()
        .map(|v| v.to_string())
        .collect()
}

/// Check both the raw configured URL and the insteadOf-rewritten URL.
pub(crate) fn check_remote_policy(
    repo: &gix::Repository,
    remote: &gix::Remote<'_>,
    name: &str,
    policy: &dyn AccessPolicy,
) -> Result<gix::Url, Error> {
    let raw_urls = raw_remote_urls(repo, name);
    if raw_urls.is_empty() {
        return Err(Error::Git {
            context: "remote".to_owned(),
            message: format!("remote {name} has no URL"),
        });
    }
    for raw in &raw_urls {
        let parsed = parse_url(raw)?;
        classify_parsed(&parsed, policy)?;
    }
    let effective = remote
        .url(gix::remote::Direction::Fetch)
        .ok_or_else(|| Error::Git {
            context: "remote".to_owned(),
            message: format!("remote {name} has no fetch URL"),
        })?
        .clone();
    classify_parsed(&effective, policy)?;
    Ok(effective)
}

/// A reqwest DNS resolver backed by the caller's access policy.
struct PolicyResolver {
    policy: Arc<dyn AccessPolicy>,
    port: u16,
}

impl reqwest::dns::Resolve for PolicyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let result = self.policy.resolve(&host, self.port);
        Box::pin(async move {
            let addrs = result.map_err(|message| -> Box<dyn std::error::Error + Send + Sync> {
                Box::new(std::io::Error::other(message))
            })?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn transport_options_for(
    repo: &gix::Repository,
    parsed: &gix::Url,
    remote_name: Option<&str>,
    policy: Arc<dyn AccessPolicy>,
) -> Result<Option<Box<dyn std::any::Any>>, Error> {
    use gix_transport::client::blocking_io::http;
    if parsed.scheme != gix::url::Scheme::Https {
        return Ok(None);
    }
    let url_string = parsed.to_bstring().to_string();
    let base = repo
        .transport_options(url_string.as_bytes().as_bstr(), remote_name.map(BStr::new))
        .map_err(|err| map_gix("transport", err))?;
    let mut opts = match base {
        Some(any) => any
            .downcast::<http::Options>()
            .map(|boxed| *boxed)
            .unwrap_or_default(),
        None => http::Options::default(),
    };
    opts.follow_redirects = http::options::FollowRedirects::None;
    opts.low_speed_limit_bytes_per_second = 1;
    opts.low_speed_time_seconds = 30;
    opts.connect_timeout = Some(Duration::from_secs(10));
    let port = parsed.port_or_default().unwrap_or(443);
    // hyper-util connects IP literals itself, so the policy resolver never runs for
    // them; run the policy's private-address guard here, before any transport connects.
    if let Some(host) = parsed.host()
        && let Ok(ip) = host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
    {
        policy
            .resolve(&ip.to_string(), port)
            .map_err(|message| Error::PermissionDenied {
                message: format!("{ip}:{port} is not allowed by the plugin's network policy: {message}"),
            })?;
    }
    let resolver = Arc::new(PolicyResolver { policy, port });
    let backend = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            Ok(builder
                .dns_resolver(resolver.clone())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(300)))
        })),
        ..Default::default()
    };
    opts.backend = Some(Arc::new(Mutex::new(backend)));
    Ok(Some(Box::new(opts)))
}

pub(crate) fn ensure_sha256_protocol(
    object_hash: gix::hash::Kind,
    version: gix::protocol::transport::Protocol,
    context: &str,
) -> Result<(), Error> {
    if object_hash == gix::hash::Kind::Sha256 && version != gix::protocol::transport::Protocol::V2 {
        return Err(Error::Unsupported {
            message: format!(
                "{context}: SHA-256 repositories require Git protocol v2; remote negotiated protocol {}",
                version as u8
            ),
        });
    }
    Ok(())
}

fn credential_callback(
    repo: gix::Repository,
    policy: Arc<dyn AccessPolicy>,
) -> impl FnMut(
    gix::credentials::helper::Action,
) -> gix::Result<Option<gix::credentials::protocol::Outcome>> {
    let mut active: Option<(gix::credentials::helper::Cascade, gix::prompt::Options)> = None;
    move |action| {
        if !policy.allows_external_processes() {
            return Err(gix::Error::from_error(
                gix::error::message(
                    "authentication needs a credential helper, which requires the 'run' permission",
                )
                .permission_denied(),
            ));
        }
        match &action {
            gix::credentials::helper::Action::Get(ctx) => {
                let url_text = ctx.url.clone().or_else(|| ctx.to_url()).ok_or_else(|| {
                    gix::Error::from_error(gix::error::validation("credential context has no URL"))
                })?;
                let url = gix::url::parse(url_text.as_bytes()).map_err(|err| {
                    gix::Error::from_error(gix::error::message!("invalid credential URL: {}", err))
                })?;
                let (mut cascade, _action, mut prompt) = repo
                    .config_snapshot()
                    .credential_helpers(url)
                    .map_err(|err| {
                        gix::Error::from_error(gix::error::message!(
                            "could not configure credential helpers: {}",
                            err
                        ))
                    })?;
                prompt.mode = gix::prompt::Mode::Disable;
                prompt.askpass = None;
                let outcome = cascade.invoke(action, prompt.clone())?;
                active = Some((cascade, prompt));
                Ok(outcome)
            }
            _ => {
                if let Some((cascade, prompt)) = active.as_mut() {
                    cascade.invoke(action, prompt.clone())
                } else {
                    Ok(None)
                }
            }
        }
    }
}

pub(crate) fn configure_connection(
    connection: &mut gix::remote::Connection<
        '_,
        '_,
        '_,
        Box<dyn gix_transport::client::blocking_io::Transport + Send>,
    >,
    repo: &gix::Repository,
    parsed: &gix::Url,
    remote_name: Option<&str>,
    policy: Arc<dyn AccessPolicy>,
) -> Result<(), Error> {
    let url_string = parsed.to_bstring().to_string();
    let transport = transport_options_for(repo, parsed, remote_name, Arc::clone(&policy))?;
    if let Some(opts) = transport {
        connection.set_transport_options(opts);
    }
    let _ = url_string;
    connection.set_credentials(credential_callback(repo.clone(), policy));
    Ok(())
}

pub(crate) fn run_with_timeout<T>(
    timeout_ms: Option<u64>,
    work: impl FnOnce(&AtomicBool) -> Result<T, Error>,
) -> Result<T, Error> {
    let flag = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let watchdog = timeout_ms.map(|ms| {
        let flag = Arc::clone(&flag);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            let start = Instant::now();
            while !done.load(Ordering::Acquire) {
                if start.elapsed() >= Duration::from_millis(ms) {
                    flag.store(true, Ordering::Release);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    });
    let result = work(&flag);
    done.store(true, Ordering::Release);
    if let Some(handle) = watchdog {
        let _ = handle.join();
    }
    if flag.load(Ordering::Acquire) {
        return Err(Error::Timeout {
            ms: timeout_ms.unwrap_or(0),
        });
    }
    result
}

fn resolve_remote_name(opts_name: Option<&str>) -> Result<String, Error> {
    let name = opts_name.unwrap_or("origin");
    validate_remote_name(name)?;
    Ok(name.to_owned())
}

fn normalize_ref_requests(refs: &[String]) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    for raw in refs {
        check_revision_arg(raw, "ref")?;
        if raw == "HEAD" || raw.starts_with("refs/") {
            out.push(raw.clone());
        } else {
            out.push(format!("refs/heads/{raw}"));
        }
    }
    Ok(out)
}

fn update_was_rejected(mode: &Mode) -> bool {
    matches!(
        mode,
        Mode::RejectedSourceObjectNotFound { .. }
            | Mode::RejectedTagUpdate
            | Mode::RejectedNonFastForward
            | Mode::RejectedToReplaceWithUnborn
            | Mode::RejectedCurrentlyCheckedOut { .. }
    )
}

impl Repo {
    pub fn ls_remote(
        &self,
        opts: &LsRemoteOptions,
        policy: Arc<dyn AccessPolicy>,
    ) -> Result<LsRemoteResult, Error> {
        run_with_timeout(opts.timeout_ms, |flag| {
            self.ls_remote_with_flag(opts, Arc::clone(&policy), flag)
        })
    }

    pub fn ls_remote_with_interrupt(
        &self,
        opts: &LsRemoteOptions,
        policy: Arc<dyn AccessPolicy>,
        interrupt: &AtomicBool,
    ) -> Result<LsRemoteResult, Error> {
        self.ls_remote_with_flag(opts, policy, interrupt)
    }

    fn ls_remote_with_flag(
        &self,
        opts: &LsRemoteOptions,
        policy: Arc<dyn AccessPolicy>,
        interrupt: &AtomicBool,
    ) -> Result<LsRemoteResult, Error> {
        let repo = self.open_repo()?;
        let remote_name = resolve_remote_name(opts.remote.as_deref())?;
        let remote = repo
            .find_remote(remote_name.as_bytes().as_bstr())
            .map_err(|err| map_remote_error(&remote_name, err))?;
        let parsed = check_remote_policy(&repo, &remote, &remote_name, policy.as_ref())?;
        if interrupt.load(Ordering::Acquire) {
            return Err(Error::Timeout { ms: 0 });
        }
        // Use an anonymous remote without fetch refspecs so all refs are advertised.
        let anon = repo
            .remote_at_without_url_rewrite(parsed.clone())
            .map_err(|err| map_gix("ls-remote", err))?;
        let policy_arc = policy;
        let connection = anon
            .connect(gix::remote::Direction::Fetch)
            .map_err(|err| map_network_error("ls-remote", err))?;
        let mut connection = connection;
        configure_connection(
            &mut connection,
            &repo,
            &parsed,
            Some(&remote_name),
            policy_arc,
        )?;
        let refs_opts = gix::remote::ref_map::Options {
            prefix_from_spec_as_filter_on_remote: false,
            ..Default::default()
        };
        let (ref_map, handshake) = connection
            .ref_map(gix::progress::Discard, refs_opts)
            .map_err(|err| map_network_error("ls-remote", err))?;
        ensure_sha256_protocol(
            repo.object_hash(),
            handshake.server_protocol_version,
            "ls-remote",
        )?;
        let filter: Option<Vec<String>> = if opts.refs.is_empty() {
            None
        } else {
            Some(opts.refs.clone())
        };
        let mut result = LsRemoteResult::default();
        for reference in &ref_map.remote_refs {
            let (name, id, symref_target) = describe_remote_ref(reference);
            if let Some(filter) = &filter {
                let matches = filter.iter().any(|wanted| {
                    *wanted == name
                        || (wanted == "HEAD" && name == "HEAD")
                        || name == *wanted
                        || name.strip_prefix("refs/heads/") == Some(wanted.as_str())
                        || name.strip_prefix("refs/tags/") == Some(wanted.as_str())
                });
                if !matches {
                    continue;
                }
            }
            if let Some(target) = symref_target {
                result.symrefs.insert(name.clone(), target);
                if name == "HEAD" {
                    // Resolve HEAD OID from symbolic target if the server didn't send it.
                    if let Some(target_id) = ref_map.remote_refs.iter().find_map(|r| {
                        let (n, id, _) = describe_remote_ref(r);
                        (n == result.symrefs.get("HEAD").map(String::as_str).unwrap_or(""))
                            .then_some(id)
                            .flatten()
                    }) {
                        result.head = Some(target_id);
                    }
                }
            }
            if let Some(id) = id {
                if name == "HEAD" {
                    result.head = Some(id);
                }
                result.refs.insert(name, id);
            }
        }
        // Some servers report HEAD only as a symref with an object id; ensure head is set.
        if result.head.is_none()
            && let Some(target) = result.symrefs.get("HEAD")
            && let Some(id) = result.refs.get(target)
        {
            result.head = Some(*id);
        }
        if result.refs.is_empty() && result.symrefs.is_empty() && filter.is_some() {
            return Err(Error::Git {
                context: "ls-remote".to_owned(),
                message: "requested ref was not advertised by the remote".to_owned(),
            });
        }
        Ok(result)
    }

    pub fn fetch(
        &self,
        opts: &FetchOptions,
        policy: Arc<dyn AccessPolicy>,
    ) -> Result<FetchResult, Error> {
        run_with_timeout(opts.timeout_ms, |flag| {
            self.fetch_with_flag(opts, Arc::clone(&policy), flag)
        })
    }

    pub fn fetch_with_interrupt(
        &self,
        opts: &FetchOptions,
        policy: Arc<dyn AccessPolicy>,
        interrupt: &AtomicBool,
    ) -> Result<FetchResult, Error> {
        self.fetch_with_flag(opts, policy, interrupt)
    }

    fn fetch_with_flag(
        &self,
        opts: &FetchOptions,
        policy: Arc<dyn AccessPolicy>,
        interrupt: &AtomicBool,
    ) -> Result<FetchResult, Error> {
        let repo = self.open_repo()?;
        let remote_name = resolve_remote_name(opts.remote.as_deref())?;
        let mut remote = repo
            .find_remote(remote_name.as_bytes().as_bstr())
            .map_err(|err| map_remote_error(&remote_name, err))?;
        let parsed = check_remote_policy(&repo, &remote, &remote_name, policy.as_ref())?;

        let explicit = !opts.refs.is_empty();
        if opts.prune && explicit {
            return Err(Error::Unsupported {
                message: "prune cannot be combined with an explicit refs list".to_owned(),
            });
        }

        let configured_specs: Vec<String> = remote
            .refspecs(gix::remote::Direction::Fetch)
            .iter()
            .map(|s| s.to_ref().to_bstring().to_string())
            .collect();
        if opts.prune && !prune_specs_supported(&configured_specs, &remote_name) {
            return Err(Error::Unsupported {
                message: format!(
                    "prune is only supported with the default fetch refspec for remote {remote_name}"
                ),
            });
        }

        let mut extra_refspecs = Vec::new();
        if explicit {
            let normalized = normalize_ref_requests(&opts.refs)?;
            for spec in &normalized {
                extra_refspecs.push(
                    gix::refspec::parse(
                        spec.as_bytes().as_bstr(),
                        gix::refspec::parse::Operation::Fetch,
                    )
                    .map_err(|_| Error::InvalidArgument {
                        what: "fetch ref",
                        value: spec.clone(),
                    })?
                    .to_owned(),
                );
            }
            remote
                .replace_refspecs(std::iter::empty::<&BStr>(), gix::remote::Direction::Fetch)
                .map_err(|err| map_gix("fetch", err))?;
        } else if opts.force {
            let forced: Vec<String> = configured_specs
                .iter()
                .map(|s| {
                    if s.starts_with('+') {
                        s.clone()
                    } else {
                        format!("+{s}")
                    }
                })
                .collect();
            remote
                .replace_refspecs(
                    forced.iter().map(|s| s.as_str()),
                    gix::remote::Direction::Fetch,
                )
                .map_err(|err| map_gix("fetch", err))?;
        }
        if let Some(tags) = opts.tags {
            remote = remote.with_fetch_tags(match tags {
                TagsMode::True | TagsMode::All => gix::remote::fetch::Tags::All,
                TagsMode::False => gix::remote::fetch::Tags::None,
            });
        }

        // Record tracking refs before fetching for prune. The trailing slash
        // keeps the prefix inside this remote's namespace.
        let mut before_tracking: Vec<gix::refs::FullName> = Vec::new();
        if opts.prune {
            let prefix = format!("refs/remotes/{remote_name}/");
            if let Ok(platform) = repo.references()
                && let Ok(iter) = platform.prefixed(prefix.as_str())
            {
                for reference in iter.flatten() {
                    let name = reference.name();
                    if name.as_bstr().ends_with(b"/HEAD") {
                        continue;
                    }
                    before_tracking.push(name.to_owned());
                }
            }
        }

        let policy_arc = policy;
        let connection = remote
            .connect(gix::remote::Direction::Fetch)
            .map_err(|err| map_network_error("fetch", err))?;
        let mut connection = connection;
        configure_connection(
            &mut connection,
            &repo,
            &parsed,
            Some(&remote_name),
            policy_arc,
        )?;
        let ref_map_opts = gix::remote::ref_map::Options {
            extra_refspecs,
            ..Default::default()
        };
        let mut prepare = connection
            .prepare_fetch(gix::progress::Discard, ref_map_opts)
            .map_err(|err| map_network_error("fetch", err))?;
        if repo.object_hash() == gix::hash::Kind::Sha256
            && prepare.ref_map().object_hash != gix::hash::Kind::Sha256
        {
            return Err(Error::Unsupported {
                message: "fetch: remote does not support SHA-256 (Git protocol v2 required)"
                    .to_owned(),
            });
        }
        if let Some(depth) = opts.depth {
            if depth == 0 {
                return Err(Error::InvalidArgument {
                    what: "fetch depth",
                    value: "0".to_owned(),
                });
            }
            let nonzero =
                std::num::NonZeroU32::new(depth).ok_or_else(|| Error::InvalidArgument {
                    what: "fetch depth",
                    value: depth.to_string(),
                })?;
            prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(nonzero));
        }
        let outcome = prepare
            .receive(gix::progress::Discard, interrupt)
            .map_err(|err| map_network_error("fetch", err))?;
        ensure_sha256_protocol(
            repo.object_hash(),
            outcome.handshake.server_protocol_version,
            "fetch",
        )?;
        if interrupt.load(Ordering::Acquire) {
            return Err(Error::Timeout {
                ms: opts.timeout_ms.unwrap_or(0),
            });
        }

        let mut result = FetchResult {
            remote: remote_name.clone(),
            refs: BTreeMap::new(),
            updated: BTreeMap::new(),
        };
        let updates = match &outcome.status {
            Status::NoPackReceived { update_refs, .. } => &update_refs.updates,
            Status::Change { update_refs, .. } => &update_refs.updates,
        };
        let mut rejections: Vec<String> = Vec::new();
        let mut fetched_local: Vec<String> = Vec::new();
        for (index, mapping) in outcome.ref_map.mappings.iter().enumerate() {
            let id = mapping.remote.as_id().map(|id| id.to_owned());
            let source_name = mapping.remote.as_name().map(|n| n.to_string());
            if let Some(id) = id {
                if repo
                    .try_find_object(id)
                    .map_err(|err| map_gix("fetch", err))?
                    .is_none()
                {
                    return Err(Error::Network {
                        message: format!(
                            "fetched object {} is missing from the object database",
                            oid_hex(&id)
                        ),
                    });
                }
                if let Some(name) = source_name.clone() {
                    result.refs.insert(name, id);
                }
                if let Some(local) = mapping.local.as_ref() {
                    let local_name = local.to_string();
                    match updates.get(index).filter(|update| update_was_rejected(&update.mode)) {
                        Some(update) => rejections.push(format!("{local_name} {}", update.mode)),
                        None => {
                            result.updated.insert(local_name.clone(), id);
                        }
                    }
                    fetched_local.push(local_name);
                }
            } else if let Some(name) = source_name {
                // Unborn symbolic ref; still expose it if the caller asked for it.
                let _ = name;
            }
        }
        if !rejections.is_empty() {
            return Err(Error::Git {
                context: "fetch".to_owned(),
                message: format!("{FETCH_REJECTIONS_PREFIX}: {}", rejections.join(", ")),
            });
        }
        // Ensure requested source refs always appear in `refs`.
        if explicit {
            for requested in &opts.refs {
                let full = if requested == "HEAD" || requested.starts_with("refs/") {
                    requested.clone()
                } else {
                    format!("refs/heads/{requested}")
                };
                if let std::collections::btree_map::Entry::Vacant(slot) = result.refs.entry(full) {
                    if let Some(id) = outcome.ref_map.remote_refs.iter().find_map(|r| {
                        let (n, id, _) = describe_remote_ref(r);
                        (n == slot.key().as_str()).then_some(id).flatten()
                    }) {
                        if repo
                            .try_find_object(id)
                            .map_err(|err| map_gix("fetch", err))?
                            .is_none()
                        {
                            return Err(Error::Network {
                                message: format!(
                                    "fetched object {} is missing from the object database",
                                    oid_hex(&id)
                                ),
                            });
                        }
                        slot.insert(id);
                    } else {
                        return Err(Error::Git {
                            context: "fetch".to_owned(),
                            message: format!("requested ref {requested} was not fetched"),
                        });
                    }
                }
            }
        }
        if opts.prune {
            let mut deletions = Vec::new();
            for name in &before_tracking {
                let name_str = name.as_bstr().to_string();
                if !fetched_local.contains(&name_str) {
                    deletions.push(gix::refs::transaction::RefEdit::delete(
                        name.clone(),
                        gix::refs::transaction::PreviousValue::Any,
                    ));
                }
            }
            if !deletions.is_empty() {
                repo.edit_references(deletions)
                    .map_err(|err| map_gix("fetch prune", err))?;
            }
        }
        Ok(result)
    }
}

fn prune_specs_supported(specs: &[String], remote_name: &str) -> bool {
    if specs.is_empty() {
        return false;
    }
    let expected = format!("refs/remotes/{remote_name}/*");
    specs.iter().all(|spec| {
        gix::refspec::parse(
            spec.as_bytes().as_bstr(),
            gix::refspec::parse::Operation::Fetch,
        )
        .ok()
        .and_then(|r| r.destination().map(|d| d.to_string()))
        .is_some_and(|d| d == expected)
    })
}

fn describe_remote_ref(
    reference: &gix::protocol::handshake::Ref,
) -> (String, Option<gix::ObjectId>, Option<String>) {
    use gix::protocol::handshake::Ref;
    match reference {
        Ref::Direct {
            full_ref_name,
            object,
        } => (full_ref_name.to_string(), Some(*object), None),
        Ref::Peeled {
            full_ref_name, tag, ..
        } => (full_ref_name.to_string(), Some(*tag), None),
        Ref::Symbolic {
            full_ref_name,
            target,
            object,
            ..
        } => (
            full_ref_name.to_string(),
            Some(*object),
            Some(target.to_string()),
        ),
        Ref::Unborn {
            full_ref_name,
            target,
        } => (full_ref_name.to_string(), None, Some(target.to_string())),
    }
}

fn map_remote_error(name: &str, err: gix::Error) -> Error {
    if err.is_not_found() {
        Error::Git {
            context: "remote".to_owned(),
            message: format!("remote {name} not found"),
        }
    } else {
        map_gix("remote", err)
    }
}

pub(crate) fn map_network_error(context: &str, err: gix::Error) -> Error {
    if err.is_cancelled() {
        Error::Timeout { ms: 0 }
    } else {
        let message = crate::redact_urls(&err.to_string());
        if message.contains("permission denied") || message.contains("Permission denied") {
            Error::PermissionDenied { message }
        } else if message.contains("unsupported") || message.contains("Unsupported") {
            Error::UnsupportedTransport { message }
        } else {
            Error::Network {
                message: format!("{context}: {message}"),
            }
        }
    }
}
